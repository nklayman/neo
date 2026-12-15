//! Sound native array register unpacking for `neo-sim`.
//!
//! Recognizes stateful `SignalKind::Reg` signals whose `HwType` is a (possibly nested)
//! `HwType::Array` with element width `2..=64` bits and verifies that every read and write
//! across the entire design accesses elements individually (or resets the whole array to a
//! constant). Eligible registers are emitted as `std::array<storage_t<ElemW>, Count>` instead
//! of packed `BitVec<N>` / wide integers, turning dynamic ROB/register-file indexing into
//! direct `arr[idx]` loads and stores while keeping 1-bit arrays packed as bitmasks.

use std::collections::{HashMap, HashSet};

use neo_ir::{Expr, HwType, LValue, SignalKind, Stmt};

use crate::analysis::AnalyzedDesign;
use crate::flatten::{FlatDesign, FlatSigId};

/// Layout metadata for a stateful register unpacked to `std::array<storage_t<elem_w>, count>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnpackedArrayInfo {
    /// Width of each flattened leaf element in bits (`2..=64`).
    pub elem_w: u32,
    /// Total number of flattened elements (`>= 2`).
    pub count: u32,
    /// Total packed bit width (`elem_w * count`).
    pub total_w: u32,
}

/// Flattens nested `HwType::Array` layers into `(leaf_elem_width, total_elem_count)`.
fn flatten_array_type(ty: &HwType) -> Option<(u32, u32)> {
    match ty {
        HwType::Array { element, length } => {
            if let Some((inner_w, inner_cnt)) = flatten_array_type(element) {
                Some((inner_w, length.checked_mul(inner_cnt)?))
            } else {
                Some((element.width(), *length))
            }
        }
        _ => None,
    }
}

/// Identifies all stateful registers in `analyzed` that can soundly be stored as native
/// `std::array<storage_t<elem_w>, count>`.
pub fn find_unpacked_array_regs(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
) -> HashMap<FlatSigId, UnpackedArrayInfo> {
    // 1. Collect disallowed signals (memory ports, assertions, fused pipeline inputs).
    let mut forbidden: HashSet<FlatSigId> = HashSet::new();
    for ram in &flat.memories {
        forbidden.extend([ram.raddr, ram.rdata, ram.waddr, ram.wdata, ram.wmask]);
        forbidden.extend(ram.enable);
    }
    for check in &flat.assertions {
        forbidden.insert(check.predicate);
    }
    for dom in &analyzed.domains {
        for isl in &dom.fused_islands {
            forbidden.extend(isl.input_signals.iter().copied());
        }
    }

    // 2. Seed candidates from stateful registers whose HwType is an eligible Array.
    let mut cands: HashMap<FlatSigId, UnpackedArrayInfo> = HashMap::new();
    for dom in &analyzed.domains {
        for &r in &dom.stateful_regs {
            if forbidden.contains(&r)
                || analyzed.eliminated_regs.contains(&r)
                || analyzed.ring_output_regs.contains_key(&r)
            {
                continue;
            }
            let fs = flat.signal(r);
            if fs.kind != SignalKind::Reg {
                continue;
            }
            if let Some((elem_w, count)) = flatten_array_type(&fs.hw_type)
                && (2..=64).contains(&elem_w)
                && count >= 2
                && elem_w.checked_mul(count) == Some(fs.width)
            {
                cands.insert(
                    r,
                    UnpackedArrayInfo {
                        elem_w,
                        count,
                        total_w: fs.width,
                    },
                );
            }
        }
    }

    if cands.is_empty() {
        return cands;
    }

    // 3. Disqualify any candidate that has an unsupported read or write anywhere in the design.
    for a in &flat.assigns {
        check_expr_reads(&a.rhs, &mut cands);
    }
    for cb in &flat.comb_blocks {
        check_stmts_rw(&cb.stmts, &mut cands);
    }
    for sb in &flat.seq_blocks {
        if let Some(ref rst) = sb.reset {
            check_stmts_rw(&rst.stmts, &mut cands);
        }
        check_stmts_rw(&sb.stmts, &mut cands);
    }

    cands
}

fn check_expr_reads(expr: &Expr, cands: &mut HashMap<FlatSigId, UnpackedArrayInfo>) {
    match expr {
        Expr::Const(_) => {}
        Expr::Signal { id, .. } => {
            // A bare whole-register read cannot be represented without repacking.
            cands.remove(&FlatSigId(id.0));
        }
        Expr::Slice { operand, hi, lo } => {
            if let Expr::Signal { id, .. } = operand.as_ref() {
                let sig = FlatSigId(id.0);
                if let Some(&ua) = cands.get(&sig) {
                    let valid =
                        *lo <= *hi && *hi < ua.total_w && (*lo / ua.elem_w) == (*hi / ua.elem_w);
                    if !valid {
                        cands.remove(&sig);
                    }
                    return;
                }
            }
            check_expr_reads(operand, cands);
        }
        Expr::Unary { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => check_expr_reads(operand, cands),
        Expr::Binary { lhs, rhs, .. } => {
            check_expr_reads(lhs, cands);
            check_expr_reads(rhs, cands);
        }
        Expr::Concat { parts, .. } => {
            for p in parts {
                check_expr_reads(p, cands);
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            check_expr_reads(cond, cands);
            check_expr_reads(then_val, cands);
            check_expr_reads(else_val, cands);
        }
        Expr::Select {
            index, elements, ..
        } => {
            check_expr_reads(index, cands);
            for el in elements {
                check_expr_reads(el, cands);
            }
        }
    }
}

fn check_stmts_rw(stmts: &[Stmt], cands: &mut HashMap<FlatSigId, UnpackedArrayInfo>) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                check_expr_reads(rhs, cands);
                let dst = FlatSigId(lhs.signal().0);
                if let Some(&ua) = cands.get(&dst) {
                    let valid = match *lhs {
                        LValue::Whole { .. } => matches!(rhs, Expr::Const(_)),
                        LValue::Slice { lo, width, .. } => {
                            width == 0
                                || (lo + width <= ua.total_w
                                    && ((lo / ua.elem_w) == ((lo + width - 1) / ua.elem_w)
                                        || matches!(rhs, Expr::Const(_))))
                        }
                    };
                    if !valid {
                        cands.remove(&dst);
                    }
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                check_expr_reads(cond, cands);
                check_stmts_rw(then_stmts, cands);
                check_stmts_rw(else_stmts, cands);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                check_expr_reads(scrutinee, cands);
                for it in items {
                    check_stmts_rw(&it.stmts, cands);
                }
                check_stmts_rw(default, cands);
            }
        }
    }
}
