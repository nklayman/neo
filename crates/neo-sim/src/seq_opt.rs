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

use crate::analysis::{
    collect_expr_sigs, collect_stmt_sig_io, visit_expr_sigs, visit_stmt_sig_io,
};
use crate::fast_hash::{FastMap, FastSet};
use crate::flatten::{FlatDesign, FlatSigId};
use crate::patterns::{
    SelectOneHotMatch, extract_eq_const, match_decoded_slice_writes, match_select_onehot,
};

/// Zero-copy union view over one or more in-scope combinational wire sets.
#[derive(Clone, Copy)]
pub struct SigSetRef<'a>(pub &'a [&'a HashSet<FlatSigId>]);

impl<'a> SigSetRef<'a> {
    #[inline]
    pub fn contains(&self, sig: &FlatSigId) -> bool {
        self.0.iter().any(|s| s.contains(sig))
    }
}

/// Map from single-assignment combinational wire `FlatSigId` -> its RHS `Expr`.
pub type WireDefs<'a> = FastMap<FlatSigId, &'a Expr>;

/// Precomputed single-writer whole-assign wire definition with its sorted, deduplicated RHS reads.
pub struct WireDefEntry<'a> {
    pub sig: FlatSigId,
    pub rhs: &'a Expr,
    pub reads: Vec<FlatSigId>,
}

/// Design-level index of single-writer whole-assign wires, built once per emit and filtered in O(N)
/// via dense signal-ID bitsets instead of repeatedly scanning `flat.assigns` and `flat.comb_blocks`.
pub struct WireDefIndex<'a> {
    pub entries: Vec<WireDefEntry<'a>>,
    pub by_sig: FastMap<FlatSigId, usize>,
}

#[inline]
fn entry_reads_safe(
    reads: &[FlatSigId],
    flat: &FlatDesign,
    unshadowed_written_regs: &HashSet<FlatSigId>,
    in_wires: impl Fn(FlatSigId) -> bool,
    in_outputs: impl Fn(FlatSigId) -> bool,
    allowed_port_inputs: Option<&HashMap<FlatSigId, String>>,
) -> bool {
    reads.iter().all(|&r| {
        if unshadowed_written_regs.contains(&r) {
            return false;
        }
        match flat.signal(r).kind {
            SignalKind::Wire => in_wires(r),
            SignalKind::PortOutput => in_outputs(r),
            SignalKind::PortInput => allowed_port_inputs.is_none_or(|m| m.contains_key(&r)),
            SignalKind::Reg => true,
        }
    })
}

#[inline]
fn sig_mask_from_set(n_sigs: usize, set: &HashSet<FlatSigId>) -> Vec<bool> {
    let mut flags = vec![false; n_sigs];
    for &s in set {
        if let Some(slot) = flags.get_mut(s.0 as usize) {
            *slot = true;
        }
    }
    flags
}

impl<'a> WireDefIndex<'a> {
    pub fn build(flat: &'a FlatDesign) -> Self {
        let n_sigs = flat.signals.len();
        let mut counts = vec![0u32; n_sigs];
        let mut whole_rhs: Vec<Option<&'a Expr>> = vec![None; n_sigs];
        for a in &flat.assigns {
            let idx = a.lhs.signal().0 as usize;
            if idx < n_sigs {
                counts[idx] = counts[idx].saturating_add(1);
                if matches!(a.lhs, LValue::Whole { .. }) {
                    whole_rhs[idx] = Some(&a.rhs);
                }
            }
        }
        for cb in &flat.comb_blocks {
            visit_stmt_sig_io(
                &cb.stmts,
                &mut |sig| {
                    let idx = sig.0 as usize;
                    if idx < n_sigs {
                        counts[idx] = counts[idx].saturating_add(2);
                    }
                },
                &mut |_| {},
            );
        }

        let mut entries = Vec::new();
        let mut by_sig = FastMap::default();
        for (idx, (&count, rhs_opt)) in counts.iter().zip(whole_rhs.iter()).enumerate() {
            if count == 1
                && let Some(rhs) = *rhs_opt
            {
                let mut reads = Vec::new();
                visit_expr_sigs(rhs, |r| reads.push(r));
                reads.sort_unstable_by_key(|s| s.0);
                reads.dedup();
                let sig = FlatSigId(idx as u32);
                by_sig.insert(sig, entries.len());
                entries.push(WireDefEntry { sig, rhs, reads });
            }
        }
        Self { entries, by_sig }
    }

    fn extend_safe_from_stack(
        &self,
        flat: &FlatDesign,
        unshadowed_written_regs: &HashSet<FlatSigId>,
        available_wires: &[&HashSet<FlatSigId>],
        available_outputs: &[&HashSet<FlatSigId>],
        allowed_port_inputs: Option<&HashMap<FlatSigId, String>>,
        visited: &mut FastSet<FlatSigId>,
        stack: &mut Vec<FlatSigId>,
        defs: &mut WireDefs<'a>,
    ) {
        let in_sets = |sets: &[&HashSet<FlatSigId>], sig: FlatSigId| -> bool {
            sets.iter().any(|set| set.contains(&sig))
        };
        while let Some(sig) = stack.pop() {
            let Some(&ei) = self.by_sig.get(&sig) else {
                continue;
            };
            let entry = &self.entries[ei];
            if entry_reads_safe(
                &entry.reads,
                flat,
                unshadowed_written_regs,
                |r| in_sets(available_wires, r),
                |r| in_sets(available_outputs, r),
                allowed_port_inputs,
            ) {
                defs.insert(entry.sig, entry.rhs);
                for &r in &entry.reads {
                    if self.by_sig.contains_key(&r) && visited.insert(r) {
                        stack.push(r);
                    }
                }
            }
        }
    }

    pub fn extend_safe_for_exprs(
        &self,
        flat: &FlatDesign,
        exprs: &[&Expr],
        unshadowed_written_regs: &HashSet<FlatSigId>,
        available_wires: &[&HashSet<FlatSigId>],
        available_outputs: &[&HashSet<FlatSigId>],
        allowed_port_inputs: Option<&HashMap<FlatSigId, String>>,
        visited: &mut FastSet<FlatSigId>,
        defs: &mut WireDefs<'a>,
    ) {
        if exprs.is_empty() || self.entries.is_empty() {
            return;
        }
        let mut stack: Vec<FlatSigId> = Vec::new();
        for &e in exprs {
            visit_expr_sigs(e, |s| {
                if self.by_sig.contains_key(&s) && visited.insert(s) {
                    stack.push(s);
                }
            });
        }
        if !stack.is_empty() {
            self.extend_safe_from_stack(
                flat,
                unshadowed_written_regs,
                available_wires,
                available_outputs,
                allowed_port_inputs,
                visited,
                &mut stack,
                defs,
            );
        }
    }

    pub fn filter_safe_for_stmts(
        &self,
        flat: &FlatDesign,
        stmts: &[Stmt],
        unshadowed_written_regs: &HashSet<FlatSigId>,
        available_wires: &[&HashSet<FlatSigId>],
        available_outputs: &[&HashSet<FlatSigId>],
        allowed_port_inputs: Option<&HashMap<FlatSigId, String>>,
    ) -> WireDefs<'a> {
        if stmts.is_empty() || self.entries.is_empty() {
            return WireDefs::default();
        }
        let mut defs = WireDefs::default();
        let mut visited: FastSet<FlatSigId> = FastSet::default();
        let mut stack: Vec<FlatSigId> = Vec::new();
        visit_stmt_sig_io(stmts, &mut |_| {}, &mut |s| {
            if self.by_sig.contains_key(&s) && visited.insert(s) {
                stack.push(s);
            }
        });
        if stack.is_empty() {
            return defs;
        }
        self.extend_safe_from_stack(
            flat,
            unshadowed_written_regs,
            available_wires,
            available_outputs,
            allowed_port_inputs,
            &mut visited,
            &mut stack,
            &mut defs,
        );
        defs
    }

    /// Filters `self` down to safe single-writer definitions whose signal is in
    /// `available_wires` or `available_outputs`, looking up only in-scope signals via
    /// `by_sig` instead of scanning all `self.entries` across the whole `FlatDesign`.
    pub fn filter_safe_for_available(
        &self,
        flat: &FlatDesign,
        unshadowed_written_regs: &HashSet<FlatSigId>,
        available_wires: &HashSet<FlatSigId>,
        available_outputs: &HashSet<FlatSigId>,
    ) -> WireDefs<'a> {
        if self.entries.is_empty() || (available_wires.is_empty() && available_outputs.is_empty()) {
            return WireDefs::default();
        }
        let mut defs = WireDefs::with_capacity_and_hasher(
            (available_wires.len() + available_outputs.len()).min(self.entries.len()),
            Default::default(),
        );
        for &sig in available_wires.iter().chain(available_outputs.iter()) {
            let Some(&ei) = self.by_sig.get(&sig) else {
                continue;
            };
            let entry = &self.entries[ei];
            if entry_reads_safe(
                &entry.reads,
                flat,
                unshadowed_written_regs,
                |r| available_wires.contains(&r),
                |r| available_outputs.contains(&r),
                None,
            ) {
                defs.insert(entry.sig, entry.rhs);
            }
        }
        defs
    }

    pub fn filter_safe(
        &self,
        flat: &FlatDesign,
        unshadowed_written_regs: &HashSet<FlatSigId>,
        available_wires: &HashSet<FlatSigId>,
        available_outputs: &HashSet<FlatSigId>,
    ) -> WireDefs<'a> {
        self.filter_safe_with_port_inputs(
            flat,
            unshadowed_written_regs,
            available_wires,
            available_outputs,
            None,
        )
    }

    pub fn filter_safe_with_port_inputs(
        &self,
        flat: &FlatDesign,
        unshadowed_written_regs: &HashSet<FlatSigId>,
        available_wires: &HashSet<FlatSigId>,
        available_outputs: &HashSet<FlatSigId>,
        allowed_port_inputs: Option<&HashMap<FlatSigId, String>>,
    ) -> WireDefs<'a> {
        let n_sigs = flat.signals.len();
        let forbidden = sig_mask_from_set(n_sigs, unshadowed_written_regs);
        let avail_w = sig_mask_from_set(n_sigs, available_wires);
        let avail_o = sig_mask_from_set(n_sigs, available_outputs);
        let port_ok = allowed_port_inputs.map(|m| {
            let mut flags = vec![false; n_sigs];
            for &s in m.keys() {
                if let Some(slot) = flags.get_mut(s.0 as usize) {
                    *slot = true;
                }
            }
            flags
        });

        let mut defs = WireDefs::with_capacity_and_hasher(self.entries.len(), Default::default());
        for entry in &self.entries {
            let safe = entry.reads.iter().all(|&r| {
                let idx = r.0 as usize;
                if idx >= n_sigs || forbidden[idx] {
                    return false;
                }
                match flat.signal(r).kind {
                    SignalKind::Wire => avail_w[idx],
                    SignalKind::PortOutput => avail_o[idx],
                    SignalKind::PortInput => port_ok.as_ref().is_none_or(|p| p[idx]),
                    SignalKind::Reg => true,
                }
            });
            if safe {
                defs.insert(entry.sig, entry.rhs);
            }
        }
        defs
    }
}

/// Builds a map of simple single-whole-assign combinational wires in `flat` whose RHS does not
/// read any unshadowed register that could be mutated during `seq` execution and only references
/// wires and output ports that are in scope at the expansion site.
#[allow(dead_code)]
pub fn collect_safe_wire_defs<'a>(
    flat: &'a FlatDesign,
    unshadowed_written_regs: &HashSet<FlatSigId>,
    available_wires: &HashSet<FlatSigId>,
    available_outputs: &HashSet<FlatSigId>,
) -> WireDefs<'a> {
    WireDefIndex::build(flat).filter_safe(
        flat,
        unshadowed_written_regs,
        available_wires,
        available_outputs,
    )
}

/// Pre-processes a `Vec<Stmt>` by fusing identical sibling `if`s, factoring common `A || B_i`
/// conditions, factoring common `G && C_i` conditions, and coalescing contiguous constant bit-slice writes.
pub fn optimize_seq_stmts(stmts: &[Stmt], wire_defs: &WireDefs<'_>, flat: &FlatDesign) -> Vec<Stmt> {
    let mut cur = stmts.to_vec();
    let empty_enclosing = HashSet::new();
    for _ in 0..3 {
        let before_len = cur.len();
        cur = fuse_sibling_ifs(cur);
        cur = factor_common_bitor_ifs(cur);
        cur = factor_common_bitand_ifs(cur, wire_defs, &empty_enclosing);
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
    let mut cached_for_idx: Option<usize> = None;
    let mut cached_cond_reads: HashSet<FlatSigId> = HashSet::new();
    let mut cached_prev_writes: HashSet<FlatSigId> = HashSet::new();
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
            let last_idx = out.len().wrapping_sub(1);
            let can_merge = if let Some(Stmt::If {
                cond: prev_cond,
                then_stmts: prev_then,
                else_stmts: prev_else,
            }) = out.last()
                && *prev_cond == cond
            {
                if cached_for_idx != Some(last_idx) {
                    cached_for_idx = Some(last_idx);
                    cached_cond_reads.clear();
                    collect_expr_sigs(&cond, &mut cached_cond_reads);
                    cached_prev_writes.clear();
                    visit_stmt_sig_io(
                        prev_then,
                        &mut |w| {
                            cached_prev_writes.insert(w);
                        },
                        &mut |_| {},
                    );
                    visit_stmt_sig_io(
                        prev_else,
                        &mut |w| {
                            cached_prev_writes.insert(w);
                        },
                        &mut |_| {},
                    );
                }
                !cached_cond_reads
                    .iter()
                    .any(|s| cached_prev_writes.contains(s))
            } else {
                false
            };
            if can_merge {
                visit_stmt_sig_io(
                    &then_stmts,
                    &mut |w| {
                        cached_prev_writes.insert(w);
                    },
                    &mut |_| {},
                );
                visit_stmt_sig_io(
                    &else_stmts,
                    &mut |w| {
                        cached_prev_writes.insert(w);
                    },
                    &mut |_| {},
                );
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
                cached_for_idx = None;
                out.push(Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                });
            }
        } else {
            cached_for_idx = None;
            out.push(stmt);
        }
    }
    out
}

/// Factors runs of `N >= 2` sibling `if (A || ... || B_i) { T_i } else { E_i }` with common
/// flattened `BitOr` leaf `A` into `if (A) { T_0..T_{N-1} } else { if (B_0) T_0 else E_0; ... }`.
fn factor_common_bitor_ifs(stmts: Vec<Stmt>) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    let mut i = 0;
    while i < stmts.len() {
        let Some(shared_a) = find_common_bitor_pair_leaf(&stmts, i).cloned() else {
            out.push(match stmts[i].clone() {
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => Stmt::If {
                    cond,
                    then_stmts: factor_common_bitor_ifs(then_stmts),
                    else_stmts: factor_common_bitor_ifs(else_stmts),
                },
                other => other,
            });
            i += 1;
            continue;
        };
        let mut j = i + 2;
        while j < stmts.len() {
            let Some(leaves) = extract_bitor_leaves(&stmts[j]) else {
                break;
            };
            if !leaves.contains(&&shared_a) {
                break;
            }
            j += 1;
        }
        let safe = (j - i) >= 2 && !stmt_writes_any_read_of(&stmts[i..j], &shared_a);
        if safe {
            let mut merged_then = Vec::new();
            let mut merged_else = Vec::new();
            for s in &stmts[i..j] {
                let Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } = s
                else {
                    unreachable!()
                };
                let b_expr = remove_one_bitor_leaf(cond, &shared_a);
                merged_then.extend(then_stmts.iter().cloned());
                merged_else.push(Stmt::If {
                    cond: b_expr,
                    then_stmts: then_stmts.clone(),
                    else_stmts: else_stmts.clone(),
                });
            }
            out.push(Stmt::If {
                cond: shared_a,
                then_stmts: factor_common_bitor_ifs(merged_then),
                else_stmts: factor_common_bitor_ifs(merged_else),
            });
            i = j;
        } else {
            out.push(stmts[i].clone());
            i += 1;
        }
    }
    out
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

fn extract_bitor_leaves(stmt: &Stmt) -> Option<Vec<&Expr>> {
    let Stmt::If { cond, .. } = stmt else {
        return None;
    };
    let mut leaves = Vec::new();
    collect_bitor_cond_leaves(cond, &mut leaves);
    (leaves.len() >= 2).then_some(leaves)
}

fn find_common_bitor_pair_leaf(stmts: &[Stmt], i: usize) -> Option<&Expr> {
    if i + 1 >= stmts.len() {
        return None;
    }
    let l0 = extract_bitor_leaves(&stmts[i])?;
    let l1 = extract_bitor_leaves(&stmts[i + 1])?;
    l0.into_iter().find(|a| l1.contains(a))
}

fn remove_one_bitor_leaf(cond: &Expr, drop_leaf: &Expr) -> Expr {
    let mut leaves = Vec::new();
    collect_bitor_cond_leaves(cond, &mut leaves);
    let mut removed = false;
    let mut kept: Vec<Expr> = Vec::with_capacity(leaves.len());
    for l in leaves {
        if !removed && l == drop_leaf {
            removed = true;
            continue;
        }
        kept.push(l.clone());
    }
    let mut it = kept.into_iter();
    let first = it.next().expect("at least 1 remaining BitOr leaf");
    it.fold(first, |acc, rhs| Expr::Binary {
        op: BinaryOp::BitOr,
        lhs: Box::new(acc),
        rhs: Box::new(rhs),
        width: 1,
    })
}

/// Factors runs of `N >= 4` sibling empty-else `if (G && C_i)` sharing an outer 1-bit `Signal` `G`
/// (expanded through `wire_defs`) into `if (G) { ... }` idempotently via `enclosing_guards`.
fn factor_common_bitand_ifs(
    stmts: Vec<Stmt>,
    wire_defs: &WireDefs<'_>,
    enclosing_guards: &HashSet<FlatSigId>,
) -> Vec<Stmt> {
    let extract_sig_terms = |stmt: &Stmt| -> Option<Vec<FlatSigId>> {
        let Stmt::If {
            cond, else_stmts, ..
        } = stmt
        else {
            return None;
        };
        if !else_stmts.is_empty() {
            return None;
        }
        let mut terms = Vec::new();
        flatten_bitand(cond, wire_defs, 0, &mut terms);
        if terms.len() < 2 {
            return None;
        }
        let sigs: Vec<FlatSigId> = terms
            .into_iter()
            .filter_map(|t| match t {
                Expr::Signal { id, width: 1 } => {
                    let s = FlatSigId(id.0);
                    (!enclosing_guards.contains(&s)).then_some(s)
                }
                _ => None,
            })
            .collect();
        (!sigs.is_empty()).then_some(sigs)
    };

    let mut out = Vec::with_capacity(stmts.len());
    let mut i = 0;
    while i < stmts.len() {
        let shared_sig = if i + 3 < stmts.len()
            && let Some(s0) = extract_sig_terms(&stmts[i])
            && let Some(s1) = extract_sig_terms(&stmts[i + 1])
        {
            s0.into_iter().find(|s| s1.contains(s))
        } else {
            None
        };
        if let Some(gsig) = shared_sig {
            let mut j = i + 2;
            while j < stmts.len()
                && let Some(sj) = extract_sig_terms(&stmts[j])
                && sj.contains(&gsig)
            {
                j += 1;
            }
            let cond_expr = Expr::Signal {
                id: SignalId(gsig.0),
                width: 1,
            };
            if (j - i) >= 4 && !stmt_writes_any_read_of(&stmts[i..j], &cond_expr) {
                let mut inner_guards = enclosing_guards.clone();
                inner_guards.insert(gsig);
                let inner = factor_common_bitand_ifs(stmts[i..j].to_vec(), wire_defs, &inner_guards);
                out.push(Stmt::If {
                    cond: cond_expr,
                    then_stmts: inner,
                    else_stmts: Vec::new(),
                });
                i = j;
                continue;
            }
        }
        out.push(match stmts[i].clone() {
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let mut then_g = enclosing_guards.clone();
                let mut terms = Vec::new();
                flatten_bitand(&cond, wire_defs, 0, &mut terms);
                for t in terms {
                    if let Expr::Signal { id, width: 1 } = t {
                        then_g.insert(FlatSigId(id.0));
                    }
                }
                Stmt::If {
                    cond,
                    then_stmts: factor_common_bitand_ifs(then_stmts, wire_defs, &then_g),
                    else_stmts: factor_common_bitand_ifs(else_stmts, wire_defs, enclosing_guards),
                }
            }
            other => other,
        });
        i += 1;
    }
    out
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
    /// Strided slice of signal `sig` at `base_lo + i * stride` of width `elem_w` (`<= 1024`).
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

/// One write port `(enable, destination_index)` of a decoded multi-port one-hot matrix.
#[derive(Debug, Clone)]
pub struct MultiPortOneHotPort {
    pub en: Expr,
    pub dst: Expr,
}

/// Decoded multi-port one-hot matrix: `hit_sigs[j][p] == written[p * num_slots + base_slot + j]`
/// where `written[p * num_slots .. +num_slots] = Mux(en_p, 1 << dst_p, 0)`.
#[derive(Debug, Clone)]
pub struct MultiPortOneHotMatrix {
    pub base_slot: u32,
    pub ports: Vec<MultiPortOneHotPort>,
}

/// One slot-indexed 1-bit mask term inside a `BitOr` mask disjunction across `i in 0..N`.
#[derive(Debug, Clone)]
pub enum OrMaskTerm {
    /// `(inv_guards) && (inverted ? !sig[base_lo + i] : sig[base_lo + i])`.
    MaskSlice {
        sig: FlatSigId,
        sig_w: u32,
        base_lo: u32,
        inverted: bool,
        inv_guards: Vec<Expr>,
    },
    /// `(inv_guards) && (idx_expr == i)`.
    SingleIndexEq {
        idx_expr: Expr,
        inv_guards: Vec<Expr>,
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
    /// Disjunction of mask terms over `i in 0..N`:
    /// `inv_guards && (or_term_0(i) || or_term_1(i) || ...) && slot_guards(i)`.
    OrMask {
        or_terms: Vec<OrMaskTerm>,
        inv_guards: Vec<Expr>,
        slot_guards: Vec<IndexedExpr>,
    },
}

/// A recognized compressed action for a contiguous run of `N` per-slot statements.
#[derive(Debug, Clone)]
pub enum IndexedAction {
    /// Whole-word bitmask clear/set: `for i in 0..N: if (or_terms[i]) sig[base+i] = val` (0 or 1).
    BitmaskConstUpdate {
        sig: FlatSigId,
        base_lo: u32,
        count: u32,
        val_bit: u8,
        /// Disjunction of terms over `0..count` whose masks are ORed together.
        or_terms: Vec<OrMaskTerm>,
    },
    /// Assign `sig[base..base+N]` = `inv ? (1 << idx) : 0` (from `sig[base+i] = inv && (idx == i)`).
    OneHotBitAssign {
        sig: FlatSigId,
        base_lo: u32,
        count: u32,
        inv_guards: Vec<Expr>,
        idx_expr: Expr,
    },
    /// Guarded indexed write block: `if (guard(i)) { then_stmts/then_actions } else { else_actions }`.
    Guarded {
        count: u32,
        guard: IndexedGuard,
        then_stmts: Vec<IndexedStmt>,
        /// Optional decomposed independent actions executed under `AllowMask` when `guard` is `BitmaskScan`.
        then_actions: Vec<IndexedAction>,
        /// Sub-actions executed in the `else` branch (all parameterized over the same `0..count`).
        else_actions: Vec<IndexedAction>,
    },
    /// Unconditional per-slot slice write (emitted over active bits / word-wide bitwise ops).
    MaskedWrite {
        count: u32,
        write: IndexedWrite,
    },
    /// Direct multi-port one-hot write bypassing decoded `written`/`hit_k` wires.
    MultiPortOneHotWrite {
        target_sig: FlatSigId,
        target_lo0: u32,
        target_stride: u32,
        elem_w: u32,
        count: u32,
        matrix: MultiPortOneHotMatrix,
        select: SelectOneHotMatch,
    },
}

/// Matches a contiguous run of `N >= 2` statements starting at `stmts[0]` that can be compressed
/// into an `IndexedAction` (returning `(consumed_count, action)`).
pub fn match_indexed_seq_run(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: &HashSet<FlatSigId>,
) -> Option<(usize, IndexedAction)> {
    match_indexed_seq_run_scoped(
        stmts,
        wire_defs,
        guaranteed_onehot,
        flat,
        SigSetRef(&[in_scope_wires]),
    )
}

pub fn match_indexed_seq_run_scoped(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
) -> Option<(usize, IndexedAction)> {
    if stmts.len() < 2 {
        return None;
    }

    // 1. Try `sig[base + i] = G && (idx == i)` across `i = 0..N` (e.g. `waiting[i] = allocated_i` inside `if (flush)`).
    if let Some((n, act)) = match_onehot_bit_assign_run(stmts, wire_defs, flat) {
        return Some((n, act));
    }

    // 2. Try multi-port one-hot register write `if (|hit_k) target[lo + k*stride] = data.selectOneHot(hit_k)`.
    if let Some((n, act)) = match_multiport_onehot_write_run(stmts, flat, in_scope_wires) {
        return Some((n, act));
    }

    // 3. Try `Stmt::If` run across `i = 0..N` (`SingleIndex` supports up to 4096; bitmask modes <= 64).
    if !matches!(stmts[0], Stmt::If { .. }) {
        return None;
    }
    // Determine maximal run length `n` of structurally parallel `Stmt::If`s,
    // stopping before the start of a second back-to-back loop (e.g. `s=0` then `s=1` where
    // `idx == 0` repeats, or where `parse_parallel_if_run` succeeds on a shorter 64-slot prefix).
    let starts_with_eq0 = stmt_has_eq_zero(&stmts[0], wire_defs);
    let scan_limit = if starts_with_eq0 { 4096 } else { 64 };
    let mut max_n = 1usize;
    while max_n < stmts.len() && max_n < scan_limit && matches!(stmts[max_n], Stmt::If { .. }) {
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

    if let Some(action) = parse_parallel_if_run(
        &stmts[..max_n],
        wire_defs,
        guaranteed_onehot,
        flat,
        in_scope_wires,
    ) {
        return Some((max_n, action));
    }
    if max_n > 64 {
        let action = parse_parallel_if_run(
            &stmts[..64],
            wire_defs,
            guaranteed_onehot,
            flat,
            in_scope_wires,
        )?;
        return Some((64, action));
    }
    None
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
        let (idx_expr, invs) =
            extract_single_index_conjunct(rhs, expected_i as u64, wire_defs)?;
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
    in_scope_wires: SigSetRef<'_>,
) -> Option<IndexedAction> {
    let n = stmts.len();
    if !(2..=4096).contains(&n) {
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

    // Special fast path: `if (or_terms[i]) { sig[base+i] = const_bit; }` with empty else!
    if n <= 64
        && elses.iter().all(|e| e.is_empty())
        && thens.iter().all(|t| t.len() == 1)
        && let Some(bm) = try_parse_bitmask_const_update(&conds, &thens, wire_defs, flat)
    {
        return Some(bm);
    }

    // Parse condition into an `IndexedGuard`.
    let guard = parse_indexed_guard(&conds, wire_defs, guaranteed_onehot)?;

    // Parse `else` statements (may be 0, 1, or more parallel `Stmt::If`s!).
    let else_len = elses[0].len();
    let mut else_actions = Vec::with_capacity(else_len);
    let mut else_writes: Vec<SlotAccess> = Vec::new();
    let mut else_written_sigs = HashSet::new();
    for k in 0..else_len {
        let col: Vec<Stmt> = elses.iter().map(|e| e[k].clone()).collect();
        let ea = parse_parallel_if_run(
            &col,
            wire_defs,
            guaranteed_onehot,
            flat,
            in_scope_wires,
        )?;
        let mut ea_writes = Vec::new();
        collect_action_slot_writes(&ea, &mut ea_writes);
        if !else_writes.is_empty()
            && (action_cross_reads_any(&ea, &else_writes, &else_written_sigs)
                || writes_cross_overlap(&ea_writes, &else_writes))
        {
            return None;
        }
        collect_action_written_sigs(&ea, &mut else_written_sigs);
        else_writes.extend(ea_writes);
        else_actions.push(ea);
    }

    // For BitmaskScan, try decomposing `then` statements into independent `then_actions`
    // (e.g. MaskedWrite, BitmaskConstUpdate, SingleIndex) executed under `AllowMask`.
    if let IndexedGuard::BitmaskScan { mask_sig, .. } = &guard
        && let Some((then_actions, then_written_sigs)) = try_decompose_bitmask_then(
            &conds,
            &thens,
            wire_defs,
            guaranteed_onehot,
            flat,
            in_scope_wires,
        )
    {
        let mut then_writes = Vec::new();
        for ta in &then_actions {
            collect_action_slot_writes(ta, &mut then_writes);
        }
        let mut all_written_sigs = then_written_sigs.clone();
        all_written_sigs.extend(&else_written_sigs);
        if !all_written_sigs.contains(mask_sig)
            && !guard_inv_reads_any(&guard, &all_written_sigs)
            && !writes_cross_overlap(&then_writes, &else_writes)
            && !else_actions
                .iter()
                .any(|ea| action_cross_reads_any(ea, &then_writes, &then_written_sigs))
        {
            return Some(IndexedAction::Guarded {
                count: n as u32,
                guard,
                then_stmts: Vec::new(),
                then_actions,
                else_actions,
            });
        }
    }

    // Parse `then` statements: slice assignments or nested `if` statements over slot `i`.
    let then_len = thens[0].len();
    let mut then_stmts = Vec::with_capacity(then_len);
    for k in 0..then_len {
        let col: Vec<&Stmt> = thens.iter().map(|t| &t[k]).collect();
        then_stmts.push(parse_indexed_stmt(&col, &conds, wire_defs, flat)?);
    }

    let mut then_writes = Vec::new();
    collect_stmts_slot_writes(&then_stmts, &mut then_writes);
    let mut then_written_sigs = HashSet::new();
    collect_action_written_sigs_from_stmts(&then_stmts, &mut then_written_sigs);
    let mut all_written_sigs = then_written_sigs.clone();
    all_written_sigs.extend(&else_written_sigs);
    if guard_inv_reads_any(&guard, &all_written_sigs)
        || stmts_inv_reads_any(&then_stmts, &all_written_sigs)
    {
        return None;
    }
    if !else_actions.is_empty() {
        if writes_cross_overlap(&then_writes, &else_writes) {
            return None;
        }
        match &guard {
            IndexedGuard::SingleIndex { .. } | IndexedGuard::OneHotMask { .. } => {
                if stmts_cross_reads_any(&then_stmts, &else_writes, &else_written_sigs)
                    || else_actions
                        .iter()
                        .any(|ea| action_inv_reads_any(ea, &then_written_sigs))
                {
                    return None;
                }
            }
            IndexedGuard::BitmaskScan { .. } | IndexedGuard::OrMask { .. } => {
                if else_actions
                    .iter()
                    .any(|ea| action_cross_reads_any(ea, &then_writes, &then_written_sigs))
                {
                    return None;
                }
            }
        }
    }

    Some(IndexedAction::Guarded {
        count: n as u32,
        guard,
        then_stmts,
        then_actions: Vec::new(),
        else_actions,
    })
}

fn try_decompose_bitmask_then(
    conds: &[&Expr],
    thens: &[&[Stmt]],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
) -> Option<(Vec<IndexedAction>, HashSet<FlatSigId>)> {
    let n = conds.len() as u32;
    let then_len = thens[0].len();
    if then_len == 0 {
        return None;
    }
    let mut then_actions = Vec::with_capacity(then_len);
    let mut prior_written = HashSet::new();
    let mut prior_writes: Vec<SlotAccess> = Vec::new();
    let mut has_accelerated_action = false;

    for k in 0..then_len {
        let col: Vec<&Stmt> = thens.iter().map(|t| &t[k]).collect();
        let action = match col[0] {
            Stmt::If { .. } => {
                let col_owned: Vec<Stmt> = col.iter().map(|s| (*s).clone()).collect();
                has_accelerated_action = true;
                parse_parallel_if_run(
                    &col_owned,
                    wire_defs,
                    guaranteed_onehot,
                    flat,
                    in_scope_wires,
                )?
            }
            Stmt::Assign { .. } => {
                let write = parse_indexed_write(&col, conds, wire_defs, flat)?;
                if write.elem_w == 1 && write.stride == 1 {
                    has_accelerated_action = true;
                }
                let self_set = HashSet::from([write.sig]);
                if indexed_expr_inv_reads_any(&write.rhs, &self_set) {
                    return None;
                }
                IndexedAction::MaskedWrite { count: n, write }
            }
            _ => return None,
        };
        let mut action_writes = Vec::new();
        collect_action_slot_writes(&action, &mut action_writes);
        if action_mask_or_inv_reads_any(&action, &prior_written)
            || writes_cross_overlap(&action_writes, &prior_writes)
        {
            return None;
        }
        collect_action_written_sigs(&action, &mut prior_written);
        prior_writes.extend(action_writes);
        then_actions.push(action);
    }

    if !has_accelerated_action {
        return None;
    }
    Some((then_actions, prior_written))
}

/// Checks if a signal is readable as an invariant expression inside lifted one-hot matrix code
/// (wire already in scope at the expansion site, or primary input port; never an unshadowed reg).
fn is_readable_matrix_sig(
    sig: FlatSigId,
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
) -> bool {
    match flat.signal(sig).kind {
        SignalKind::Wire => in_scope_wires.contains(&sig),
        SignalKind::PortInput => true,
        SignalKind::Reg | SignalKind::PortOutput => false,
    }
}

fn match_shl_one(mut expr: &Expr, min_width: u32) -> Option<Expr> {
    loop {
        if expr.width() < min_width {
            return None;
        }
        match expr {
            Expr::ZeroExtend { operand, .. } => expr = operand.as_ref(),
            Expr::Slice { operand, lo: 0, .. } => expr = operand.as_ref(),
            _ => break,
        }
    }
    let Expr::Binary {
        op: BinaryOp::Shl,
        lhs,
        rhs,
        width,
    } = expr
    else {
        return None;
    };
    if *width < min_width {
        return None;
    }
    let mut lhs_inner = lhs.as_ref();
    while let Expr::ZeroExtend { operand, .. } = lhs_inner {
        lhs_inner = operand.as_ref();
    }
    let Expr::Const(c) = lhs_inner else {
        return None;
    };
    if c.as_u128() != Some(1) || rhs.width() > 64 {
        return None;
    }
    Some(rhs.as_ref().clone())
}

fn match_onehot_port_rhs(rhs: &Expr, num_slots: u32) -> Option<MultiPortOneHotPort> {
    if let Expr::Mux {
        cond,
        then_val,
        else_val,
        width,
    } = rhs
        && *width == num_slots
        && cond.width() == 1
    {
        if let Expr::Const(c) = else_val.as_ref()
            && c.as_u128() == Some(0)
            && let Some(dst) = match_shl_one(then_val, num_slots)
        {
            return Some(MultiPortOneHotPort {
                en: cond.as_ref().clone(),
                dst,
            });
        }
        if let Expr::Const(c) = then_val.as_ref()
            && c.as_u128() == Some(0)
            && let Some(dst) = match_shl_one(else_val, num_slots)
        {
            return Some(MultiPortOneHotPort {
                en: Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(cond.as_ref().clone()),
                    width: 1,
                },
                dst,
            });
        }
    } else if rhs.width() == num_slots
        && let Some(dst) = match_shl_one(rhs, num_slots)
    {
        return Some(MultiPortOneHotPort {
            en: Expr::Const(BitConst::from_u64(1, 1)),
            dst,
        });
    }
    None
}

/// Verifies that `hit_sigs[0..N]` decode consecutive columns `base_slot + j` (`j = 0..N`) of a
/// single `P * num_slots` one-hot write matrix `written[p * num_slots .. +num_slots] = Mux(en_p, 1 << dst_p, 0)`,
/// and that every signal read by `(en_p, dst_p)` is a `Wire` in `in_scope_wires` (or `PortInput`).
pub fn match_multiport_onehot_matrix(
    hit_sigs: &[FlatSigId],
    flat: &FlatDesign,
    in_scope_wires: &HashSet<FlatSigId>,
) -> Option<MultiPortOneHotMatrix> {
    match_multiport_onehot_matrix_scoped(hit_sigs, flat, SigSetRef(&[in_scope_wires]))
}

fn match_multiport_onehot_matrix_scoped(
    hit_sigs: &[FlatSigId],
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
) -> Option<MultiPortOneHotMatrix> {
    let n = hit_sigs.len();
    if n < 2 {
        return None;
    }
    let p_count = flat.signal(hit_sigs[0]).width;
    if !(2..=64).contains(&p_count) {
        return None;
    }

    let mut hit_idx: HashMap<FlatSigId, usize> = HashMap::with_capacity(n);
    for (j, &hsig) in hit_sigs.iter().enumerate() {
        let info = flat.signal(hsig);
        if info.kind != SignalKind::Wire || info.width != p_count {
            return None;
        }
        if hit_idx.insert(hsig, j).is_some() {
            return None;
        }
    }

    for cb in &flat.comb_blocks {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        collect_stmt_sig_io(&cb.stmts, &mut ws, &mut rs);
        if ws.iter().any(|s| hit_idx.contains_key(s)) {
            return None;
        }
    }

    let mut per_hit_assigns: Vec<Vec<(u32, u32, &Expr)>> = vec![Vec::new(); n];
    for a in &flat.assigns {
        let s = FlatSigId(a.lhs.signal().0);
        if let Some(&j) = hit_idx.get(&s) {
            let LValue::Slice { lo, width, .. } = a.lhs else {
                return None;
            };
            if width != 1 || lo >= p_count {
                return None;
            }
            per_hit_assigns[j].push((lo, width, &a.rhs));
        }
    }
    for assigns in &per_hit_assigns {
        if assigns.len() != p_count as usize {
            return None;
        }
    }

    // Extract matrix signal and slot layout from hit[0], port 0.
    let &(lo0, _, rhs0) = per_hit_assigns[0].iter().find(|(lo, _, _)| *lo == 0)?;
    let _ = lo0;
    let Expr::Slice {
        operand: m_op,
        hi: m_hi0,
        lo: m_lo0,
    } = rhs0
    else {
        return None;
    };
    if m_hi0 != m_lo0 {
        return None;
    }
    let Expr::Signal {
        id: m_id,
        width: matrix_w,
    } = m_op.as_ref()
    else {
        return None;
    };
    let matrix_sig = FlatSigId(m_id.0);
    if flat.signal(matrix_sig).kind != SignalKind::Wire
        || matrix_w % p_count != 0
        || *matrix_w > 1024
    {
        return None;
    }
    let num_slots = *matrix_w / p_count;
    let base_slot = *m_lo0;
    if base_slot + (n as u32) > num_slots {
        return None;
    }

    // Verify all hit[j][p] == Slice(matrix_sig, p * num_slots + base_slot + j).
    for (j, assigns) in per_hit_assigns.iter().enumerate() {
        let mut seen_ports = 0u64;
        for &(p, _, rhs) in assigns {
            seen_ports |= 1u64 << p;
            let expected_bit = p * num_slots + base_slot + j as u32;
            let Expr::Slice { operand, hi, lo } = rhs else {
                return None;
            };
            if *hi != *lo || *lo != expected_bit {
                return None;
            }
            let Expr::Signal { id, width } = operand.as_ref() else {
                return None;
            };
            if FlatSigId(id.0) != matrix_sig || *width != *matrix_w {
                return None;
            }
        }
        if seen_ports != if p_count == 64 { u64::MAX } else { (1u64 << p_count) - 1 } {
            return None;
        }
    }

    // Verify `matrix_sig` is untouched in comb blocks and defined solely by `p_count` port slices.
    for cb in &flat.comb_blocks {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        collect_stmt_sig_io(&cb.stmts, &mut ws, &mut rs);
        if ws.contains(&matrix_sig) {
            return None;
        }
    }
    let mut matrix_slices: Vec<(u32, &Expr)> = Vec::with_capacity(p_count as usize);
    for a in &flat.assigns {
        if FlatSigId(a.lhs.signal().0) == matrix_sig {
            let LValue::Slice { lo, width, .. } = a.lhs else {
                return None;
            };
            if width != num_slots || lo % num_slots != 0 {
                return None;
            }
            matrix_slices.push((lo / num_slots, &a.rhs));
        }
    }
    if matrix_slices.len() != p_count as usize {
        return None;
    }
    matrix_slices.sort_by_key(|(p, _)| *p);

    let mut ports = Vec::with_capacity(p_count as usize);
    let mut rs = HashSet::new();
    for p in 0..p_count {
        let (got_p, rhs) = matrix_slices[p as usize];
        if got_p != p {
            return None;
        }
        let port = match_onehot_port_rhs(rhs, num_slots)?;
        rs.clear();
        collect_expr_sigs(&port.en, &mut rs);
        collect_expr_sigs(&port.dst, &mut rs);
        if !rs
            .iter()
            .all(|&r| is_readable_matrix_sig(r, flat, in_scope_wires))
        {
            return None;
        }
        ports.push(port);
    }

    Some(MultiPortOneHotMatrix { base_slot, ports })
}

fn extract_redor_hit_sig(cond: &Expr) -> Option<FlatSigId> {
    match cond {
        Expr::Unary {
            op: UnaryOp::RedOr,
            operand,
            width: 1,
        } => {
            if let Expr::Signal { id, .. } = operand.as_ref() {
                Some(FlatSigId(id.0))
            } else {
                None
            }
        }
        Expr::Binary {
            op: BinaryOp::Neq,
            lhs,
            rhs,
            width: 1,
        } => {
            if let (Expr::Signal { id, .. }, Expr::Const(c))
            | (Expr::Const(c), Expr::Signal { id, .. }) = (lhs.as_ref(), rhs.as_ref())
                && c.as_u128() == Some(0)
            {
                Some(FlatSigId(id.0))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn match_multiport_onehot_write_run(
    stmts: &[Stmt],
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
) -> Option<(usize, IndexedAction)> {
    let parse_one = |s: &Stmt| -> Option<(FlatSigId, FlatSigId, u32, u32, SelectOneHotMatch)> {
        let Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } = s
        else {
            return None;
        };
        if !else_stmts.is_empty() || then_stmts.len() != 1 {
            return None;
        }
        let hit_sig = extract_redor_hit_sig(cond)?;
        let Stmt::Assign {
            lhs: LValue::Slice { signal, lo, width },
            rhs,
        } = &then_stmts[0]
        else {
            return None;
        };
        let oh = match_select_onehot(rhs)?;
        if oh.mask_sig != hit_sig || oh.mask_lo != 0 || oh.count != oh.mask_w || oh.elem_w != *width
        {
            return None;
        }
        Some((hit_sig, FlatSigId(signal.0), *lo, *width, oh))
    };

    let (hit0, target0, lo0, elem_w0, oh0) = parse_one(&stmts[0])?;
    if elem_w0 == 0 || elem_w0 > 1024 || oh0.base_sig == target0 {
        return None;
    }
    if flat.signal(oh0.base_sig).kind == SignalKind::Wire
        && !in_scope_wires.contains(&oh0.base_sig)
    {
        return None;
    }
    if flat.signal(oh0.base_sig).kind == SignalKind::PortOutput {
        return None;
    }

    let (hit1, target1, lo1, elem_w1, oh1) = parse_one(&stmts[1])?;
    if target1 != target0
        || elem_w1 != elem_w0
        || lo1 <= lo0
        || oh1.base_sig != oh0.base_sig
        || oh1.base_w != oh0.base_w
        || oh1.base_lo != oh0.base_lo
        || oh1.stride != oh0.stride
        || oh1.elem_w != oh0.elem_w
        || oh1.count != oh0.count
    {
        return None;
    }
    let target_stride = lo1 - lo0;
    let mut hit_sigs = vec![hit0, hit1];
    for s in stmts.iter().skip(2) {
        let Some((hit_j, target_j, lo_j, elem_w_j, oh_j)) = parse_one(s) else {
            break;
        };
        let Some(expected_lo) = lo0.checked_add((hit_sigs.len() as u32).checked_mul(target_stride)?)
        else {
            break;
        };
        if target_j != target0
            || elem_w_j != elem_w0
            || lo_j != expected_lo
            || oh_j.base_sig != oh0.base_sig
            || oh_j.base_w != oh0.base_w
            || oh_j.base_lo != oh0.base_lo
            || oh_j.stride != oh0.stride
            || oh_j.elem_w != oh0.elem_w
            || oh_j.count != oh0.count
        {
            break;
        }
        hit_sigs.push(hit_j);
    }

    let n = hit_sigs.len() as u32;
    if lo0 + (n - 1) * target_stride + elem_w0 > flat.signal(target0).width {
        return None;
    }
    let matrix = match_multiport_onehot_matrix_scoped(&hit_sigs, flat, in_scope_wires)?;
    if matrix.ports.len() as u32 != oh0.count {
        return None;
    }

    Some((
        n as usize,
        IndexedAction::MultiPortOneHotWrite {
            target_sig: target0,
            target_lo0: lo0,
            target_stride,
            elem_w: elem_w0,
            count: n,
            matrix,
            select: oh0,
        },
    ))
}

#[derive(Debug, Clone, Copy)]
struct SlotAccess {
    sig: FlatSigId,
    base_lo: u32,
    stride: u32,
    elem_w: u32,
}

fn slots_cross_disjoint(a: SlotAccess, b: SlotAccess) -> bool {
    a.stride > 0
        && a.stride == b.stride
        && u64::from(a.base_lo) + u64::from(a.elem_w) <= u64::from(b.base_lo) + u64::from(a.stride)
        && u64::from(b.base_lo) + u64::from(b.elem_w) <= u64::from(a.base_lo) + u64::from(a.stride)
}

fn collect_stmts_slot_writes(stmts: &[IndexedStmt], out: &mut Vec<SlotAccess>) {
    for s in stmts {
        match s {
            IndexedStmt::Write(w) => out.push(SlotAccess {
                sig: w.sig,
                base_lo: w.base_lo,
                stride: w.stride,
                elem_w: w.elem_w,
            }),
            IndexedStmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                collect_stmts_slot_writes(then_stmts, out);
                collect_stmts_slot_writes(else_stmts, out);
            }
        }
    }
}

fn collect_action_slot_writes(action: &IndexedAction, out: &mut Vec<SlotAccess>) {
    match action {
        IndexedAction::BitmaskConstUpdate { sig, base_lo, .. }
        | IndexedAction::OneHotBitAssign { sig, base_lo, .. } => {
            out.push(SlotAccess {
                sig: *sig,
                base_lo: *base_lo,
                stride: 1,
                elem_w: 1,
            });
        }
        IndexedAction::MaskedWrite { write, .. } => {
            out.push(SlotAccess {
                sig: write.sig,
                base_lo: write.base_lo,
                stride: write.stride,
                elem_w: write.elem_w,
            });
        }
        IndexedAction::MultiPortOneHotWrite {
            target_sig,
            target_lo0,
            target_stride,
            elem_w,
            ..
        } => {
            out.push(SlotAccess {
                sig: *target_sig,
                base_lo: *target_lo0,
                stride: *target_stride,
                elem_w: *elem_w,
            });
        }
        IndexedAction::Guarded {
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            collect_stmts_slot_writes(then_stmts, out);
            for ta in then_actions {
                collect_action_slot_writes(ta, out);
            }
            for ea in else_actions {
                collect_action_slot_writes(ea, out);
            }
        }
    }
}

fn writes_cross_overlap(a: &[SlotAccess], b: &[SlotAccess]) -> bool {
    a.iter().any(|&wa| {
        b.iter()
            .any(|&wb| wa.sig == wb.sig && !slots_cross_disjoint(wa, wb))
    })
}

fn slot_read_conflicts_writes(read: SlotAccess, writes: &[SlotAccess]) -> bool {
    writes
        .iter()
        .any(|&w| w.sig == read.sig && !slots_cross_disjoint(read, w))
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
        IndexedAction::MaskedWrite { write, .. } => {
            out.insert(write.sig);
        }
        IndexedAction::MultiPortOneHotWrite { target_sig, .. } => {
            out.insert(*target_sig);
        }
        IndexedAction::Guarded {
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            collect_action_written_sigs_from_stmts(then_stmts, out);
            for ta in then_actions {
                collect_action_written_sigs(ta, out);
            }
            for ea in else_actions {
                collect_action_written_sigs(ea, out);
            }
        }
    }
}

fn expr_reads_any_in(expr: &Expr, sigs: &HashSet<FlatSigId>) -> bool {
    if sigs.is_empty() {
        return false;
    }
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => {
                if sigs.contains(&FlatSigId(id.0)) {
                    return true;
                }
            }
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(operand),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(rhs);
                stack.push(lhs);
            }
            Expr::Concat { parts, .. } => stack.extend(parts.iter().rev()),
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                stack.push(else_val);
                stack.push(then_val);
                stack.push(cond);
            }
            Expr::Select {
                index, elements, ..
            } => {
                stack.extend(elements.iter().rev());
                stack.push(index);
            }
        }
    }
    false
}

fn or_term_inv_reads_any(term: &OrMaskTerm, written: &HashSet<FlatSigId>) -> bool {
    match term {
        OrMaskTerm::MaskSlice { inv_guards, .. } => {
            inv_guards.iter().any(|e| expr_reads_any_in(e, written))
        }
        OrMaskTerm::SingleIndexEq {
            idx_expr,
            inv_guards,
        } => {
            expr_reads_any_in(idx_expr, written)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
        }
    }
}

fn or_term_mask_or_inv_reads_any(term: &OrMaskTerm, written: &HashSet<FlatSigId>) -> bool {
    or_term_inv_reads_any(term, written)
        || matches!(term, OrMaskTerm::MaskSlice { sig, .. } if written.contains(sig))
}

fn guard_inv_reads_any(guard: &IndexedGuard, written: &HashSet<FlatSigId>) -> bool {
    let slot_reads = |sgs: &[IndexedExpr]| {
        sgs.iter()
            .any(|sg| indexed_expr_inv_reads_any(sg, written))
    };
    match guard {
        IndexedGuard::SingleIndex {
            idx_expr,
            inv_guards,
            slot_guards,
        } => {
            expr_reads_any_in(idx_expr, written)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
                || slot_reads(slot_guards)
        }
        IndexedGuard::OneHotMask {
            mask_sig,
            inv_guards,
            slot_guards,
            ..
        } => {
            written.contains(mask_sig)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
                || slot_reads(slot_guards)
        }
        IndexedGuard::BitmaskScan {
            inv_guards,
            slot_guards,
            ..
        } => inv_guards.iter().any(|e| expr_reads_any_in(e, written)) || slot_reads(slot_guards),
        IndexedGuard::OrMask {
            or_terms,
            inv_guards,
            slot_guards,
        } => {
            inv_guards.iter().any(|e| expr_reads_any_in(e, written))
                || slot_reads(slot_guards)
                || or_terms.iter().any(|t| or_term_inv_reads_any(t, written))
        }
    }
}

fn guard_mask_or_inv_reads_any(guard: &IndexedGuard, written: &HashSet<FlatSigId>) -> bool {
    let slot_reads = |sgs: &[IndexedExpr]| {
        sgs.iter()
            .any(|sg| indexed_expr_any_reads_any(sg, written))
    };
    guard_inv_reads_any(guard, written)
        || match guard {
            IndexedGuard::SingleIndex { slot_guards, .. }
            | IndexedGuard::OneHotMask { slot_guards, .. } => slot_reads(slot_guards),
            IndexedGuard::BitmaskScan {
                mask_sig,
                slot_guards,
                ..
            } => written.contains(mask_sig) || slot_reads(slot_guards),
            IndexedGuard::OrMask {
                or_terms,
                slot_guards,
                ..
            } => {
                or_terms
                    .iter()
                    .any(|t| or_term_mask_or_inv_reads_any(t, written))
                    || slot_reads(slot_guards)
            }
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

fn indexed_expr_any_reads_any(ie: &IndexedExpr, written: &HashSet<FlatSigId>) -> bool {
    match ie {
        IndexedExpr::Invariant(e) => expr_reads_any_in(e, written),
        IndexedExpr::StridedSlice { sig, .. } => written.contains(sig),
        IndexedExpr::Unary { operand, .. } => indexed_expr_any_reads_any(operand, written),
        IndexedExpr::Binary { lhs, rhs, .. } => {
            indexed_expr_any_reads_any(lhs, written) || indexed_expr_any_reads_any(rhs, written)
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

fn stmts_any_reads_any(stmts: &[IndexedStmt], written: &HashSet<FlatSigId>) -> bool {
    stmts.iter().any(|s| match s {
        IndexedStmt::Write(w) => indexed_expr_any_reads_any(&w.rhs, written),
        IndexedStmt::If {
            cond,
            then_stmts,
            else_stmts,
        } => {
            indexed_expr_any_reads_any(cond, written)
                || stmts_any_reads_any(then_stmts, written)
                || stmts_any_reads_any(else_stmts, written)
        }
    })
}

fn action_inv_reads_any(action: &IndexedAction, written: &HashSet<FlatSigId>) -> bool {
    match action {
        IndexedAction::BitmaskConstUpdate { or_terms, .. } => {
            or_terms.iter().any(|t| or_term_inv_reads_any(t, written))
        }
        IndexedAction::OneHotBitAssign {
            inv_guards,
            idx_expr,
            ..
        } => {
            expr_reads_any_in(idx_expr, written)
                || inv_guards.iter().any(|e| expr_reads_any_in(e, written))
        }
        IndexedAction::MaskedWrite { write, .. } => {
            indexed_expr_inv_reads_any(&write.rhs, written)
        }
        IndexedAction::MultiPortOneHotWrite { matrix, select, .. } => {
            written.contains(&select.base_sig)
                || matrix
                    .ports
                    .iter()
                    .any(|p| expr_reads_any_in(&p.en, written) || expr_reads_any_in(&p.dst, written))
        }
        IndexedAction::Guarded {
            guard,
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            guard_inv_reads_any(guard, written)
                || stmts_inv_reads_any(then_stmts, written)
                || then_actions
                    .iter()
                    .any(|ta| action_inv_reads_any(ta, written))
                || else_actions
                    .iter()
                    .any(|ea| action_inv_reads_any(ea, written))
        }
    }
}

fn action_mask_or_inv_reads_any(action: &IndexedAction, written: &HashSet<FlatSigId>) -> bool {
    match action {
        IndexedAction::BitmaskConstUpdate { or_terms, .. } => or_terms
            .iter()
            .any(|t| or_term_mask_or_inv_reads_any(t, written)),
        IndexedAction::OneHotBitAssign { .. }
        | IndexedAction::MultiPortOneHotWrite { .. } => action_inv_reads_any(action, written),
        IndexedAction::MaskedWrite { write, .. } => {
            indexed_expr_any_reads_any(&write.rhs, written)
        }
        IndexedAction::Guarded {
            guard,
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            guard_mask_or_inv_reads_any(guard, written)
                || stmts_any_reads_any(then_stmts, written)
                || then_actions
                    .iter()
                    .any(|ta| action_mask_or_inv_reads_any(ta, written))
                || else_actions
                    .iter()
                    .any(|ea| action_mask_or_inv_reads_any(ea, written))
        }
    }
}

fn indexed_expr_cross_reads_any(
    ie: &IndexedExpr,
    writes: &[SlotAccess],
    written_sigs: &HashSet<FlatSigId>,
) -> bool {
    match ie {
        IndexedExpr::Invariant(e) => expr_reads_any_in(e, written_sigs),
        IndexedExpr::StridedSlice {
            sig,
            base_lo,
            stride,
            elem_w,
            ..
        } => slot_read_conflicts_writes(
            SlotAccess {
                sig: *sig,
                base_lo: *base_lo,
                stride: *stride,
                elem_w: *elem_w,
            },
            writes,
        ),
        IndexedExpr::Unary { operand, .. } => {
            indexed_expr_cross_reads_any(operand, writes, written_sigs)
        }
        IndexedExpr::Binary { lhs, rhs, .. } => {
            indexed_expr_cross_reads_any(lhs, writes, written_sigs)
                || indexed_expr_cross_reads_any(rhs, writes, written_sigs)
        }
    }
}

fn or_term_cross_reads_any(
    term: &OrMaskTerm,
    writes: &[SlotAccess],
    written_sigs: &HashSet<FlatSigId>,
) -> bool {
    match term {
        OrMaskTerm::MaskSlice {
            sig,
            base_lo,
            inv_guards,
            ..
        } => {
            inv_guards
                .iter()
                .any(|e| expr_reads_any_in(e, written_sigs))
                || slot_read_conflicts_writes(
                    SlotAccess {
                        sig: *sig,
                        base_lo: *base_lo,
                        stride: 1,
                        elem_w: 1,
                    },
                    writes,
                )
        }
        OrMaskTerm::SingleIndexEq {
            idx_expr,
            inv_guards,
        } => {
            expr_reads_any_in(idx_expr, written_sigs)
                || inv_guards
                    .iter()
                    .any(|e| expr_reads_any_in(e, written_sigs))
        }
    }
}

fn guard_cross_reads_any(
    guard: &IndexedGuard,
    writes: &[SlotAccess],
    written_sigs: &HashSet<FlatSigId>,
) -> bool {
    let slot_reads = |sgs: &[IndexedExpr]| {
        sgs.iter()
            .any(|sg| indexed_expr_cross_reads_any(sg, writes, written_sigs))
    };
    match guard {
        IndexedGuard::SingleIndex {
            idx_expr,
            inv_guards,
            slot_guards,
        } => {
            expr_reads_any_in(idx_expr, written_sigs)
                || inv_guards
                    .iter()
                    .any(|e| expr_reads_any_in(e, written_sigs))
                || slot_reads(slot_guards)
        }
        IndexedGuard::OneHotMask {
            mask_sig,
            inv_guards,
            slot_guards,
            ..
        } => {
            written_sigs.contains(mask_sig)
                || inv_guards
                    .iter()
                    .any(|e| expr_reads_any_in(e, written_sigs))
                || slot_reads(slot_guards)
        }
        IndexedGuard::BitmaskScan {
            mask_sig,
            mask_lo,
            inv_guards,
            slot_guards,
            ..
        } => {
            inv_guards
                .iter()
                .any(|e| expr_reads_any_in(e, written_sigs))
                || slot_read_conflicts_writes(
                    SlotAccess {
                        sig: *mask_sig,
                        base_lo: *mask_lo,
                        stride: 1,
                        elem_w: 1,
                    },
                    writes,
                )
                || slot_reads(slot_guards)
        }
        IndexedGuard::OrMask {
            or_terms,
            inv_guards,
            slot_guards,
        } => {
            inv_guards
                .iter()
                .any(|e| expr_reads_any_in(e, written_sigs))
                || or_terms
                    .iter()
                    .any(|t| or_term_cross_reads_any(t, writes, written_sigs))
                || slot_reads(slot_guards)
        }
    }
}

fn stmts_cross_reads_any(
    stmts: &[IndexedStmt],
    writes: &[SlotAccess],
    written_sigs: &HashSet<FlatSigId>,
) -> bool {
    stmts.iter().any(|s| match s {
        IndexedStmt::Write(w) => indexed_expr_cross_reads_any(&w.rhs, writes, written_sigs),
        IndexedStmt::If {
            cond,
            then_stmts,
            else_stmts,
        } => {
            indexed_expr_cross_reads_any(cond, writes, written_sigs)
                || stmts_cross_reads_any(then_stmts, writes, written_sigs)
                || stmts_cross_reads_any(else_stmts, writes, written_sigs)
        }
    })
}

fn action_cross_reads_any(
    action: &IndexedAction,
    writes: &[SlotAccess],
    written_sigs: &HashSet<FlatSigId>,
) -> bool {
    match action {
        IndexedAction::BitmaskConstUpdate { or_terms, .. } => or_terms
            .iter()
            .any(|t| or_term_cross_reads_any(t, writes, written_sigs)),
        IndexedAction::OneHotBitAssign {
            inv_guards,
            idx_expr,
            ..
        } => {
            expr_reads_any_in(idx_expr, written_sigs)
                || inv_guards
                    .iter()
                    .any(|e| expr_reads_any_in(e, written_sigs))
        }
        IndexedAction::MaskedWrite { write, .. } => {
            indexed_expr_cross_reads_any(&write.rhs, writes, written_sigs)
        }
        IndexedAction::MultiPortOneHotWrite { matrix, select, .. } => {
            written_sigs.contains(&select.base_sig)
                || matrix.ports.iter().any(|p| {
                    expr_reads_any_in(&p.en, written_sigs)
                        || expr_reads_any_in(&p.dst, written_sigs)
                })
        }
        IndexedAction::Guarded {
            guard,
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            guard_cross_reads_any(guard, writes, written_sigs)
                || stmts_cross_reads_any(then_stmts, writes, written_sigs)
                || then_actions
                    .iter()
                    .any(|ta| action_cross_reads_any(ta, writes, written_sigs))
                || else_actions
                    .iter()
                    .any(|ea| action_cross_reads_any(ea, writes, written_sigs))
        }
    }
}

/// Parses `if (or_terms[i]) { sig[base+i] = C; }` across `i = 0..n`.
fn try_parse_bitmask_const_update(
    conds: &[&Expr],
    thens: &[&[Stmt]],
    wire_defs: &WireDefs<'_>,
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

    let or_terms = parse_or_mask_terms(conds, wire_defs)?;
    // Reject cross-slot self reads (invariant exprs, idx_expr, or unaligned MaskSlice on `sig0`).
    let sig0_set = HashSet::from([sig0]);
    for term in &or_terms {
        if or_term_inv_reads_any(term, &sig0_set) {
            return None;
        }
        if let OrMaskTerm::MaskSlice { sig, base_lo, .. } = term
            && *sig == sig0
            && *base_lo != lo0
        {
            return None;
        }
    }
    Some(IndexedAction::BitmaskConstUpdate {
        sig: sig0,
        base_lo: lo0,
        count: n,
        val_bit: v0 as u8,
        or_terms,
    })
}

pub fn collect_bitor_cond_leaves_with_wires<'a>(
    expr: &'a Expr,
    wire_defs: &WireDefs<'a>,
    depth: u32,
    out: &mut Vec<&'a Expr>,
) {
    if depth > 4 {
        out.push(expr);
        return;
    }
    match expr {
        Expr::Binary {
            op: BinaryOp::BitOr,
            lhs,
            rhs,
            width: 1,
        } => {
            collect_bitor_cond_leaves_with_wires(lhs, wire_defs, depth, out);
            collect_bitor_cond_leaves_with_wires(rhs, wire_defs, depth, out);
        }
        Expr::Signal { id, width: 1 } => {
            if let Some(def) = wire_defs.get(&FlatSigId(id.0))
                && matches!(
                    def,
                    Expr::Binary {
                        op: BinaryOp::BitOr,
                        width: 1,
                        ..
                    }
                )
            {
                collect_bitor_cond_leaves_with_wires(def, wire_defs, depth + 1, out);
                return;
            }
            out.push(expr);
        }
        _ => out.push(expr),
    }
}

fn extract_negated_bit_slice(expr: &Expr) -> Option<(FlatSigId, u32, u32)> {
    let Expr::Unary {
        op: UnaryOp::BitNot | UnaryOp::LogNot,
        operand,
        width: 1,
    } = expr
    else {
        return None;
    };
    extract_bit_slice(operand)
}

pub fn parse_or_mask_terms(conds: &[&Expr], wire_defs: &WireDefs<'_>) -> Option<Vec<OrMaskTerm>> {
    let n = conds.len();
    if !(2..=64).contains(&n) {
        return None;
    }
    let mut leaf_lists: Vec<Vec<&Expr>> = Vec::with_capacity(n);
    for c in conds {
        let mut leaves = Vec::new();
        collect_bitor_cond_leaves_with_wires(c, wire_defs, 0, &mut leaves);
        leaf_lists.push(leaves);
    }
    let num_leaves = leaf_lists[0].len();
    if num_leaves == 0 || leaf_lists.iter().any(|ls| ls.len() != num_leaves) {
        return None;
    }

    let mut out = Vec::with_capacity(num_leaves);
    for col_idx in 0..num_leaves {
        let leaf_col: Vec<&Expr> = leaf_lists.iter().map(|ls| ls[col_idx]).collect();
        let mut term_lists: Vec<Vec<&Expr>> = Vec::with_capacity(n);
        for leaf in &leaf_col {
            let mut ts = Vec::new();
            flatten_bitand(leaf, wire_defs, 0, &mut ts);
            term_lists.push(ts);
        }
        let sub_m = term_lists[0].len();
        if sub_m == 0 || term_lists.iter().any(|ts| ts.len() != sub_m) {
            return None;
        }

        let mut inv_guards = Vec::new();
        let mut found_single: Option<Expr> = None;
        let mut found_slice: Option<(FlatSigId, u32, u32, bool)> = None;
        for sub_idx in 0..sub_m {
            let sub_col: Vec<&Expr> = term_lists.iter().map(|ts| ts[sub_idx]).collect();
            if sub_col.iter().all(|e| *e == sub_col[0]) {
                inv_guards.push(sub_col[0].clone());
                continue;
            }
            if found_single.is_none()
                && found_slice.is_none()
                && let Some((idx0, 0)) = extract_eq_const(sub_col[0])
                && idx0.width() <= 64
                && (1..n).all(|i| {
                    matches!(extract_eq_const(sub_col[i]), Some((idx, k)) if idx == idx0 && k == i as u64)
                })
            {
                found_single = Some(idx0.clone());
                continue;
            }
            if found_single.is_none()
                && found_slice.is_none()
                && let Some((msig0, mw0, mlo0)) = extract_bit_slice(sub_col[0])
                && mlo0 + (n as u32) <= mw0
                && (1..n).all(|i| {
                    matches!(extract_bit_slice(sub_col[i]), Some((s, w, lo)) if s == msig0 && w == mw0 && lo == mlo0 + i as u32)
                })
            {
                found_slice = Some((msig0, mw0, mlo0, false));
                continue;
            }
            if found_single.is_none()
                && found_slice.is_none()
                && let Some((msig0, mw0, mlo0)) = extract_negated_bit_slice(sub_col[0])
                && mlo0 + (n as u32) <= mw0
                && (1..n).all(|i| {
                    matches!(extract_negated_bit_slice(sub_col[i]), Some((s, w, lo)) if s == msig0 && w == mw0 && lo == mlo0 + i as u32)
                })
            {
                found_slice = Some((msig0, mw0, mlo0, true));
                continue;
            }
            return None;
        }
        if let Some(idx_expr) = found_single {
            out.push(OrMaskTerm::SingleIndexEq {
                idx_expr,
                inv_guards,
            });
        } else if let Some((sig, sig_w, base_lo, inverted)) = found_slice {
            out.push(OrMaskTerm::MaskSlice {
                sig,
                sig_w,
                base_lo,
                inverted,
                inv_guards,
            });
        } else {
            return None;
        }
    }
    Some(out)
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

/// Splits a 1-bit conjunction at slot `expected_i` into `(idx_expr, inv_conjuncts)`
/// if it contains `Eq(idx_expr, expected_i)`.
fn extract_single_index_conjunct(
    expr: &Expr,
    expected_i: u64,
    wire_defs: &WireDefs<'_>,
) -> Option<(Expr, Vec<Expr>)> {
    let mut terms = Vec::new();
    flatten_bitand(expr, wire_defs, 0, &mut terms);
    let mut found_idx: Option<Expr> = None;
    let mut invs = Vec::new();
    for t in terms {
        if found_idx.is_none()
            && let Some((lhs, k)) = extract_eq_const(t)
            && k == expected_i
            && lhs.width() <= 64
        {
            found_idx = Some(lhs.clone());
            continue;
        }
        invs.push(t.clone());
    }
    let idx = found_idx?;
    Some((idx, invs))
}

fn or_terms_to_indexed_expr(or_terms: &[OrMaskTerm]) -> Option<IndexedExpr> {
    let mut acc: Option<IndexedExpr> = None;
    for term in or_terms {
        let OrMaskTerm::MaskSlice {
            sig,
            sig_w,
            base_lo,
            inverted,
            inv_guards,
        } = term
        else {
            return None;
        };
        let base = IndexedExpr::StridedSlice {
            sig: *sig,
            base_w: *sig_w,
            base_lo: *base_lo,
            stride: 1,
            elem_w: 1,
        };
        let mut term_ie = if *inverted {
            IndexedExpr::Unary {
                op: UnaryOp::LogNot,
                operand: Box::new(base),
                width: 1,
            }
        } else {
            base
        };
        for g in inv_guards {
            if g.width() != 1 {
                return None;
            }
            term_ie = IndexedExpr::Binary {
                op: BinaryOp::BitAnd,
                lhs: Box::new(IndexedExpr::Invariant(g.clone())),
                rhs: Box::new(term_ie),
                width: 1,
            };
        }
        acc = Some(match acc {
            None => term_ie,
            Some(prev) => IndexedExpr::Binary {
                op: BinaryOp::BitOr,
                lhs: Box::new(prev),
                rhs: Box::new(term_ie),
                width: 1,
            },
        });
    }
    acc
}

/// Parses `conds[0..n]` into `SingleIndex`, `OneHotMask`, `BitmaskScan`, or `OrMask`.
pub fn parse_indexed_guard(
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
    let mut or_terms_opt: Option<Vec<OrMaskTerm>> = None;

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
        // 3. Bit slice `mask_sig[base + i]` for `i = 0..n` (64-bit masks max `n <= 64`).
        if n <= 64
            && let Some((msig0, mw0, mlo0)) = extract_bit_slice(col[0])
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
        // 4. Disjunction of bitmask / single-index terms `t0(i) || t1(i) || ...`.
        if n <= 64
            && or_terms_opt.is_none()
            && single_idx.is_none()
            && onehot_mask.is_none()
            && scan_mask.is_none()
            && let Some(terms) = parse_or_mask_terms(&col, wire_defs)
        {
            or_terms_opt = Some(terms);
            continue;
        }
        // 5. General slot-parameterized predicate (e.g. `rename[i] == head`, `producer[i] == head`).
        let ie = parse_indexed_expr(&col)?;
        slot_guards.push(ie);
    }

    if (single_idx.is_some() || onehot_mask.is_some() || scan_mask.is_some())
        && let Some(or_terms) = or_terms_opt.take()
    {
        slot_guards.push(or_terms_to_indexed_expr(&or_terms)?);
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
    } else if let Some(or_terms) = or_terms_opt {
        if or_terms.len() == 1 {
            match &or_terms[0] {
                OrMaskTerm::SingleIndexEq {
                    idx_expr,
                    inv_guards: t_inv,
                } => {
                    inv_guards.extend(t_inv.iter().cloned());
                    return Some(IndexedGuard::SingleIndex {
                        idx_expr: idx_expr.clone(),
                        inv_guards,
                        slot_guards,
                    });
                }
                OrMaskTerm::MaskSlice {
                    sig,
                    sig_w,
                    base_lo,
                    inverted: false,
                    inv_guards: t_inv,
                } => {
                    inv_guards.extend(t_inv.iter().cloned());
                    if guaranteed_onehot.contains(sig) {
                        return Some(IndexedGuard::OneHotMask {
                            mask_sig: *sig,
                            mask_w: *sig_w,
                            mask_lo: *base_lo,
                            inv_guards,
                            slot_guards,
                        });
                    } else {
                        return Some(IndexedGuard::BitmaskScan {
                            mask_sig: *sig,
                            mask_w: *sig_w,
                            mask_lo: *base_lo,
                            inv_guards,
                            slot_guards,
                        });
                    }
                }
                _ => {}
            }
        }
        Some(IndexedGuard::OrMask {
            or_terms,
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
    if w0 == 0 || w0 > 1024 {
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
    let expanded: Option<Vec<&Expr>> = col
        .iter()
        .map(|e| match e {
            Expr::Signal { id, .. } => wire_defs.get(&FlatSigId(id.0)).copied(),
            _ => None,
        })
        .collect();
    if let Some(exp) = expanded
        && let Some(ie) = parse_indexed_expr(&exp)
    {
        return Some(ie);
    }
    None
}

pub fn parse_indexed_expr(col: &[&Expr]) -> Option<IndexedExpr> {
    let n = col.len();
    if n == 0 {
        return None;
    }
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
        && let Some(elem_w) = hi0.checked_sub(*lo0).and_then(|d| d.checked_add(1))
        && elem_w <= 1024
        && let Expr::Slice {
            operand: op1,
            hi: hi1,
            lo: lo1,
        } = col[1]
        && let Expr::Signal { id: id1, width: bw1 } = op1.as_ref()
        && id1 == id0
        && bw1 == bw0
        && hi1.checked_sub(*lo1).and_then(|d| d.checked_add(1)) == Some(elem_w)
        && lo1 > lo0
    {
        let stride = lo1 - lo0;
        let all_ok = (2..n).all(|i| {
            let Some(expected_lo) = u32::try_from(i)
                .ok()
                .and_then(|idx| idx.checked_mul(stride))
                .and_then(|off| lo0.checked_add(off))
            else {
                return false;
            };
            let Some(expected_hi) = expected_lo.checked_add(elem_w - 1) else {
                return false;
            };
            matches!(
                col[i],
                Expr::Slice { operand, hi, lo }
                if matches!(operand.as_ref(), Expr::Signal { id, width } if id == id0 && width == bw0)
                && *lo == expected_lo
                && *hi == expected_hi
            )
        });
        let in_bounds = u32::try_from(n - 1)
            .ok()
            .and_then(|last| last.checked_mul(stride))
            .and_then(|off| lo0.checked_add(off))
            .and_then(|last_lo| last_lo.checked_add(elem_w))
            .is_some_and(|end| end <= *bw0);
        if all_ok && in_bounds {
            return Some(IndexedExpr::StridedSlice {
                sig: FlatSigId(id0.0),
                base_w: *bw0,
                base_lo: *lo0,
                stride,
                elem_w,
            });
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

pub fn collect_indexed_expr_sigs(ie: &IndexedExpr, out: &mut HashSet<FlatSigId>) {
    match ie {
        IndexedExpr::Invariant(e) => collect_expr_sigs(e, out),
        IndexedExpr::StridedSlice { sig, .. } => {
            out.insert(*sig);
        }
        IndexedExpr::Unary { operand, .. } => collect_indexed_expr_sigs(operand, out),
        IndexedExpr::Binary { lhs, rhs, .. } => {
            collect_indexed_expr_sigs(lhs, out);
            collect_indexed_expr_sigs(rhs, out);
        }
    }
}

fn collect_or_term_read_sigs(term: &OrMaskTerm, out: &mut HashSet<FlatSigId>) {
    match term {
        OrMaskTerm::MaskSlice {
            sig, inv_guards, ..
        } => {
            out.insert(*sig);
            for g in inv_guards {
                collect_expr_sigs(g, out);
            }
        }
        OrMaskTerm::SingleIndexEq {
            idx_expr,
            inv_guards,
        } => {
            collect_expr_sigs(idx_expr, out);
            for g in inv_guards {
                collect_expr_sigs(g, out);
            }
        }
    }
}

fn collect_guard_read_sigs(guard: &IndexedGuard, out: &mut HashSet<FlatSigId>) {
    match guard {
        IndexedGuard::SingleIndex {
            idx_expr,
            inv_guards,
            slot_guards,
        } => {
            collect_expr_sigs(idx_expr, out);
            for g in inv_guards {
                collect_expr_sigs(g, out);
            }
            for sg in slot_guards {
                collect_indexed_expr_sigs(sg, out);
            }
        }
        IndexedGuard::OneHotMask {
            mask_sig,
            inv_guards,
            slot_guards,
            ..
        }
        | IndexedGuard::BitmaskScan {
            mask_sig,
            inv_guards,
            slot_guards,
            ..
        } => {
            out.insert(*mask_sig);
            for g in inv_guards {
                collect_expr_sigs(g, out);
            }
            for sg in slot_guards {
                collect_indexed_expr_sigs(sg, out);
            }
        }
        IndexedGuard::OrMask {
            or_terms,
            inv_guards,
            slot_guards,
        } => {
            for t in or_terms {
                collect_or_term_read_sigs(t, out);
            }
            for g in inv_guards {
                collect_expr_sigs(g, out);
            }
            for sg in slot_guards {
                collect_indexed_expr_sigs(sg, out);
            }
        }
    }
}

fn collect_indexed_stmts_read_sigs(stmts: &[IndexedStmt], out: &mut HashSet<FlatSigId>) {
    for s in stmts {
        match s {
            IndexedStmt::Write(w) => collect_indexed_expr_sigs(&w.rhs, out),
            IndexedStmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_indexed_expr_sigs(cond, out);
                collect_indexed_stmts_read_sigs(then_stmts, out);
                collect_indexed_stmts_read_sigs(else_stmts, out);
            }
        }
    }
}

/// Collects every signal actually read in emitted C++ by an `IndexedAction`.
pub fn collect_action_read_sigs(action: &IndexedAction, out: &mut HashSet<FlatSigId>) {
    match action {
        IndexedAction::BitmaskConstUpdate { or_terms, .. } => {
            for t in or_terms {
                collect_or_term_read_sigs(t, out);
            }
        }
        IndexedAction::OneHotBitAssign {
            inv_guards,
            idx_expr,
            ..
        } => {
            for g in inv_guards {
                collect_expr_sigs(g, out);
            }
            collect_expr_sigs(idx_expr, out);
        }
        IndexedAction::MaskedWrite { write, .. } => {
            collect_indexed_expr_sigs(&write.rhs, out);
        }
        IndexedAction::MultiPortOneHotWrite { matrix, select, .. } => {
            for p in &matrix.ports {
                collect_expr_sigs(&p.en, out);
                collect_expr_sigs(&p.dst, out);
            }
            out.insert(select.base_sig);
        }
        IndexedAction::Guarded {
            guard,
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            collect_guard_read_sigs(guard, out);
            collect_indexed_stmts_read_sigs(then_stmts, out);
            for ta in then_actions {
                collect_action_read_sigs(ta, out);
            }
            for ea in else_actions {
                collect_action_read_sigs(ea, out);
            }
        }
    }
}

/// Mutable state tracker for sound position-aware `match_indexed_seq_run` wire expansion.
pub struct SeqMutTracker<'a> {
    pub mutated_unshadowed: HashSet<FlatSigId>,
    pub writable_unshadowed: &'a HashSet<FlatSigId>,
    trail: Vec<FlatSigId>,
}

impl<'a> SeqMutTracker<'a> {
    pub fn new(
        initial_mutated: &HashSet<FlatSigId>,
        writable_unshadowed: &'a HashSet<FlatSigId>,
    ) -> Self {
        Self {
            mutated_unshadowed: initial_mutated.clone(),
            writable_unshadowed,
            trail: Vec::new(),
        }
    }

    #[inline]
    pub fn checkpoint(&self) -> usize {
        self.trail.len()
    }

    pub fn rollback_delta(&mut self, cp: usize) -> Vec<FlatSigId> {
        let added = self.trail.split_off(cp);
        for &s in &added {
            self.mutated_unshadowed.remove(&s);
        }
        added
    }

    pub fn reapply(&mut self, sigs: &[FlatSigId]) {
        for &s in sigs {
            if self.mutated_unshadowed.insert(s) {
                self.trail.push(s);
            }
        }
    }

    #[inline]
    pub fn record_sig(&mut self, sig: FlatSigId) {
        if self.writable_unshadowed.contains(&sig) && self.mutated_unshadowed.insert(sig) {
            self.trail.push(sig);
        }
    }

    pub fn record_action(&mut self, action: &IndexedAction) {
        if self.writable_unshadowed.is_empty() {
            return;
        }
        let mut ws = HashSet::new();
        collect_action_written_sigs(action, &mut ws);
        for w in ws {
            self.record_sig(w);
        }
    }

    pub fn record_stmt(&mut self, stmt: &Stmt) {
        if self.writable_unshadowed.is_empty() {
            return;
        }
        match stmt {
            Stmt::Assign { lhs, .. } => self.record_sig(FlatSigId(lhs.signal().0)),
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                for s in then_stmts {
                    self.record_stmt(s);
                }
                for s in else_stmts {
                    self.record_stmt(s);
                }
            }
            Stmt::Case { items, default, .. } => {
                for it in items {
                    for s in &it.stmts {
                        self.record_stmt(s);
                    }
                }
                for s in default {
                    self.record_stmt(s);
                }
            }
        }
    }
}

/// Checks whether expanding `action` at the current sequential statement position is sound given
/// unshadowed registers already mutated before this position (`mutated_unshadowed`) and
/// unshadowed registers writable during this block (`writable_unshadowed`).
pub fn action_safe_at_pos(
    stmts_slice: &[Stmt],
    action: &IndexedAction,
    tracker: &SeqMutTracker<'_>,
    flat: &FlatDesign,
) -> bool {
    if tracker.mutated_unshadowed.is_empty() && tracker.writable_unshadowed.is_empty() {
        return true;
    }
    let mut reads = HashSet::new();
    collect_action_read_sigs(action, &mut reads);
    for &r in &reads {
        if flat.signal(r).kind == SignalKind::Reg && tracker.mutated_unshadowed.contains(&r) {
            return false;
        }
    }
    if !tracker.writable_unshadowed.is_empty() {
        let mut writes = HashSet::new();
        collect_action_written_sigs(action, &mut writes);
        let has_overlap = writes.iter().any(|w| {
            tracker.writable_unshadowed.contains(w)
                && reads.contains(w)
                && flat.signal(*w).kind == SignalKind::Reg
        });
        if has_overlap {
            let mut raw_ws = HashSet::new();
            let mut raw_rs = HashSet::new();
            collect_stmt_sig_io(stmts_slice, &mut raw_ws, &mut raw_rs);
            for w in writes {
                if tracker.writable_unshadowed.contains(&w)
                    && reads.contains(&w)
                    && flat.signal(w).kind == SignalKind::Reg
                    && !raw_rs.contains(&w)
                {
                    return false;
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn collect_extra_shadows_walk(
    stmts: &[Stmt],
    candidate_wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
    tracker: &mut SeqMutTracker<'_>,
    extra_shadows: &mut HashSet<FlatSigId>,
) {
    let mut idx = 0usize;
    while idx < stmts.len() {
        if let Some((consumed, sig, ..)) = match_decoded_slice_writes(&stmts[idx..]) {
            tracker.record_sig(sig);
            idx += consumed;
            continue;
        }
        if let Some((consumed, action)) = match_indexed_seq_run_scoped(
            &stmts[idx..],
            candidate_wire_defs,
            guaranteed_onehot,
            flat,
            in_scope_wires,
        ) {
            let mut reads = HashSet::new();
            collect_action_read_sigs(&action, &mut reads);
            let mut ws = HashSet::new();
            collect_action_written_sigs(&action, &mut ws);
            for &r in &reads {
                if flat.signal(r).kind == SignalKind::Reg && tracker.mutated_unshadowed.contains(&r) {
                    extra_shadows.insert(r);
                }
            }
            let has_overlap = ws.iter().any(|w| {
                tracker.writable_unshadowed.contains(w)
                    && reads.contains(w)
                    && flat.signal(*w).kind == SignalKind::Reg
            });
            if has_overlap {
                let mut raw_ws = HashSet::new();
                let mut raw_rs = HashSet::new();
                collect_stmt_sig_io(&stmts[idx..idx + consumed], &mut raw_ws, &mut raw_rs);
                for &w in &ws {
                    if tracker.writable_unshadowed.contains(&w)
                        && reads.contains(&w)
                        && flat.signal(w).kind == SignalKind::Reg
                        && !raw_rs.contains(&w)
                    {
                        extra_shadows.insert(w);
                    }
                }
            }
            for w in ws {
                tracker.record_sig(w);
            }
            idx += consumed;
            continue;
        }
        let stmt = &stmts[idx];
        idx += 1;
        match stmt {
            Stmt::Assign { lhs, .. } => {
                tracker.record_sig(FlatSigId(lhs.signal().0));
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                if else_stmts.is_empty() {
                    collect_extra_shadows_walk(
                        then_stmts,
                        candidate_wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        extra_shadows,
                    );
                } else {
                    let cp = tracker.checkpoint();
                    collect_extra_shadows_walk(
                        then_stmts,
                        candidate_wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        extra_shadows,
                    );
                    let then_delta = tracker.rollback_delta(cp);
                    collect_extra_shadows_walk(
                        else_stmts,
                        candidate_wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        extra_shadows,
                    );
                    tracker.reapply(&then_delta);
                }
            }
            Stmt::Case { items, default, .. } => {
                let mut arm_added = Vec::new();
                for item in items {
                    let acp = tracker.checkpoint();
                    collect_extra_shadows_walk(
                        &item.stmts,
                        candidate_wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        extra_shadows,
                    );
                    arm_added.extend(tracker.rollback_delta(acp));
                }
                if !default.is_empty() {
                    collect_extra_shadows_walk(
                        default,
                        candidate_wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        extra_shadows,
                    );
                }
                tracker.reapply(&arm_added);
            }
        }
    }
}

/// Identifies registers written earlier in `stmts` (or prior groups via `initial_written`)
/// that must be shadowed because `match_indexed_seq_run` expands candidate combinational wires
/// (like ROB's `w_core__deq_*`/`alu_wb_*`/`mem_exec_*`/`div_wb_*`) reading those registers
/// after they were mutated.
pub fn collect_indexed_action_extra_shadows(
    stmts: &[Stmt],
    candidate_wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: &HashSet<FlatSigId>,
    writable_regs: &HashSet<FlatSigId>,
    initial_written: &HashSet<FlatSigId>,
) -> HashSet<FlatSigId> {
    collect_indexed_action_extra_shadows_scoped(
        stmts,
        candidate_wire_defs,
        guaranteed_onehot,
        flat,
        SigSetRef(&[in_scope_wires]),
        writable_regs,
        initial_written,
    )
}

pub fn collect_indexed_action_extra_shadows_scoped(
    stmts: &[Stmt],
    candidate_wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
    writable_regs: &HashSet<FlatSigId>,
    initial_written: &HashSet<FlatSigId>,
) -> HashSet<FlatSigId> {
    let mut tracker = SeqMutTracker::new(initial_written, writable_regs);
    let mut extra_shadows = HashSet::new();
    collect_extra_shadows_walk(
        stmts,
        candidate_wire_defs,
        guaranteed_onehot,
        flat,
        in_scope_wires,
        &mut tracker,
        &mut extra_shadows,
    );
    extra_shadows
}

/// Collects every signal read in emitted C++ by `stmts` (matching `emit_stmts_with_seq_opt`,
/// including wires expanded via `wire_defs` and `MultiPortOneHotWrite` bypassed matrix sources).
pub fn collect_seq_emitted_reads(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: &HashSet<FlatSigId>,
    tracker: &mut SeqMutTracker<'_>,
    out: &mut HashSet<FlatSigId>,
) {
    collect_seq_emitted_reads_filtered_scoped(
        stmts,
        wire_defs,
        guaranteed_onehot,
        flat,
        SigSetRef(&[in_scope_wires]),
        tracker,
        &|_| true,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn collect_seq_emitted_reads_filtered(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: &HashSet<FlatSigId>,
    tracker: &mut SeqMutTracker<'_>,
    can_emit: &dyn Fn(&IndexedAction) -> bool,
    out: &mut HashSet<FlatSigId>,
) {
    collect_seq_emitted_reads_filtered_scoped(
        stmts,
        wire_defs,
        guaranteed_onehot,
        flat,
        SigSetRef(&[in_scope_wires]),
        tracker,
        can_emit,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn collect_seq_emitted_reads_filtered_scoped(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: SigSetRef<'_>,
    tracker: &mut SeqMutTracker<'_>,
    can_emit: &dyn Fn(&IndexedAction) -> bool,
    out: &mut HashSet<FlatSigId>,
) {
    let mut idx = 0usize;
    while idx < stmts.len() {
        if let Some((consumed, sig, _, _, _, _, idx_expr, rhs_expr)) =
            match_decoded_slice_writes(&stmts[idx..])
        {
            collect_expr_sigs(idx_expr, out);
            collect_expr_sigs(rhs_expr, out);
            tracker.record_sig(sig);
            idx += consumed;
            continue;
        }
        if let Some((consumed, action)) = match_indexed_seq_run_scoped(
            &stmts[idx..],
            wire_defs,
            guaranteed_onehot,
            flat,
            in_scope_wires,
        ) && action_safe_at_pos(&stmts[idx..idx + consumed], &action, tracker, flat)
            && can_emit(&action)
        {
            collect_action_read_sigs(&action, out);
            tracker.record_action(&action);
            idx += consumed;
            continue;
        }
        let stmt = &stmts[idx];
        idx += 1;
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                collect_expr_sigs(rhs, out);
                tracker.record_sig(FlatSigId(lhs.signal().0));
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_expr_sigs(cond, out);
                if else_stmts.is_empty() {
                    collect_seq_emitted_reads_filtered_scoped(
                        then_stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        can_emit,
                        out,
                    );
                } else {
                    let cp = tracker.checkpoint();
                    collect_seq_emitted_reads_filtered_scoped(
                        then_stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        can_emit,
                        out,
                    );
                    let then_delta = tracker.rollback_delta(cp);
                    collect_seq_emitted_reads_filtered_scoped(
                        else_stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        can_emit,
                        out,
                    );
                    tracker.reapply(&then_delta);
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                collect_expr_sigs(scrutinee, out);
                let mut arm_added = Vec::new();
                for item in items {
                    let acp = tracker.checkpoint();
                    collect_seq_emitted_reads_filtered_scoped(
                        &item.stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        can_emit,
                        out,
                    );
                    arm_added.extend(tracker.rollback_delta(acp));
                }
                if !default.is_empty() {
                    collect_seq_emitted_reads_filtered_scoped(
                        default,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        tracker,
                        can_emit,
                        out,
                    );
                }
                tracker.reapply(&arm_added);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flatten::{FlatScope, FlatSignal};
    use neo_ir::{HwType, SignalId};

    fn make_sig(id: u32, name: &str, kind: SignalKind, width: u32) -> FlatSignal {
        FlatSignal {
            id: FlatSigId(id),
            name: name.to_string(),
            path: vec![name.to_string()],
            kind,
            width,
            hw_type: HwType::Bits { width },
            timing: None,
        }
    }

    fn make_flat(signals: Vec<FlatSignal>) -> FlatDesign {
        FlatDesign {
            top_name: "Top".to_string(),
            hierarchy: FlatScope {
                name: "Top".to_string(),
                module: "Top".to_string(),
                source_module: "Top".to_string(),
                loc: None,
                signals: vec![],
                children: vec![],
            },
            clocks: vec![],
            ports: vec![],
            signals,
            assigns: vec![],
            comb_blocks: vec![],
            seq_blocks: vec![],
            memories: vec![],
            assertions: vec![],
            submodules: vec![],
            submodule_insts: vec![],
            submodule_eval_blocks: HashMap::new(),
        }
    }

    fn sig_expr(id: u32, width: u32) -> Expr {
        Expr::Signal {
            id: SignalId(id),
            width,
        }
    }

    fn bit_slice(id: u32, width: u32, bit: u32) -> Expr {
        Expr::Slice {
            operand: Box::new(sig_expr(id, width)),
            hi: bit,
            lo: bit,
        }
    }

    fn eq_const(lhs: Expr, val: u64, w: u32) -> Expr {
        Expr::Binary {
            op: BinaryOp::Eq,
            lhs: Box::new(lhs),
            rhs: Box::new(Expr::Const(BitConst::from_u64(val, w))),
            width: 1,
        }
    }

    fn bitand(lhs: Expr, rhs: Expr) -> Expr {
        Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            width: 1,
        }
    }

    fn bitor(lhs: Expr, rhs: Expr) -> Expr {
        Expr::Binary {
            op: BinaryOp::BitOr,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            width: 1,
        }
    }

    fn lognot(operand: Expr) -> Expr {
        Expr::Unary {
            op: UnaryOp::LogNot,
            operand: Box::new(operand),
            width: 1,
        }
    }

    #[test]
    fn parse_indexed_guard_demotes_or_mask_to_slot_guards() {
        let a = FlatSigId(0);
        let b = FlatSigId(1);
        let idx = FlatSigId(2);
        let idx2 = FlatSigId(3);
        let busy = FlatSigId(4);
        let valid = FlatSigId(5);
        let wire_defs: WireDefs<'_> = WireDefs::default();
        let onehot = HashSet::new();

        // 1. ((a[i] || b[i]) && (idx == i)) for i in 0..4
        let c1: Vec<Expr> = (0..4)
            .map(|i| {
                bitand(
                    bitor(bit_slice(a.0, 4, i), bit_slice(b.0, 4, i)),
                    eq_const(sig_expr(idx.0, 2), u64::from(i), 2),
                )
            })
            .collect();
        let c1_refs: Vec<&Expr> = c1.iter().collect();
        let g1 = parse_indexed_guard(&c1_refs, &wire_defs, &onehot).expect("SingleIndex");
        match g1 {
            IndexedGuard::SingleIndex { slot_guards, .. } => {
                assert!(!slot_guards.is_empty());
                assert!(slot_guards.contains(&IndexedExpr::Binary {
                    op: BinaryOp::BitOr,
                    lhs: Box::new(IndexedExpr::StridedSlice {
                        sig: a,
                        base_w: 4,
                        base_lo: 0,
                        stride: 1,
                        elem_w: 1,
                    }),
                    rhs: Box::new(IndexedExpr::StridedSlice {
                        sig: b,
                        base_w: 4,
                        base_lo: 0,
                        stride: 1,
                        elem_w: 1,
                    }),
                    width: 1,
                }));
            }
            other => panic!("expected SingleIndex, got {other:?}"),
        }

        // 2. (!busy[i] && valid[i]) for i in 0..4
        let c2: Vec<Expr> = (0..4)
            .map(|i| bitand(lognot(bit_slice(busy.0, 4, i)), bit_slice(valid.0, 4, i)))
            .collect();
        let c2_refs: Vec<&Expr> = c2.iter().collect();
        let g2 = parse_indexed_guard(&c2_refs, &wire_defs, &onehot).expect("BitmaskScan");
        match g2 {
            IndexedGuard::BitmaskScan {
                mask_sig,
                slot_guards,
                ..
            } => {
                assert_eq!(mask_sig, valid);
                assert!(slot_guards.contains(&IndexedExpr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(IndexedExpr::StridedSlice {
                        sig: busy,
                        base_w: 4,
                        base_lo: 0,
                        stride: 1,
                        elem_w: 1,
                    }),
                    width: 1,
                }));
            }
            other => panic!("expected BitmaskScan, got {other:?}"),
        }

        // 3. (((idx2 == i) || a[i]) && (idx == i)) -> None
        let c3: Vec<Expr> = (0..4)
            .map(|i| {
                bitand(
                    bitor(
                        eq_const(sig_expr(idx2.0, 2), u64::from(i), 2),
                        bit_slice(a.0, 4, i),
                    ),
                    eq_const(sig_expr(idx.0, 2), u64::from(i), 2),
                )
            })
            .collect();
        let c3_refs: Vec<&Expr> = c3.iter().collect();
        assert!(parse_indexed_guard(&c3_refs, &wire_defs, &onehot).is_none());
    }

    #[test]
    fn match_indexed_seq_run_rejects_cross_slot_war_and_waw_hazards() {
        let idx = FlatSigId(0);
        let en = FlatSigId(1);
        let sig = FlatSigId(2);
        let out = FlatSigId(3);
        let mask = FlatSigId(4);
        let a = FlatSigId(5);
        let b = FlatSigId(6);
        let valid = FlatSigId(7);
        let alloc = FlatSigId(8);
        let enq = FlatSigId(9);
        let flat = make_flat(vec![
            make_sig(0, "idx", SignalKind::PortInput, 2),
            make_sig(1, "en", SignalKind::Reg, 4),
            make_sig(2, "sig", SignalKind::Reg, 5),
            make_sig(3, "out", SignalKind::Reg, 4),
            make_sig(4, "mask", SignalKind::Reg, 5),
            make_sig(5, "a", SignalKind::Reg, 5),
            make_sig(6, "b", SignalKind::Reg, 4),
            make_sig(7, "valid", SignalKind::Reg, 4),
            make_sig(8, "alloc", SignalKind::Reg, 4),
            make_sig(9, "enq", SignalKind::PortInput, 1),
        ]);
        let wire_defs: WireDefs<'_> = WireDefs::default();
        let onehot = HashSet::new();
        let in_scope = HashSet::new();

        // 1. SingleIndex + else WAR: if (idx == i) out[i] <= sig[i+1]; else if (en[i]) sig[i] <= 1;
        let s1: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: eq_const(sig_expr(idx.0, 2), u64::from(i), 2),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(out.0),
                        lo: i,
                        width: 1,
                    },
                    rhs: bit_slice(sig.0, 5, i + 1),
                }],
                else_stmts: vec![Stmt::If {
                    cond: bit_slice(en.0, 4, i),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(sig.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::from_u64(1, 1)),
                    }],
                    else_stmts: vec![],
                }],
            })
            .collect();
        assert!(match_indexed_seq_run(&s1, &wire_defs, &onehot, &flat, &in_scope).is_none());

        // 2a. BitmaskScan + else WAR (StridedSlice): if (mask[i]) sig[i] <= 0; else if (en[i]) out[i] <= sig[i+1];
        let s2a: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bit_slice(mask.0, 5, i),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(sig.0),
                        lo: i,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![Stmt::If {
                    cond: bit_slice(en.0, 4, i),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(out.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: bit_slice(sig.0, 5, i + 1),
                    }],
                    else_stmts: vec![],
                }],
            })
            .collect();
        assert!(match_indexed_seq_run(&s2a, &wire_defs, &onehot, &flat, &in_scope).is_none());

        // 2b. BitmaskScan + else WAR (MaskSlice): if (mask[i]) sig[i] <= 0; else if (sig[i+1]) out[i] <= 1;
        let s2b: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bit_slice(mask.0, 5, i),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(sig.0),
                        lo: i,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![Stmt::If {
                    cond: bit_slice(sig.0, 5, i + 1),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(out.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::from_u64(1, 1)),
                    }],
                    else_stmts: vec![],
                }],
            })
            .collect();
        assert!(match_indexed_seq_run(&s2b, &wire_defs, &onehot, &flat, &in_scope).is_none());

        // 3. try_decompose_bitmask_then StridedSlice WAR: if (mask[i]) { a[i] <= 0; if (en[i]) b[i] <= a[i+1]; }
        let s3: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bit_slice(mask.0, 5, i),
                then_stmts: vec![
                    Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(a.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::zero(1)),
                    },
                    Stmt::If {
                        cond: bit_slice(en.0, 4, i),
                        then_stmts: vec![Stmt::Assign {
                            lhs: LValue::Slice {
                                signal: SignalId(b.0),
                                lo: i,
                                width: 1,
                            },
                            rhs: bit_slice(a.0, 5, i + 1),
                        }],
                        else_stmts: vec![],
                    },
                ],
                else_stmts: vec![],
            })
            .collect();
        let (_, act3) = match_indexed_seq_run(&s3, &wire_defs, &onehot, &flat, &in_scope)
            .expect("falls back to non-decomposed then_stmts");
        match act3 {
            IndexedAction::Guarded { then_actions, .. } => assert!(then_actions.is_empty()),
            other => panic!("expected Guarded, got {other:?}"),
        }

        // 4. Cross-slot WAW: if (idx == i) sig[i+1] <= 1; else if (en[i]) sig[i] <= 0;
        let s4: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: eq_const(sig_expr(idx.0, 2), u64::from(i), 2),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(sig.0),
                        lo: i + 1,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                }],
                else_stmts: vec![Stmt::If {
                    cond: bit_slice(en.0, 4, i),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(sig.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::zero(1)),
                    }],
                    else_stmts: vec![],
                }],
            })
            .collect();
        assert!(match_indexed_seq_run(&s4, &wire_defs, &onehot, &flat, &in_scope).is_none());

        // 5a. Positive regression: same-slot disjoint BitmaskScan + else
        let s5a: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bit_slice(valid.0, 4, i),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(valid.0),
                        lo: i,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![Stmt::If {
                    cond: bit_slice(alloc.0, 4, i),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(valid.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::from_u64(1, 1)),
                    }],
                    else_stmts: vec![],
                }],
            })
            .collect();
        assert!(matches!(
            match_indexed_seq_run(&s5a, &wire_defs, &onehot, &flat, &in_scope),
            Some((4, IndexedAction::Guarded { .. }))
        ));

        // 5b. Positive regression: same-slot disjoint SingleIndex + else
        let s5b: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bitand(
                    sig_expr(enq.0, 1),
                    eq_const(sig_expr(idx.0, 2), u64::from(i), 2),
                ),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(valid.0),
                        lo: i,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                }],
                else_stmts: vec![Stmt::If {
                    cond: bit_slice(valid.0, 4, i),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(valid.0),
                            lo: i,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::zero(1)),
                    }],
                    else_stmts: vec![],
                }],
            })
            .collect();
        assert!(matches!(
            match_indexed_seq_run(&s5b, &wire_defs, &onehot, &flat, &in_scope),
            Some((4, IndexedAction::Guarded { .. }))
        ));

        // 5c. Positive regression (NBA semantics): mask_sig written in then_stmts (`if (mask[i]) mask[i+1] <= 0;`)
        let s5c: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bit_slice(mask.0, 5, i),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(mask.0),
                        lo: i + 1,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![],
            })
            .collect();
        assert!(matches!(
            match_indexed_seq_run(&s5c, &wire_defs, &onehot, &flat, &in_scope),
            Some((
                4,
                IndexedAction::Guarded {
                    guard: IndexedGuard::BitmaskScan { .. },
                    ..
                }
            ))
        ));
    }

    #[test]
    fn match_onehot_port_rhs_checks_min_width_across_peels() {
        let en = sig_expr(0, 1);
        let dst = sig_expr(1, 3);

        // 1. Mux(en, ZeroExtend(Shl(Const(1, 4), dst_3b, width: 4), 8), Const(0, 8)) with num_slots = 8 => None
        let rhs1 = Expr::Mux {
            cond: Box::new(en.clone()),
            then_val: Box::new(Expr::ZeroExtend {
                operand: Box::new(Expr::Binary {
                    op: BinaryOp::Shl,
                    lhs: Box::new(Expr::Const(BitConst::from_u64(1, 4))),
                    rhs: Box::new(dst.clone()),
                    width: 4,
                }),
                width: 8,
            }),
            else_val: Box::new(Expr::Const(BitConst::zero(8))),
            width: 8,
        };
        assert!(match_onehot_port_rhs(&rhs1, 8).is_none());

        // 2. Mux(en, ZeroExtend(Slice(Shl(Const(1, 8), dst_3b, width: 8), hi: 3, lo: 0), 8), Const(0, 8)) with num_slots = 8 => None
        let rhs2 = Expr::Mux {
            cond: Box::new(en.clone()),
            then_val: Box::new(Expr::ZeroExtend {
                operand: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Binary {
                        op: BinaryOp::Shl,
                        lhs: Box::new(Expr::Const(BitConst::from_u64(1, 8))),
                        rhs: Box::new(dst.clone()),
                        width: 8,
                    }),
                    hi: 3,
                    lo: 0,
                }),
                width: 8,
            }),
            else_val: Box::new(Expr::Const(BitConst::zero(8))),
            width: 8,
        };
        assert!(match_onehot_port_rhs(&rhs2, 8).is_none());

        // 3. Positive: Mux(en, Slice(Shl(Const(1, 16), dst_3b, width: 16), hi: 7, lo: 0), Const(0, 8)) with num_slots = 8 => Some
        let rhs3 = Expr::Mux {
            cond: Box::new(en),
            then_val: Box::new(Expr::Slice {
                operand: Box::new(Expr::Binary {
                    op: BinaryOp::Shl,
                    lhs: Box::new(Expr::Const(BitConst::from_u64(1, 16))),
                    rhs: Box::new(dst),
                    width: 16,
                }),
                hi: 7,
                lo: 0,
            }),
            else_val: Box::new(Expr::Const(BitConst::zero(8))),
            width: 8,
        };
        assert!(match_onehot_port_rhs(&rhs3, 8).is_some());
    }

    #[test]
    fn parse_indexed_expr_handles_empty_inverted_overflow_and_oob() {
        // 1. Empty slice => None (no panic)
        assert!(parse_indexed_expr(&[]).is_none());

        // 2. Inverted slice (hi < lo) => None (no underflow panic)
        let s0 = sig_expr(0, 8);
        let inv0 = Expr::Slice {
            operand: Box::new(s0.clone()),
            hi: 0,
            lo: 1,
        };
        let valid1 = Expr::Slice {
            operand: Box::new(s0.clone()),
            hi: 1,
            lo: 1,
        };
        assert!(parse_indexed_expr(&[&inv0, &valid1]).is_none());

        // 3. Extreme stride offsets => None (no overflow panic)
        let big = u32::MAX / 2 + 1;
        let big_sig = sig_expr(0, u32::MAX);
        let e0 = Expr::Slice {
            operand: Box::new(big_sig.clone()),
            hi: 0,
            lo: 0,
        };
        let e1 = Expr::Slice {
            operand: Box::new(big_sig.clone()),
            hi: big,
            lo: big,
        };
        let e2 = Expr::Slice {
            operand: Box::new(big_sig),
            hi: 0,
            lo: 0,
        };
        assert!(parse_indexed_expr(&[&e0, &e1, &e2]).is_none());

        // 4. Out-of-bounds slices (`hi >= bw0`) => None
        let narrow = sig_expr(0, 4);
        let o0 = Expr::Slice {
            operand: Box::new(narrow.clone()),
            hi: 2,
            lo: 2,
        };
        let o1 = Expr::Slice {
            operand: Box::new(narrow.clone()),
            hi: 3,
            lo: 3,
        };
        let o2 = Expr::Slice {
            operand: Box::new(narrow),
            hi: 4,
            lo: 4,
        };
        assert!(parse_indexed_expr(&[&o0, &o1, &o2]).is_none());
    }

    #[test]
    fn expr_reads_any_in_covers_all_expr_variants() {
        let s0 = FlatSigId(0);
        let s1 = FlatSigId(1);
        let s2 = FlatSigId(2);
        let set_s1 = HashSet::from([s1]);
        let empty = HashSet::new();

        let e_const = Expr::Const(BitConst::from_u64(1, 4));
        let e_sig0 = sig_expr(s0.0, 4);
        let e_sig1 = sig_expr(s1.0, 4);
        let e_unary = Expr::Unary {
            op: UnaryOp::BitNot,
            operand: Box::new(e_sig1.clone()),
            width: 4,
        };
        let e_slice = Expr::Slice {
            operand: Box::new(e_sig1.clone()),
            hi: 1,
            lo: 0,
        };
        let e_repeat = Expr::Repeat {
            operand: Box::new(e_sig1.clone()),
            count: 2,
            width: 8,
        };
        let e_zext = Expr::ZeroExtend {
            operand: Box::new(e_sig1.clone()),
            width: 8,
        };
        let e_sext = Expr::SignExtend {
            operand: Box::new(e_sig1.clone()),
            width: 8,
        };
        let e_bin = Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(e_sig0.clone()),
            rhs: Box::new(e_sig1.clone()),
            width: 4,
        };
        let e_concat = Expr::Concat {
            parts: vec![e_sig0.clone(), e_sig1.clone()],
            width: 8,
        };
        let e_mux = Expr::Mux {
            cond: Box::new(bit_slice(s0.0, 4, 0)),
            then_val: Box::new(e_const.clone()),
            else_val: Box::new(e_sig1.clone()),
            width: 4,
        };
        let e_select = Expr::Select {
            index: Box::new(e_sig0),
            elements: vec![e_const.clone(), e_sig1],
            default_zero: true,
            width: 4,
        };

        assert!(!expr_reads_any_in(&e_unary, &empty));
        assert!(!expr_reads_any_in(&e_const, &set_s1));
        assert!(!expr_reads_any_in(&sig_expr(s2.0, 4), &set_s1));
        assert!(expr_reads_any_in(&e_unary, &set_s1));
        assert!(expr_reads_any_in(&e_slice, &set_s1));
        assert!(expr_reads_any_in(&e_repeat, &set_s1));
        assert!(expr_reads_any_in(&e_zext, &set_s1));
        assert!(expr_reads_any_in(&e_sext, &set_s1));
        assert!(expr_reads_any_in(&e_bin, &set_s1));
        assert!(expr_reads_any_in(&e_concat, &set_s1));
        assert!(expr_reads_any_in(&e_mux, &set_s1));
        assert!(expr_reads_any_in(&e_select, &set_s1));
    }

    #[test]
    fn match_onehot_bit_assign_run_matches_single_index() {
        let sig = FlatSigId(0);
        let en = FlatSigId(1);
        let idx = FlatSigId(2);
        let flat = make_flat(vec![
            make_sig(0, "sig", SignalKind::Reg, 4),
            make_sig(1, "en", SignalKind::PortInput, 1),
            make_sig(2, "idx", SignalKind::PortInput, 2),
        ]);
        let stmts: Vec<Stmt> = (0..4)
            .map(|i| Stmt::Assign {
                lhs: LValue::Slice {
                    signal: SignalId(sig.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(
                    sig_expr(en.0, 1),
                    eq_const(sig_expr(idx.0, 2), u64::from(i), 2),
                ),
            })
            .collect();
        let wire_defs: WireDefs<'_> = WireDefs::default();
        let matched = match_onehot_bit_assign_run(&stmts, &wire_defs, &flat);
        assert!(matches!(
            matched,
            Some((4, IndexedAction::OneHotBitAssign { count: 4, .. }))
        ));
    }
}
