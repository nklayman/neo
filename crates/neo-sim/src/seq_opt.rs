//! Sound statement-level optimizations for sequential register update blocks in `neo-sim`.
//!
//! Hardware `for i in 0..N { seq clk { ... } }` loops are elaborated into `N` unrolled
//! per-slot `Stmt::If` blocks. This module transforms those unrolled runs into compact,
//! semantically identical C++20 constructs:
//! 1. Sibling `if (C)` fusion and common `if (A || B_i)` factoring.
//! 2. Contiguous constant-bit slice coalescing (`r_busy[0..31] = 0` -> `r_busy = 0`).
//! 3. Whole-word bitmask clear/set folding (`if (m[i]) sig[i] = 0` -> `sig &= ~m`).
//! 4. Single-index / one-hot priority lifting (`if (G && idx == i)` across `i = 0..N` -> O(1)).
//! 5. Sparse bitmask-gated scanning (`if (G && mask[i] && P(i))` -> `while (m) { i = ctz(m); ... }`).

use std::collections::{HashMap, HashSet};

use neo_ir::{BinaryOp, BitConst, Expr, LValue, SignalId, SignalKind, Stmt, UnaryOp};

use crate::analysis::collect_stmt_sig_io;
use crate::flatten::{FlatDesign, FlatSigId};
use crate::patterns::extract_eq_const;

/// Map from single-assignment combinational wire `FlatSigId` -> its RHS `Expr`.
pub type WireDefs<'a> = HashMap<FlatSigId, &'a Expr>;

/// Builds a map of simple single-whole-assign combinational wires in `flat` whose RHS does not
/// read any unshadowed register that could be mutated during `seq` execution and only references
/// wires and output ports that are in scope at the expansion site.
pub fn collect_safe_wire_defs<'a>(
    flat: &'a FlatDesign,
    unshadowed_written_regs: &HashSet<FlatSigId>,
    available_wires: &HashSet<FlatSigId>,
    available_outputs: &HashSet<FlatSigId>,
) -> WireDefs<'a> {
    let mut counts: HashMap<FlatSigId, usize> = HashMap::new();
    let mut defs: HashMap<FlatSigId, &Expr> = HashMap::new();
    for a in &flat.assigns {
        let sig = FlatSigId(a.lhs.signal().0);
        *counts.entry(sig).or_insert(0) += 1;
        if let LValue::Whole { .. } = a.lhs {
            defs.insert(sig, &a.rhs);
        }
    }
    for cb in &flat.comb_blocks {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        collect_stmt_sig_io(&cb.stmts, &mut ws, &mut rs);
        for sig in ws {
            *counts.entry(sig).or_insert(0) += 2; // mark non-simple
        }
    }
    defs.retain(|sig, rhs| {
        if counts.get(sig) != Some(&1) {
            return false;
        }
        let mut rs = HashSet::new();
        crate::analysis::collect_expr_sigs(rhs, &mut rs);
        rs.iter().all(|r| {
            !unshadowed_written_regs.contains(r)
                && match flat.signal(*r).kind {
                    SignalKind::Wire => available_wires.contains(r),
                    SignalKind::PortOutput => available_outputs.contains(r),
                    SignalKind::PortInput | SignalKind::Reg => true,
                }
        })
    });
    defs
}

/// Pre-processes a `Vec<Stmt>` by fusing identical sibling `if`s, factoring common `A || B_i`
/// conditions, and coalescing contiguous constant bit-slice writes.
pub fn optimize_seq_stmts(stmts: &[Stmt], wire_defs: &WireDefs<'_>, flat: &FlatDesign) -> Vec<Stmt> {
    let mut cur = stmts.to_vec();
    for _ in 0..3 {
        let before_len = cur.len();
        cur = fuse_sibling_ifs(cur);
        cur = factor_common_bitor_ifs(cur, wire_defs);
        cur = coalesce_const_slice_assigns(cur, flat);
        if cur.len() == before_len {
            break;
        }
    }
    cur
}

fn stmt_writes_any_read_of(stmts: &[Stmt], expr: &Expr) -> bool {
    let mut ws = HashSet::new();
    let mut rs = HashSet::new();
    collect_stmt_sig_io(stmts, &mut ws, &mut rs);
    let mut er = HashSet::new();
    crate::analysis::collect_expr_sigs(expr, &mut er);
    ws.iter().any(|s| er.contains(s))
}

fn fuse_sibling_ifs(stmts: Vec<Stmt>) -> Vec<Stmt> {
    let mut out: Vec<Stmt> = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        let stmt = match stmt {
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => Stmt::If {
                cond,
                then_stmts: fuse_sibling_ifs(then_stmts),
                else_stmts: fuse_sibling_ifs(else_stmts),
            },
            other => other,
        };
        if let Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } = stmt
        {
            let can_merge = if let Some(Stmt::If {
                cond: prev_cond,
                then_stmts: prev_then,
                else_stmts: prev_else,
            }) = out.last()
            {
                *prev_cond == cond
                    && !stmt_writes_any_read_of(prev_then, &cond)
                    && !stmt_writes_any_read_of(prev_else, &cond)
            } else {
                false
            };
            if can_merge {
                if let Some(Stmt::If {
                    then_stmts: prev_then,
                    else_stmts: prev_else,
                    ..
                }) = out.last_mut()
                {
                    prev_then.extend(then_stmts);
                    prev_else.extend(else_stmts);
                }
            } else {
                out.push(Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                });
            }
        } else {
            out.push(stmt);
        }
    }
    out
}

/// Factors runs of `N >= 2` sibling `if (A || B_i) { T_i } else { E_i }` with common `A`
/// into `if (A) { T_0..T_{N-1} } else { if (B_0) T_0 else E_0; ... }`.
fn factor_common_bitor_ifs(stmts: Vec<Stmt>, _wire_defs: &WireDefs<'_>) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    let mut i = 0;
    while i < stmts.len() {
        let Some((shared_a, _)) = extract_bitor_cond(&stmts[i]) else {
            out.push(match stmts[i].clone() {
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => Stmt::If {
                    cond,
                    then_stmts: factor_common_bitor_ifs(then_stmts, _wire_defs),
                    else_stmts: factor_common_bitor_ifs(else_stmts, _wire_defs),
                },
                other => other,
            });
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while j < stmts.len() {
            let Some((a, _)) = extract_bitor_cond(&stmts[j]) else {
                break;
            };
            if a != shared_a {
                break;
            }
            j += 1;
        }
        // Verify none of the statements in `i..j` modify any signal read by `shared_a`.
        let safe = (j - i) >= 2 && !stmt_writes_any_read_of(&stmts[i..j], shared_a);
        if safe {
            let mut merged_then = Vec::new();
            let mut merged_else = Vec::new();
            for s in &stmts[i..j] {
                let Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } = s
                else {
                    unreachable!()
                };
                let (_, b_expr) = extract_bitor_cond(s).unwrap();
                merged_then.extend(then_stmts.iter().cloned());
                merged_else.push(Stmt::If {
                    cond: b_expr.clone(),
                    then_stmts: then_stmts.clone(),
                    else_stmts: else_stmts.clone(),
                });
            }
            out.push(Stmt::If {
                cond: shared_a.clone(),
                then_stmts: merged_then,
                else_stmts: merged_else,
            });
            i = j;
        } else {
            out.push(stmts[i].clone());
            i += 1;
        }
    }
    out
}

fn extract_bitor_cond(stmt: &Stmt) -> Option<(&Expr, &Expr)> {
    let Stmt::If { cond, .. } = stmt else {
        return None;
    };
    let Expr::Binary {
        op: BinaryOp::BitOr,
        lhs,
        rhs,
        width: 1,
    } = cond
    else {
        return None;
    };
    Some((lhs.as_ref(), rhs.as_ref()))
}

/// Coalesces runs of constant bit-slice writes `sig[base+i] = C_i` (`i = 0..N`) into a single
/// slice or whole-signal constant write. Also groups non-adjacent writes to the same signal when
/// all writes in a straight-line block are independent constant bit writes (e.g. inside `if (flush)`).
fn coalesce_const_slice_assigns(stmts: Vec<Stmt>, flat: &FlatDesign) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    // Recursively process children first.
    let stmts: Vec<Stmt> = stmts
        .into_iter()
        .map(|s| match s {
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => Stmt::If {
                cond,
                then_stmts: coalesce_const_slice_assigns(then_stmts, flat),
                else_stmts: coalesce_const_slice_assigns(else_stmts, flat),
            },
            other => other,
        })
        .collect();

    // Check if there are multiple writes to the same signal interleaved (e.g.,
    // `waiting[0]=a0; done[0]=0; taken[0]=0; waiting[1]=a1; done[1]=0; taken[1]=0;`).
    // Group pure independent slice writes by signal if all statements in a contiguous pure-assign
    // run write disjoint bit slices and read no signal written within the run.
    let mut idx = 0;
    while idx < stmts.len() {
        let mut end = idx;
        while end < stmts.len() && matches!(stmts[end], Stmt::Assign { .. }) {
            end += 1;
        }
        if end - idx >= 2 {
            let slice = &stmts[idx..end];
            // Check no statement reads a signal written by any statement in `slice`.
            let mut written_sigs = HashSet::new();
            let mut read_sigs = HashSet::new();
            collect_stmt_sig_io(slice, &mut written_sigs, &mut read_sigs);
            if written_sigs.is_disjoint(&read_sigs) {
                // Stable-group by target signal, preserving relative order per signal.
                let mut sig_order: Vec<FlatSigId> = Vec::new();
                let mut per_sig: HashMap<FlatSigId, Vec<Stmt>> = HashMap::new();
                for s in slice {
                    let Stmt::Assign { lhs, .. } = s else {
                        unreachable!()
                    };
                    let sig = FlatSigId(lhs.signal().0);
                    if !per_sig.contains_key(&sig) {
                        sig_order.push(sig);
                    }
                    per_sig.entry(sig).or_default().push(s.clone());
                }
                for sig in sig_order {
                    let group = per_sig.remove(&sig).unwrap();
                    out.extend(coalesce_same_sig_const_slices(group, flat));
                }
                idx = end;
                continue;
            }
        }
        out.push(stmts[idx].clone());
        idx += 1;
    }
    out
}

fn coalesce_same_sig_const_slices(stmts: Vec<Stmt>, flat: &FlatDesign) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    let mut i = 0;
    while i < stmts.len() {
        let Some((sig0, lo0, v0)) = extract_const_bit_assign(&stmts[i]) else {
            out.push(stmts[i].clone());
            i += 1;
            continue;
        };
        let mut j = i + 1;
        let mut val: u128 = v0;
        while j < stmts.len() && (j - i) < 128 {
            let Some((sig, lo, v)) = extract_const_bit_assign(&stmts[j]) else {
                break;
            };
            if sig != sig0 || lo != lo0 + (j - i) as u32 {
                break;
            }
            val |= v << (j - i);
            j += 1;
        }
        let count = (j - i) as u32;
        if count >= 2 {
            let total_w = flat.signal(sig0).width;
            let rhs = Expr::Const(BitConst::from_u128(val, count));
            let lhs = if lo0 == 0 && count == total_w {
                LValue::Whole {
                    signal: SignalId(sig0.0),
                }
            } else {
                LValue::Slice {
                    signal: SignalId(sig0.0),
                    lo: lo0,
                    width: count,
                }
            };
            out.push(Stmt::Assign { lhs, rhs });
            i = j;
        } else {
            out.push(stmts[i].clone());
            i += 1;
        }
    }
    out
}

fn extract_const_bit_assign(stmt: &Stmt) -> Option<(FlatSigId, u32, u128)> {
    let Stmt::Assign { lhs, rhs } = stmt else {
        return None;
    };
    let LValue::Slice {
        signal,
        lo,
        width: 1,
    } = *lhs
    else {
        return None;
    };
    let Expr::Const(c) = rhs else {
        return None;
    };
    let v = c.as_u128()?;
    Some((FlatSigId(signal.0), lo, v & 1))
}

// ============================================================================
// Indexed Run Recognition (O(N) unrolled per-slot statements -> O(1) / bitmask / sparse loop)
// ============================================================================

/// A slot-parameterized expression where `SlotVar` stands for the loop index `i` (`0 <= i < N`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexedExpr {
    /// Loop-invariant expression (identical for every `i`).
    Invariant(Expr),
    /// Strided slice of signal `sig` at `base_lo + i * stride` of width `elem_w` (`<= 64`).
    StridedSlice {
        sig: FlatSigId,
        base_w: u32,
        base_lo: u32,
        stride: u32,
        elem_w: u32,
    },
    /// Unary op over an `IndexedExpr`.
    Unary {
        op: UnaryOp,
        operand: Box<IndexedExpr>,
        width: u32,
    },
    /// Binary op over two `IndexedExpr`s.
    Binary {
        op: BinaryOp,
        lhs: Box<IndexedExpr>,
        rhs: Box<IndexedExpr>,
        width: u32,
    },
}

impl IndexedExpr {
    pub fn width(&self) -> u32 {
        match self {
            IndexedExpr::Invariant(e) => e.width(),
            IndexedExpr::StridedSlice { elem_w, .. } => *elem_w,
            IndexedExpr::Unary { width, .. } | IndexedExpr::Binary { width, .. } => *width,
        }
    }
}

/// A slot-parameterized slice assignment `sig[base_lo + i * stride .. +elem_w] = rhs(i)`.
#[derive(Debug, Clone)]
pub struct IndexedWrite {
    pub sig: FlatSigId,
    pub base_lo: u32,
    pub stride: u32,
    pub elem_w: u32,
    pub rhs: IndexedExpr,
}

/// A slot-parameterized statement inside a lifted `IndexedAction::Guarded` body.
#[derive(Debug, Clone)]
pub enum IndexedStmt {
    Write(IndexedWrite),
    If {
        cond: IndexedExpr,
        then_stmts: Vec<IndexedStmt>,
        else_stmts: Vec<IndexedStmt>,
    },
}

/// How an indexed condition `P(i)` selects active indices `i in 0..N`.
#[derive(Debug, Clone)]
pub enum IndexedGuard {
    /// Only the single index `idx_expr` can match: `inv_guards && (idx_expr == i) && extra(i)`.
    SingleIndex {
        idx_expr: Expr,
        inv_guards: Vec<Expr>,
        slot_guards: Vec<IndexedExpr>,
    },
    /// Only the single set bit of a guaranteed-one-hot mask `mask_sig[mask_lo .. mask_lo + N]` matches.
    OneHotMask {
        mask_sig: FlatSigId,
        mask_w: u32,
        mask_lo: u32,
        inv_guards: Vec<Expr>,
        slot_guards: Vec<IndexedExpr>,
    },
    /// Multiple indices can match, gated by a bitmask `mask_sig[mask_lo .. mask_lo + N]`:
    /// `inv_guards && mask_sig[mask_lo + i] && slot_guards(i)`.
    BitmaskScan {
        mask_sig: FlatSigId,
        mask_w: u32,
        mask_lo: u32,
        inv_guards: Vec<Expr>,
        slot_guards: Vec<IndexedExpr>,
    },
}

/// A recognized compressed action for a contiguous run of `N` per-slot statements.
#[derive(Debug, Clone)]
pub enum IndexedAction {
    /// Whole-word bitmask clear/set: `for i in 0..N: if (or_masks[i]) sig[base+i] = val` (0 or 1).
    BitmaskConstUpdate {
        sig: FlatSigId,
        base_lo: u32,
        count: u32,
        val_bit: u8,
        /// Each entry is `(mask_sig, mask_w, mask_lo)` whose `count`-bit slice is ORed together.
        or_masks: Vec<(FlatSigId, u32, u32)>,
    },
    /// Assign `sig[base..base+N]` = `inv ? (1 << idx) : 0` (from `sig[base+i] = inv && (idx == i)`).
    OneHotBitAssign {
        sig: FlatSigId,
        base_lo: u32,
        count: u32,
        inv_guards: Vec<Expr>,
        idx_expr: Expr,
    },
    /// Guarded indexed write block: `if (guard(i)) { then_stmts(i) } else { else_actions }`.
    Guarded {
        count: u32,
        guard: IndexedGuard,
        then_stmts: Vec<IndexedStmt>,
        /// Sub-actions executed in the `else` branch (all parameterized over the same `0..count`).
        else_actions: Vec<IndexedAction>,
    },
}

/// Matches a contiguous run of `N >= 2` statements starting at `stmts[0]` that can be compressed
/// into an `IndexedAction` (returning `(consumed_count, action)`).
pub fn match_indexed_seq_run(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> Option<(usize, IndexedAction)> {
    if stmts.len() < 2 {
        return None;
    }

    // 1. Try `sig[base + i] = G && (idx == i)` across `i = 0..N` (e.g. `waiting[i] = allocated_i` inside `if (flush)`).
    if let Some((n, act)) = match_onehot_bit_assign_run(stmts, wire_defs, flat) {
        return Some((n, act));
    }

    // 2. Try `Stmt::If` run across `i = 0..N` (max 64 slots so masks fit in uint64_t).
    if !matches!(stmts[0], Stmt::If { .. }) {
        return None;
    }
    // Determine maximal run length `n` (`2 <= n <= 64`) of structurally parallel `Stmt::If`s,
    // stopping before the start of a second back-to-back loop (e.g. `s=0` then `s=1` where
    // `idx == 0` repeats, or where `parse_parallel_if_run` succeeds on a shorter prefix).
    let starts_with_eq0 = stmt_has_eq_zero(&stmts[0], wire_defs);
    let mut max_n = 1usize;
    while max_n < stmts.len() && max_n < 64 && matches!(stmts[max_n], Stmt::If { .. }) {
        if !stmts_structurally_parallel(&stmts[0], &stmts[max_n]) {
            break;
        }
        if starts_with_eq0 && stmt_has_eq_zero(&stmts[max_n], wire_defs) {
            break;
        }
        max_n += 1;
    }
    if max_n < 2 {
        return None;
    }

    let action = parse_parallel_if_run(&stmts[..max_n], wire_defs, guaranteed_onehot, flat)?;
    Some((max_n, action))
}

fn stmt_has_eq_zero(stmt: &Stmt, wire_defs: &WireDefs<'_>) -> bool {
    let Stmt::If { cond, .. } = stmt else {
        return false;
    };
    let mut terms = Vec::new();
    flatten_bitand(cond, wire_defs, 0, &mut terms);
    terms
        .iter()
        .any(|t| matches!(extract_eq_const(t), Some((_, 0))))
}

fn match_onehot_bit_assign_run(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    flat: &FlatDesign,
) -> Option<(usize, IndexedAction)> {
    let parse_one = |s: &Stmt, expected_i: u32| -> Option<(FlatSigId, u32, Vec<Expr>, Expr)> {
        let Stmt::Assign { lhs, rhs } = s else {
            return None;
        };
        let LValue::Slice {
            signal,
            lo,
            width: 1,
        } = *lhs
        else {
            return None;
        };
        let (idx_expr, invs, rest) =
            extract_single_index_conjunct(rhs, expected_i as u64, wire_defs)?;
        if !rest.is_empty() {
            return None;
        }
        Some((FlatSigId(signal.0), lo, invs, idx_expr))
    };
    let (sig0, lo0, inv0, idx0) = parse_one(&stmts[0], 0)?;
    let mut n = 1usize;
    while n < stmts.len() && n < 64 {
        let Some((sig, lo, inv, idx)) = parse_one(&stmts[n], n as u32) else {
            break;
        };
        if sig != sig0 || lo != lo0 + n as u32 || inv != inv0 || idx != idx0 {
            break;
        }
        n += 1;
    }
    if n < 2 || lo0 + n as u32 > flat.signal(sig0).width {
        return None;
    }
    Some((
        n,
        IndexedAction::OneHotBitAssign {
            sig: sig0,
            base_lo: lo0,
            count: n as u32,
            inv_guards: inv0,
            idx_expr: idx0,
        },
    ))
}

fn stmts_structurally_parallel(a: &Stmt, b: &Stmt) -> bool {
    match (a, b) {
        (
            Stmt::Assign { lhs: la, .. },
            Stmt::Assign { lhs: lb, .. },
        ) => match (la, lb) {
            (
                LValue::Slice {
                    signal: sa,
                    width: wa,
                    ..
                },
                LValue::Slice {
                    signal: sb,
                    width: wb,
                    ..
                },
            ) => sa == sb && wa == wb,
            _ => false,
        },
        (
            Stmt::If {
                then_stmts: ta,
                else_stmts: ea,
                ..
            },
            Stmt::If {
                then_stmts: tb,
                else_stmts: eb,
                ..
            },
        ) => {
            ta.len() == tb.len()
                && ea.len() == eb.len()
                && ta
                    .iter()
                    .zip(tb.iter())
                    .all(|(x, y)| stmts_structurally_parallel(x, y))
                && ea
                    .iter()
                    .zip(eb.iter())
                    .all(|(x, y)| stmts_structurally_parallel(x, y))
        }
        _ => false,
    }
}

fn parse_parallel_if_run(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> Option<IndexedAction> {
    let n = stmts.len();
    if !(2..=64).contains(&n) {
        return None;
    }

    // Collect cond, then_stmts, else_stmts across all `i = 0..n`.
    let mut conds: Vec<&Expr> = Vec::with_capacity(n);
    let mut thens: Vec<&[Stmt]> = Vec::with_capacity(n);
    let mut elses: Vec<&[Stmt]> = Vec::with_capacity(n);
    for s in stmts {
        let Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } = s
        else {
            return None;
        };
        conds.push(cond);
        thens.push(then_stmts);
        elses.push(else_stmts);
    }

    // Special fast path: `if (m1[i] || m2[i] || ...) { sig[base+i] = const_bit; }` with empty else!
    if elses.iter().all(|e| e.is_empty())
        && thens.iter().all(|t| t.len() == 1)
        && let Some(bm) = try_parse_bitmask_const_update(&conds, &thens, flat)
    {
        return Some(bm);
    }

    // Parse condition into an `IndexedGuard`.
    let guard = parse_indexed_guard(&conds, wire_defs, guaranteed_onehot)?;

    // Parse `then` statements: slice assignments or nested `if` statements over slot `i`.
    let then_len = thens[0].len();
    let mut then_stmts = Vec::with_capacity(then_len);
    for k in 0..then_len {
        let col: Vec<&Stmt> = thens.iter().map(|t| &t[k]).collect();
        then_stmts.push(parse_indexed_stmt(&col, &conds, wire_defs, flat)?);
    }

    // Parse `else` statements (may be 0, 1, or more parallel `Stmt::If`s!).
    let else_len = elses[0].len();
    let mut else_actions = Vec::with_capacity(else_len);
    for k in 0..else_len {
        let col: Vec<Stmt> = elses.iter().map(|e| e[k].clone()).collect();
        else_actions.push(parse_parallel_if_run(&col, wire_defs, guaranteed_onehot, flat)?);
    }

    let mut then_written_sigs = HashSet::new();
    collect_action_written_sigs_from_stmts(&then_stmts, &mut then_written_sigs);
    let mut all_written_sigs = then_written_sigs.clone();
    for ea in &else_actions {
        collect_action_written_sigs(ea, &mut all_written_sigs);
    }
    if guard_inv_reads_any(&guard, &all_written_sigs)
        || stmts_inv_reads_any(&then_stmts, &all_written_sigs)
        || else_actions
            .iter()
            .any(|ea| action_inv_reads_any(ea, &then_written_sigs))
    {
        return None;
    }

    Some(IndexedAction::Guarded {
        count: n as u32,
        guard,
        then_stmts,
        else_actions,
    })
}

fn collect_action_written_sigs_from_stmts(stmts: &[IndexedStmt], out: &mut HashSet<FlatSigId>) {
    for s in stmts {
        match s {
            IndexedStmt::Write(w) => {
                out.insert(w.sig);
            }
            IndexedStmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                collect_action_written_sigs_from_stmts(then_stmts, out);
                collect_action_written_sigs_from_stmts(else_stmts, out);
            }
        }
    }
}

pub fn collect_action_written_sigs(action: &IndexedAction, out: &mut HashSet<FlatSigId>) {
    match action {
        IndexedAction::BitmaskConstUpdate { sig, .. }
        | IndexedAction::OneHotBitAssign { sig, .. } => {
            out.insert(*sig);
        }
        IndexedAction::Guarded {
            then_stmts,
            else_actions,
            ..
        } => {
            collect_action_written_sigs_from_stmts(then_stmts, out);
            for ea in else_actions {
                collect_action_written_sigs(ea, out);
            }
        }
    }
}

fn expr_reads_any_in(expr: &Expr, sigs: &HashSet<FlatSigId>) -> bool {
    let mut rs = HashSet::new();
    crate::analysis::collect_expr_sigs(expr, &mut rs);
    rs.iter().any(|s| sigs.contains(s))
}

fn guard_inv_reads_any(guard: &IndexedGuard, written: &HashSet<FlatSigId>) -> bool {
    match guard {
        IndexedGuard::SingleIndex {
            idx_expr,
            inv_guards,
            ..
        } => {
            expr_reads_any_in(idx_expr, written)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
        }
        IndexedGuard::OneHotMask {
            mask_sig,
            inv_guards,
            ..
        } => {
            written.contains(mask_sig)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
        }
        IndexedGuard::BitmaskScan {
            inv_guards, ..
        } => inv_guards.iter().any(|e| expr_reads_any_in(e, written)),
    }
}

fn indexed_expr_inv_reads_any(ie: &IndexedExpr, written: &HashSet<FlatSigId>) -> bool {
    match ie {
        IndexedExpr::Invariant(e) => expr_reads_any_in(e, written),
        IndexedExpr::StridedSlice { .. } => false,
        IndexedExpr::Unary { operand, .. } => indexed_expr_inv_reads_any(operand, written),
        IndexedExpr::Binary { lhs, rhs, .. } => {
            indexed_expr_inv_reads_any(lhs, written) || indexed_expr_inv_reads_any(rhs, written)
        }
    }
}

fn stmts_inv_reads_any(stmts: &[IndexedStmt], written: &HashSet<FlatSigId>) -> bool {
    stmts.iter().any(|s| match s {
        IndexedStmt::Write(w) => indexed_expr_inv_reads_any(&w.rhs, written),
        IndexedStmt::If {
            cond,
            then_stmts,
            else_stmts,
        } => {
            indexed_expr_inv_reads_any(cond, written)
                || stmts_inv_reads_any(then_stmts, written)
                || stmts_inv_reads_any(else_stmts, written)
        }
    })
}

fn action_inv_reads_any(action: &IndexedAction, written: &HashSet<FlatSigId>) -> bool {
    match action {
        IndexedAction::BitmaskConstUpdate { .. } => false,
        IndexedAction::OneHotBitAssign {
            inv_guards,
            idx_expr,
            ..
        } => {
            expr_reads_any_in(idx_expr, written)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
        }
        IndexedAction::Guarded {
            guard,
            then_stmts,
            else_actions,
            ..
        } => {
            guard_inv_reads_any(guard, written)
                || stmts_inv_reads_any(then_stmts, written)
                || else_actions
                    .iter()
                    .any(|ea| action_inv_reads_any(ea, written))
        }
    }
}

/// Parses `if (m1[base1+i] || m2[base2+i] || ...) { sig[base+i] = C; }` across `i = 0..n`.
fn try_parse_bitmask_const_update(
    conds: &[&Expr],
    thens: &[&[Stmt]],
    flat: &FlatDesign,
) -> Option<IndexedAction> {
    let n = conds.len() as u32;
    let (sig0, lo0, v0) = extract_const_bit_assign(&thens[0][0])?;
    for (i, then_i) in thens.iter().enumerate().take(conds.len()).skip(1) {
        let (sig, lo, v) = extract_const_bit_assign(&then_i[0])?;
        if sig != sig0 || lo != lo0 + i as u32 || v != v0 {
            return None;
        }
    }
    if lo0 + n > flat.signal(sig0).width {
        return None;
    }

    // Collect BitOr leaves of conds[i] and verify each leaf `k` is `Slice(mask_k, base_k + i, base_k + i)`.
    let mut leaves0 = Vec::new();
    collect_bitor_cond_leaves(conds[0], &mut leaves0);
    let mut masks: Vec<(FlatSigId, u32, u32)> = Vec::with_capacity(leaves0.len());
    for l in &leaves0 {
        masks.push(extract_bit_slice(l)?);
    }
    for (i, cond_i) in conds.iter().enumerate().skip(1) {
        let mut leaves = Vec::new();
        collect_bitor_cond_leaves(cond_i, &mut leaves);
        if leaves.len() != masks.len() {
            return None;
        }
        for (l, &(msig, mw, mlo)) in leaves.iter().zip(masks.iter()) {
            let (s, w, lo) = extract_bit_slice(l)?;
            if s != msig || w != mw || lo != mlo + i as u32 {
                return None;
            }
        }
    }
    for &(_, mw, mlo) in &masks {
        if mlo + n > mw {
            return None;
        }
    }
    Some(IndexedAction::BitmaskConstUpdate {
        sig: sig0,
        base_lo: lo0,
        count: n,
        val_bit: v0 as u8,
        or_masks: masks,
    })
}

fn collect_bitor_cond_leaves<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        op: BinaryOp::BitOr,
        lhs,
        rhs,
        width: 1,
    } = expr
    {
        collect_bitor_cond_leaves(lhs, out);
        collect_bitor_cond_leaves(rhs, out);
    } else {
        out.push(expr);
    }
}

fn extract_bit_slice(expr: &Expr) -> Option<(FlatSigId, u32, u32)> {
    match expr {
        Expr::Slice { operand, hi, lo } if hi == lo => {
            if let Expr::Signal { id, width } = operand.as_ref() {
                Some((FlatSigId(id.0), *width, *lo))
            } else {
                None
            }
        }
        Expr::Signal { id, width: 1 } => Some((FlatSigId(id.0), 1, 0)),
        _ => None,
    }
}

/// Flattens a 1-bit `BitAnd` conjunction (expanding single-assign 1-bit wires in `wire_defs`).
fn flatten_bitand<'a>(expr: &'a Expr, wire_defs: &WireDefs<'a>, depth: u32, out: &mut Vec<&'a Expr>) {
    if depth > 4 {
        out.push(expr);
        return;
    }
    match expr {
        Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs,
            rhs,
            width: 1,
        } => {
            flatten_bitand(lhs, wire_defs, depth, out);
            flatten_bitand(rhs, wire_defs, depth, out);
        }
        Expr::Signal { id, width: 1 } => {
            if let Some(def) = wire_defs.get(&FlatSigId(id.0))
                && matches!(
                    def,
                    Expr::Binary {
                        op: BinaryOp::BitAnd | BinaryOp::Eq,
                        width: 1,
                        ..
                    }
                )
            {
                flatten_bitand(def, wire_defs, depth + 1, out);
                return;
            }
            out.push(expr);
        }
        _ => out.push(expr),
    }
}

/// Splits a 1-bit conjunction at slot `expected_i` into `(idx_expr, inv_conjuncts, other_conjuncts)`
/// if it contains `Eq(idx_expr, expected_i)`.
fn extract_single_index_conjunct<'a>(
    expr: &'a Expr,
    expected_i: u64,
    wire_defs: &WireDefs<'a>,
) -> Option<(Expr, Vec<Expr>, Vec<&'a Expr>)> {
    let mut terms = Vec::new();
    flatten_bitand(expr, wire_defs, 0, &mut terms);
    let mut found_idx: Option<Expr> = None;
    let mut invs = Vec::new();
    let mut rest = Vec::new();
    for t in terms {
        if found_idx.is_none()
            && let Some((lhs, k)) = extract_eq_const(t)
            && k == expected_i
            && lhs.width() <= 64
        {
            found_idx = Some(lhs.clone());
            continue;
        }
        // Temporarily put all other terms in `invs` (caller verifies invariance across slots!).
        invs.push(t.clone());
        rest.push(t);
    }
    let idx = found_idx?;
    // Clear `rest` since we returned everything in `invs` for `match_onehot_bit_assign_run` to check invariance.
    rest.clear();
    Some((idx, invs, rest))
}

/// Parses `conds[0..n]` into `SingleIndex`, `OneHotMask`, or `BitmaskScan`.
fn parse_indexed_guard(
    conds: &[&Expr],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
) -> Option<IndexedGuard> {
    let n = conds.len();
    let mut term_lists: Vec<Vec<&Expr>> = Vec::with_capacity(n);
    for c in conds {
        let mut ts = Vec::new();
        flatten_bitand(c, wire_defs, 0, &mut ts);
        term_lists.push(ts);
    }
    let m = term_lists[0].len();
    if m == 0 || term_lists.iter().any(|ts| ts.len() != m) {
        return None;
    }

    let mut inv_guards: Vec<Expr> = Vec::new();
    let mut slot_guards: Vec<IndexedExpr> = Vec::new();
    let mut single_idx: Option<Expr> = None;
    let mut onehot_mask: Option<(FlatSigId, u32, u32)> = None;
    let mut scan_mask: Option<(FlatSigId, u32, u32)> = None;

    for col_idx in 0..m {
        let col: Vec<&Expr> = term_lists.iter().map(|ts| ts[col_idx]).collect();
        // 1. All identical -> loop-invariant guard!
        if col.iter().all(|e| *e == col[0]) {
            inv_guards.push(col[0].clone());
            continue;
        }
        // 2. Single-index equality `Eq(idx_expr, i)` for `i = 0..n`!
        if single_idx.is_none()
            && let Some((idx0, 0)) = extract_eq_const(col[0])
            && idx0.width() <= 64
            && (1..n).all(|i| {
                matches!(extract_eq_const(col[i]), Some((idx, k)) if idx == idx0 && k == i as u64)
            })
        {
            single_idx = Some(idx0.clone());
            continue;
        }
        // 3. Bit slice `mask_sig[base + i]` for `i = 0..n`!
        if let Some((msig0, mw0, mlo0)) = extract_bit_slice(col[0])
            && mlo0 + (n as u32) <= mw0
            && (1..n).all(|i| {
                matches!(extract_bit_slice(col[i]), Some((s, w, lo)) if s == msig0 && w == mw0 && lo == mlo0 + i as u32)
            })
        {
            if onehot_mask.is_none() && guaranteed_onehot.contains(&msig0) {
                onehot_mask = Some((msig0, mw0, mlo0));
                continue;
            }
            if scan_mask.is_none() {
                scan_mask = Some((msig0, mw0, mlo0));
                continue;
            }
        }
        // 4. General slot-parameterized predicate (e.g. `rename[i] == head`, `producer[i] == head`).
        let ie = parse_indexed_expr(&col)?;
        slot_guards.push(ie);
    }

    if let Some(idx_expr) = single_idx {
        // Any remaining scan_mask becomes an ordinary slot guard!
        if let Some((sig, base_w, base_lo)) = scan_mask {
            slot_guards.push(IndexedExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride: 1,
                elem_w: 1,
            });
        }
        if let Some((sig, base_w, base_lo)) = onehot_mask {
            slot_guards.push(IndexedExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride: 1,
                elem_w: 1,
            });
        }
        Some(IndexedGuard::SingleIndex {
            idx_expr,
            inv_guards,
            slot_guards,
        })
    } else if let Some((mask_sig, mask_w, mask_lo)) = onehot_mask {
        if let Some((sig, base_w, base_lo)) = scan_mask {
            slot_guards.push(IndexedExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride: 1,
                elem_w: 1,
            });
        }
        Some(IndexedGuard::OneHotMask {
            mask_sig,
            mask_w,
            mask_lo,
            inv_guards,
            slot_guards,
        })
    } else if let Some((mask_sig, mask_w, mask_lo)) = scan_mask {
        Some(IndexedGuard::BitmaskScan {
            mask_sig,
            mask_w,
            mask_lo,
            inv_guards,
            slot_guards,
        })
    } else {
        None
    }
}

fn parse_indexed_stmt(
    col: &[&Stmt],
    conds: &[&Expr],
    wire_defs: &WireDefs<'_>,
    flat: &FlatDesign,
) -> Option<IndexedStmt> {
    match col[0] {
        Stmt::Assign { .. } => {
            parse_indexed_write(col, conds, wire_defs, flat).map(IndexedStmt::Write)
        }
        Stmt::If {
            then_stmts: t0,
            else_stmts: e0,
            ..
        } => {
            let n = col.len();
            let tlen = t0.len();
            let elen = e0.len();
            let mut sub_conds: Vec<&Expr> = Vec::with_capacity(n);
            let mut sub_thens: Vec<&[Stmt]> = Vec::with_capacity(n);
            let mut sub_elses: Vec<&[Stmt]> = Vec::with_capacity(n);
            for s in col {
                let Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } = s
                else {
                    return None;
                };
                if then_stmts.len() != tlen || else_stmts.len() != elen {
                    return None;
                }
                sub_conds.push(cond);
                sub_thens.push(then_stmts);
                sub_elses.push(else_stmts);
            }
            let cond = if (0..n).all(|i| sub_conds[i] == conds[i] && conds[i].width() == 1) {
                IndexedExpr::Invariant(Expr::Const(BitConst::from_u64(1, 1)))
            } else {
                parse_indexed_expr_with_wires(&sub_conds, wire_defs)?
            };
            let mut then_stmts = Vec::with_capacity(tlen);
            for k in 0..tlen {
                let sub_col: Vec<&Stmt> = sub_thens.iter().map(|t| &t[k]).collect();
                then_stmts.push(parse_indexed_stmt(&sub_col, conds, wire_defs, flat)?);
            }
            let mut else_stmts = Vec::with_capacity(elen);
            for k in 0..elen {
                let sub_col: Vec<&Stmt> = sub_elses.iter().map(|e| &e[k]).collect();
                else_stmts.push(parse_indexed_stmt(&sub_col, conds, wire_defs, flat)?);
            }
            Some(IndexedStmt::If {
                cond,
                then_stmts,
                else_stmts,
            })
        }
        _ => None,
    }
}

fn parse_indexed_write(
    col: &[&Stmt],
    conds: &[&Expr],
    wire_defs: &WireDefs<'_>,
    flat: &FlatDesign,
) -> Option<IndexedWrite> {
    let n = col.len();
    let (sig0, lo0, w0, rhs0) = match col[0] {
        Stmt::Assign {
            lhs:
                LValue::Slice {
                    signal,
                    lo,
                    width,
                },
            rhs,
        } => (FlatSigId(signal.0), *lo, *width, rhs),
        _ => return None,
    };
    if w0 == 0 || w0 > 64 {
        return None;
    }
    let (sig1, lo1, w1, _) = match col[1] {
        Stmt::Assign {
            lhs:
                LValue::Slice {
                    signal,
                    lo,
                    width,
                },
            rhs,
        } => (FlatSigId(signal.0), *lo, *width, rhs),
        _ => return None,
    };
    if sig1 != sig0 || w1 != w0 || lo1 <= lo0 {
        return None;
    }
    let stride = lo1 - lo0;
    let mut rhs_col: Vec<&Expr> = Vec::with_capacity(n);
    rhs_col.push(rhs0);
    for (i, s) in col.iter().enumerate().skip(1) {
        let Stmt::Assign {
            lhs:
                LValue::Slice {
                    signal,
                    lo,
                    width,
                },
            rhs,
        } = s
        else {
            return None;
        };
        let expected_lo = lo0.checked_add((i as u32).checked_mul(stride)?)?;
        if FlatSigId(signal.0) != sig0 || *width != w0 || *lo != expected_lo {
            return None;
        }
        rhs_col.push(rhs);
    }
    if lo0 + (n as u32 - 1) * stride + w0 > flat.signal(sig0).width {
        return None;
    }
    // Inside `if (conds[i])`, assigning `conds[i]` (a 1-bit expression) always assigns `1`!
    let rhs = if w0 == 1 && (0..n).all(|i| rhs_col[i] == conds[i] && conds[i].width() == 1) {
        IndexedExpr::Invariant(Expr::Const(BitConst::from_u64(1, 1)))
    } else {
        parse_indexed_expr_with_wires(&rhs_col, wire_defs)?
    };
    Some(IndexedWrite {
        sig: sig0,
        base_lo: lo0,
        stride,
        elem_w: w0,
        rhs,
    })
}

fn parse_indexed_expr_with_wires(col: &[&Expr], wire_defs: &WireDefs<'_>) -> Option<IndexedExpr> {
    if let Some(ie) = parse_indexed_expr(col) {
        return Some(ie);
    }
    // Try expanding single-assign wires like `w_allocated_i` -> `w_dispatch && (tail == i)` if needed.
    // Note: inside `if (w_allocated_i)`, `w_allocated_i` as RHS is always `1`!
    let _ = wire_defs;
    None
}

fn parse_indexed_expr(col: &[&Expr]) -> Option<IndexedExpr> {
    let n = col.len();
    if col.iter().all(|e| *e == col[0]) {
        return Some(IndexedExpr::Invariant(col[0].clone()));
    }
    // Check strided slice of a signal: `Slice(sig, base_lo + i*stride + elem_w - 1, base_lo + i*stride)`.
    if let Expr::Slice {
        operand: op0,
        hi: hi0,
        lo: lo0,
    } = col[0]
        && let Expr::Signal { id: id0, width: bw0 } = op0.as_ref()
    {
        let elem_w = hi0 - lo0 + 1;
        if elem_w <= 64
            && let Expr::Slice {
                operand: op1,
                hi: hi1,
                lo: lo1,
            } = col[1]
            && let Expr::Signal { id: id1, width: bw1 } = op1.as_ref()
            && id1 == id0
            && bw1 == bw0
            && hi1 - lo1 + 1 == elem_w
            && lo1 > lo0
        {
            let stride = lo1 - lo0;
            let all_ok = (2..n).all(|i| {
                matches!(
                    col[i],
                    Expr::Slice { operand, hi, lo }
                    if matches!(operand.as_ref(), Expr::Signal { id, width } if id == id0 && width == bw0)
                    && *lo == lo0 + (i as u32) * stride
                    && *hi == *lo + elem_w - 1
                )
            });
            if all_ok {
                return Some(IndexedExpr::StridedSlice {
                    sig: FlatSigId(id0.0),
                    base_w: *bw0,
                    base_lo: *lo0,
                    stride,
                    elem_w,
                });
            }
        }
    }
    // Unary op over an indexed sub-expression (e.g. `!flag[i]`).
    if let Expr::Unary {
        op: op0,
        width: w0,
        ..
    } = col[0]
    {
        let mut op_col = Vec::with_capacity(n);
        for e in col {
            let Expr::Unary { op, operand, width } = e else {
                return None;
            };
            if op != op0 || width != w0 {
                return None;
            }
            op_col.push(operand.as_ref());
        }
        let operand = parse_indexed_expr(&op_col)?;
        return Some(IndexedExpr::Unary {
            op: *op0,
            operand: Box::new(operand),
            width: *w0,
        });
    }
    // Binary op over indexed sub-expressions (e.g. `rename[i] == head`, `producer[i] == head`).
    if let Expr::Binary {
        op: op0,
        width: w0,
        ..
    } = col[0]
    {
        let mut lhs_col = Vec::with_capacity(n);
        let mut rhs_col = Vec::with_capacity(n);
        for e in col {
            let Expr::Binary { op, lhs, rhs, width } = e else {
                return None;
            };
            if op != op0 || width != w0 {
                return None;
            }
            lhs_col.push(lhs.as_ref());
            rhs_col.push(rhs.as_ref());
        }
        let lhs = parse_indexed_expr(&lhs_col)?;
        let rhs = parse_indexed_expr(&rhs_col)?;
        return Some(IndexedExpr::Binary {
            op: *op0,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            width: *w0,
        });
    }
    None
}
