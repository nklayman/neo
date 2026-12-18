//! Sound native array register unpacking for `neo-sim`.
//!
//! Recognizes stateful `SignalKind::Reg` signals whose `HwType` is a (possibly nested)
//! `HwType::Array` with element width `2..=1024` bits and verifies that every read and write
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
    /// Width of each flattened leaf element in bits (`2..=1024`).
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

/// Validates and filters `cands` against every combinational and sequential read/write in `flat`.
fn filter_valid_array_cands(
    flat: &FlatDesign,
    cands: &mut HashMap<FlatSigId, UnpackedArrayInfo>,
) {
    if cands.is_empty() {
        return;
    }
    for a in &flat.assigns {
        check_expr_reads(&a.rhs, cands);
    }
    for cb in &flat.comb_blocks {
        check_stmts_rw(&cb.stmts, cands);
    }
    for sb in &flat.seq_blocks {
        if let Some(ref rst) = sb.reset {
            check_stmts_rw(&rst.stmts, cands);
        }
        check_stmts_rw(&sb.stmts, cands);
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
        forbidden.extend(ram.read_enable);
    }
    for check in &flat.assertions {
        forbidden.insert(check.predicate);
    }
    for inst in &flat.submodule_insts {
        forbidden.extend(inst.reset_sig);
        forbidden.extend(inst.comb_out_input_sigs.iter().copied());
        forbidden.extend(inst.edge_input_sigs.iter().copied());
        forbidden.extend(inst.state_out_sigs.iter().flatten().copied());
        forbidden.extend(inst.comb_out_sigs.iter().flatten().copied());
    }
    for dom in &analyzed.domains {
        for isl in &dom.fused_islands {
            forbidden.extend(isl.input_signals.iter().copied());
        }
    }

    // 2. Seed candidates from stateful registers whose HwType is an eligible Array.
    // Record outer-dimension metadata for nested arrays so whole-row copies (e.g. snapshots)
    // can fall back to unpacking the outer dimension if leaf elements are accessed together.
    let mut cands: HashMap<FlatSigId, UnpackedArrayInfo> = HashMap::new();
    let mut outer_cands: HashMap<FlatSigId, UnpackedArrayInfo> = HashMap::new();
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
                && (2..=1024).contains(&elem_w)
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
            if let HwType::Array { element, length } = &fs.hw_type
                && flatten_array_type(element).is_some()
            {
                let outer_w = element.width();
                let outer_cnt = *length;
                if (2..=1024).contains(&outer_w)
                    && outer_cnt >= 2
                    && outer_w.checked_mul(outer_cnt) == Some(fs.width)
                {
                    outer_cands.insert(
                        r,
                        UnpackedArrayInfo {
                            elem_w: outer_w,
                            count: outer_cnt,
                            total_w: fs.width,
                        },
                    );
                }
            }
        }
    }

    // 3. Disqualify any candidate that has an unsupported read or write anywhere in the design.
    filter_valid_array_cands(flat, &mut cands);

    // 4. Retry nested arrays that failed leaf-level checks at their outer dimension only.
    let mut fallback_cands: HashMap<FlatSigId, UnpackedArrayInfo> = outer_cands
        .into_iter()
        .filter(|(sig, _)| !cands.contains_key(sig))
        .collect();
    filter_valid_array_cands(flat, &mut fallback_cands);
    cands.extend(fallback_cands);

    cands
}

fn check_expr_reads(expr: &Expr, cands: &mut HashMap<FlatSigId, UnpackedArrayInfo>) {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => {
                // A bare whole-register read cannot be represented without repacking.
                cands.remove(&FlatSigId(id.0));
            }
            Expr::Slice { operand, hi, lo } => {
                if let Expr::Signal { id, .. } = operand.as_ref() {
                    let sig = FlatSigId(id.0);
                    if let Some(&ua) = cands.get(&sig) {
                        let valid = *lo <= *hi
                            && *hi < ua.total_w
                            && (*lo / ua.elem_w) == (*hi / ua.elem_w);
                        if !valid {
                            cands.remove(&sig);
                        }
                        continue;
                    }
                }
                stack.push(operand);
            }
            Expr::Unary { operand, .. }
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
}

fn check_stmts_rw(stmts: &[Stmt], cands: &mut HashMap<FlatSigId, UnpackedArrayInfo>) {
    let mut stack = vec![stmts];
    while let Some(cur) = stack.pop() {
        for stmt in cur {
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
                    stack.push(else_stmts);
                    stack.push(then_stmts);
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    check_expr_reads(scrutinee, cands);
                    stack.push(default);
                    for it in items.iter().rev() {
                        stack.push(&it.stmts);
                    }
                }
            }
        }
    }
}
