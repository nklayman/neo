//! Sound pattern recognition for high-level Neo operations lowered to bit-level IR.
//!
//! `neo-elab` lowers operations like `array.select`, `priorityEncode`, `selectOneHot`,
//! and `array.write` into portable fixed-width IR shared by all hardware backends.
//! `neo-sim` recognizes those exact structural patterns and emits O(1) C++20 equivalents
//! (shift/word-indexed loads, `std::countr_zero`, one-hot indexed reads, and dynamic
//! slice writes) while preserving 100% bit-exact 2-state semantics.

use std::collections::{HashMap, HashSet};

use neo_ir::{BinaryOp, Expr, LValue, SignalId, SignalKind, Stmt, UnaryOp};

use crate::analysis::CombNode;
use crate::array_opt::UnpackedArrayInfo;
use crate::flatten::{FlatDesign, FlatSigId};

/// Uniformly strided `Expr::Select` reading slices `base_lo + i * stride` of a single signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StridedSelect {
    pub sig: FlatSigId,
    pub base_w: u32,
    pub base_lo: u32,
    pub stride: u32,
    pub elem_w: u32,
    pub count: u32,
}

/// Recognized `priorityEncode()` balanced mux tree (or its `Valid`/`Index` sliced projections).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityKind {
    /// 1 if any bit in `[lo, end)` is set, else 0.
    Valid,
    /// Lowest set bit offset `i` (`lo <= i < end`) plus `0`, or 0 if no bit is set.
    /// Specifically returns `i` (the literal encoded in each leaf) on hit, 0 on miss.
    Index { base_val: u32 },
    /// `Option` encoding: `((base_val + (i - lo)) << 1) | 1` on hit, 0 on miss.
    Option { base_val: u32 },
}

#[derive(Debug, Clone, Copy)]
pub struct PriorityEncodeMatch<'a> {
    pub operand: &'a Expr,
    pub lo: u32,
    pub end: u32,
    pub kind: PriorityKind,
}

/// Recognized `xs.selectOneHot(mask)` OR-tree of masked strided slices of a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectOneHotMatch {
    pub base_sig: FlatSigId,
    pub base_w: u32,
    pub base_lo: u32,
    pub stride: u32,
    pub elem_w: u32,
    pub mask_sig: FlatSigId,
    pub mask_w: u32,
    pub mask_lo: u32,
    pub count: u32,
}

/// Matches an `Expr::Select` whose elements are uniformly strided slices of one signal.
pub fn match_strided_select(elements: &[Expr], elem_w: u32) -> Option<StridedSelect> {
    if elements.len() < 2 || elem_w == 0 || elem_w > 1024 {
        return None;
    }
    let (sig0, base_w, lo0) = extract_signal_slice(&elements[0], elem_w)?;
    let (sig1, base_w1, lo1) = extract_signal_slice(&elements[1], elem_w)?;
    if sig1 != sig0 || base_w1 != base_w || lo1 <= lo0 {
        return None;
    }
    let stride = lo1 - lo0;
    for (i, el) in elements.iter().enumerate().skip(2) {
        let (sig, bw, lo) = extract_signal_slice(el, elem_w)?;
        let expected_lo = lo0.checked_add((i as u32).checked_mul(stride)?)?;
        if sig != sig0 || bw != base_w || lo != expected_lo {
            return None;
        }
    }
    let count = elements.len() as u32;
    let last_end = lo0
        .checked_add((count - 1).checked_mul(stride)?)?
        .checked_add(elem_w)?;
    if last_end > base_w {
        return None;
    }
    Some(StridedSelect {
        sig: sig0,
        base_w,
        base_lo: lo0,
        stride,
        elem_w,
        count,
    })
}

fn extract_signal_slice(expr: &Expr, expected_w: u32) -> Option<(FlatSigId, u32, u32)> {
    match expr {
        Expr::Slice { operand, hi, lo } => {
            if hi.checked_sub(*lo)?.checked_add(1)? != expected_w {
                return None;
            }
            if let Expr::Signal { id, width } = operand.as_ref() {
                Some((FlatSigId(id.0), *width, *lo))
            } else {
                None
            }
        }
        Expr::Signal { id, width } if *width == expected_w => Some((FlatSigId(id.0), *width, 0)),
        _ => None,
    }
}

/// Matches a `priorityEncode` balanced mux tree over `[0, W)` (or any subrange `[lo, end)`).
pub fn match_priority_encode(expr: &Expr) -> Option<PriorityEncodeMatch<'_>> {
    // Only consider Mux trees of width <= 64.
    let Expr::Mux {
        cond,
        width,
        ..
    } = expr
    else {
        return None;
    };
    if *width == 0 || *width > 64 {
        return None;
    }
    // Root must split on RedOr(Slice(operand, mid - 1, lo)) so we can identify `operand` and `lo`.
    let (operand, lo, mid) = extract_red_or_slice(cond)?;
    let op_w = operand.width();
    if !(2..=64).contains(&op_w) || mid <= lo || mid > op_w {
        return None;
    }
    // Check if the full tree covers `[lo, end)` for `end = lo + 2*(mid - lo)` or `end = op_w`.
    // In `operations.rs::priority(x, lo, end)`, `mid = lo + (end - lo) / 2`.
    // So `end - lo` is either `2 * (mid - lo)` or `2 * (mid - lo) + 1`.
    for cand_len in [2 * (mid - lo), 2 * (mid - lo) + 1] {
        let end = lo + cand_len;
        if end > op_w || cand_len < 2 {
            continue;
        }
        // Try each PriorityKind.
        for kind in [
            PriorityKind::Valid,
            PriorityKind::Index { base_val: lo },
            PriorityKind::Option { base_val: lo },
        ] {
            if verify_priority_node(expr, operand, lo, end, kind, *width) {
                return Some(PriorityEncodeMatch {
                    operand,
                    lo,
                    end,
                    kind,
                });
            }
        }
    }
    None
}

fn extract_red_or_slice(expr: &Expr) -> Option<(&Expr, u32, u32)> {
    match expr {
        Expr::Unary {
            op: UnaryOp::RedOr,
            operand,
            width: 1,
        } => match operand.as_ref() {
            Expr::Slice {
                operand: inner,
                hi,
                lo,
            } => Some((inner.as_ref(), *lo, *hi + 1)),
            other => Some((other, 0, other.width())),
        },
        // 1-bit `RedOr(Slice(op, bit, bit))` simplifies in `neo-ir::opt` to bare `Slice`.
        Expr::Slice { operand, hi, lo } if hi == lo => Some((operand.as_ref(), *lo, *hi + 1)),
        other if other.width() == 1 => Some((other, 0, 1)),
        _ => None,
    }
}

fn verify_priority_node(
    expr: &Expr,
    target: &Expr,
    lo: u32,
    end: u32,
    kind: PriorityKind,
    out_w: u32,
) -> bool {
    if expr.width() != out_w {
        return false;
    }
    if end - lo == 1 {
        let hit_val: u128 = match kind {
            PriorityKind::Valid => 1,
            PriorityKind::Index { .. } => u128::from(lo),
            PriorityKind::Option { .. } => (u128::from(lo) << 1) | 1,
        };
        let hit_masked = if out_w >= 128 {
            hit_val
        } else {
            hit_val & ((1u128 << out_w) - 1)
        };
        // If hit_masked == 0, constant folding may collapse `Mux(bit, 0, 0)` to `Const(0)`.
        if hit_masked == 0
            && let Expr::Const(c) = expr
            && c.as_u128() == Some(0)
        {
            return true;
        }
        // `neo-ir::opt` simplifies 1-bit `Mux(Slice(target, lo, lo), 1, 0)` to bare `Slice(target, lo, lo)`.
        if kind == PriorityKind::Valid && out_w == 1 && is_bit_slice_of(expr, target, lo) {
            return true;
        }
        let Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } = expr
        else {
            return false;
        };
        if !is_bit_slice_of(cond, target, lo) {
            return false;
        }
        let (Expr::Const(tc), Expr::Const(ec)) = (then_val.as_ref(), else_val.as_ref()) else {
            return false;
        };
        return tc.as_u128() == Some(hit_masked) && ec.as_u128() == Some(0);
    }

    let mid = lo + (end - lo) / 2;
    let Expr::Mux {
        cond,
        then_val,
        else_val,
        ..
    } = expr
    else {
        return false;
    };
    let Some((c_op, c_lo, c_end)) = extract_red_or_slice(cond) else {
        return false;
    };
    if c_op != target || c_lo != lo || c_end != mid {
        return false;
    }
    verify_priority_node(then_val, target, lo, mid, kind, out_w)
        && verify_priority_node(else_val, target, mid, end, kind, out_w)
}

fn is_bit_slice_of(expr: &Expr, target: &Expr, bit: u32) -> bool {
    match expr {
        Expr::Slice { operand, hi, lo } => *lo == bit && *hi == bit && operand.as_ref() == target,
        other => bit == 0 && other.width() == 1 && other == target,
    }
}

/// Matches an OR-tree of `Mux(Slice(mask, mask_lo + i, mask_lo + i), Slice(base, base_lo + i*stride, ...), 0)`
/// covering every `i` in `0..N` (`2 <= N <= 64`).
pub fn match_select_onehot(expr: &Expr) -> Option<SelectOneHotMatch> {
    let Expr::Binary {
        op: BinaryOp::BitOr,
        width,
        ..
    } = expr
    else {
        return None;
    };
    let elem_w = *width;
    if elem_w == 0 || elem_w > 1024 {
        return None;
    }
    let mut leaves: Vec<&Expr> = Vec::new();
    if !collect_bitor_mux_leaves(expr, 64, &mut leaves) || leaves.len() < 2 {
        return None;
    }

    // Parse every leaf as Mux(bit_slice(mask_sig, mbit), slice(base_sig, blo, elem_w), Const(0)).
    let mut parsed: Vec<(u32, u32)> = Vec::with_capacity(leaves.len());
    let mut mask_sig_opt: Option<(FlatSigId, u32)> = None;
    let mut base_sig_opt: Option<(FlatSigId, u32)> = None;

    for leaf in &leaves {
        let Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } = leaf
        else {
            return None;
        };
        let Expr::Const(ec) = else_val.as_ref() else {
            return None;
        };
        if ec.bits.bytes().any(|b| b != b'0') {
            return None;
        }
        let (msig, mw, mbit) = extract_signal_slice(cond, 1)?;
        let (bsig, bw, blo) = extract_signal_slice(then_val, elem_w)?;
        match mask_sig_opt {
            None => mask_sig_opt = Some((msig, mw)),
            Some((s, w)) if s == msig && w == mw => {}
            _ => return None,
        }
        match base_sig_opt {
            None => base_sig_opt = Some((bsig, bw)),
            Some((s, w)) if s == bsig && w == bw => {}
            _ => return None,
        }
        parsed.push((mbit, blo));
    }

    parsed.sort_by_key(|&(mbit, _)| mbit);
    let mask_lo = parsed[0].0;
    let base_lo = parsed[0].1;
    let count = parsed.len() as u32;
    if parsed[1].0 != mask_lo + 1 || parsed[1].1 <= base_lo {
        return None;
    }
    let stride = parsed[1].1 - base_lo;
    for (i, &(mbit, blo)) in parsed.iter().enumerate() {
        let expected_m = mask_lo + i as u32;
        let expected_b = base_lo.checked_add((i as u32).checked_mul(stride)?)?;
        if mbit != expected_m || blo != expected_b {
            return None;
        }
    }
    let (mask_sig, mask_w) = mask_sig_opt?;
    let (base_sig, base_w) = base_sig_opt?;
    if mask_lo + count > mask_w {
        return None;
    }
    if base_lo + (count - 1) * stride + elem_w > base_w {
        return None;
    }
    Some(SelectOneHotMatch {
        base_sig,
        base_w,
        base_lo,
        stride,
        elem_w,
        mask_sig,
        mask_w,
        mask_lo,
        count,
    })
}

fn collect_bitor_mux_leaves<'a>(
    expr: &'a Expr,
    max_leaves: usize,
    out: &mut Vec<&'a Expr>,
) -> bool {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        if let Expr::Binary {
            op: BinaryOp::BitOr,
            lhs,
            rhs,
            ..
        } = cur
        {
            stack.push(rhs);
            stack.push(lhs);
        } else {
            if !matches!(cur, Expr::Mux { .. }) || out.len() >= max_leaves {
                return false;
            }
            out.push(cur);
        }
    }
    true
}

/// Identifies signals statically guaranteed to have at most one set bit (e.g. `firstOne()` = `x & (0 - x)`
/// or `oneHot()` = `1 << idx`), propagating through `Mux`, `BitAnd`, shifts, slices, and wire aliases.
pub fn find_guaranteed_onehot_signals(flat: &FlatDesign) -> HashSet<FlatSigId> {
    let mem_rdatas: HashSet<FlatSigId> = flat.memories.iter().map(|m| m.rdata).collect();
    let mut writer_counts: HashMap<FlatSigId, usize> = HashMap::new();
    let mut single_exprs: Vec<(FlatSigId, &Expr)> = Vec::new();

    for a in &flat.assigns {
        let sig = FlatSigId(a.lhs.signal().0);
        *writer_counts.entry(sig).or_insert(0) += 1;
        if let LValue::Whole { .. } = a.lhs {
            single_exprs.push((sig, &a.rhs));
        }
    }
    for cb in &flat.comb_blocks {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        crate::analysis::collect_stmt_sig_io(&cb.stmts, &mut ws, &mut rs);
        for sig in ws {
            *writer_counts.entry(sig).or_insert(0) += 1;
        }
        if cb.stmts.len() == 1
            && let Stmt::Assign {
                lhs: LValue::Whole { signal },
                rhs,
            } = &cb.stmts[0]
        {
            single_exprs.push((FlatSigId(signal.0), rhs));
        }
    }

    single_exprs.retain(|(sig, _)| {
        writer_counts.get(sig) == Some(&1)
            && !mem_rdatas.contains(sig)
            && matches!(
                flat.signal(*sig).kind,
                SignalKind::Wire | SignalKind::PortOutput
            )
    });

    let mut out = HashSet::new();
    loop {
        let mut changed = false;
        for &(sig, rhs) in &single_exprs {
            if out.contains(&sig) {
                continue;
            }
            if is_at_most_one_hot(rhs, &out) {
                out.insert(sig);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    out.retain(|sig| flat.signal(*sig).width >= 2);
    out
}

fn is_at_most_one_hot(expr: &Expr, known: &HashSet<FlatSigId>) -> bool {
    match expr {
        // Zero or any single-bit constant.
        Expr::Const(c) => c.as_u128().is_some_and(|v| v.count_ones() <= 1),
        // 1-bit signals or signals already proven at-most-one-hot.
        Expr::Signal { id, width } => *width <= 1 || known.contains(&FlatSigId(id.0)),
        // Zero-extension or slicing preserves at-most-one-hot.
        Expr::ZeroExtend { operand, .. } | Expr::Slice { operand, .. } => {
            is_at_most_one_hot(operand, known)
        }
        // `x & (0 - x)` / `(0 - x) & x` (from `firstOne()`), or masking an at-most-one-hot value.
        Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs,
            rhs,
            ..
        } => {
            is_neg_of(rhs, lhs)
                || is_neg_of(lhs, rhs)
                || is_at_most_one_hot(lhs, known)
                || is_at_most_one_hot(rhs, known)
        }
        // Shifting an at-most-one-hot value left/right preserves at-most-one-hot (subsumes `1 << idx`).
        Expr::Binary {
            op: BinaryOp::Shl | BinaryOp::LShr,
            lhs,
            ..
        } => is_at_most_one_hot(lhs, known),
        // `Mux(cond, a, b)` when both branches are at-most-one-hot (subsumes `Mux(c, oh, 0)`).
        Expr::Mux {
            then_val, else_val, ..
        } => is_at_most_one_hot(then_val, known) && is_at_most_one_hot(else_val, known),
        _ => false,
    }
}

fn is_neg_of(expr: &Expr, target: &Expr) -> bool {
    matches!(
        expr,
        Expr::Binary {
            op: BinaryOp::Sub,
            lhs,
            rhs,
            ..
        } if matches!(lhs.as_ref(), Expr::Const(c) if c.as_u128() == Some(0)) && rhs.as_ref() == target
    )
}

/// Checks if a contiguous slice of `Stmt::If` statements represents a decoded write
/// `if (idx == 0) sig[base..base+E] = val; ... if (idx == N-1) sig[base+(N-1)*E..base+N*E] = val;`
/// Returns `(consumed_len, sig, base_lo, stride, elem_w, count, idx_expr, rhs_expr)`.
#[allow(clippy::type_complexity)]
pub fn match_decoded_slice_writes(
    stmts: &[Stmt],
) -> Option<(usize, FlatSigId, u32, u32, u32, u32, &Expr, &Expr)> {
    if stmts.len() < 2 {
        return None;
    }
    let (idx0, k0, sig0, lo0, w0, rhs0) = extract_eq_slice_write(&stmts[0])?;
    if k0 != 0
        || w0 == 0
        || w0 > 1024
        || expr_reads_sig(rhs0, SignalId(sig0.0))
        || expr_reads_sig(idx0, SignalId(sig0.0))
    {
        return None;
    }
    let (idx1, k1, sig1, lo1, w1, rhs1) = extract_eq_slice_write(&stmts[1])?;
    if k1 != 1 || idx1 != idx0 || sig1 != sig0 || w1 != w0 || rhs1 != rhs0 || lo1 <= lo0 {
        return None;
    }
    let stride = lo1 - lo0;
    let mut n = 2usize;
    while n < stmts.len() {
        let Some((idx, k, sig, lo, w, rhs)) = extract_eq_slice_write(&stmts[n]) else {
            break;
        };
        let Some(expected_lo) = lo0.checked_add((n as u32).checked_mul(stride)?) else {
            break;
        };
        if k != n as u64 || idx != idx0 || sig != sig0 || w != w0 || rhs != rhs0 || lo != expected_lo
        {
            break;
        }
        n += 1;
    }
    Some((n, sig0, lo0, stride, w0, n as u32, idx0, rhs0))
}

fn extract_eq_slice_write(stmt: &Stmt) -> Option<(&Expr, u64, FlatSigId, u32, u32, &Expr)> {
    let Stmt::If {
        cond,
        then_stmts,
        else_stmts,
    } = stmt
    else {
        return None;
    };
    if !else_stmts.is_empty() || then_stmts.len() != 1 {
        return None;
    }
    let (idx_expr, k) = extract_eq_const(cond)?;
    let Stmt::Assign { lhs, rhs } = &then_stmts[0] else {
        return None;
    };
    let LValue::Slice { signal, lo, width } = *lhs else {
        return None;
    };
    Some((idx_expr, k, FlatSigId(signal.0), lo, width, rhs))
}

pub fn extract_eq_const(cond: &Expr) -> Option<(&Expr, u64)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        lhs,
        rhs,
        ..
    } = cond
    else {
        return None;
    };
    if let Expr::Const(c) = rhs.as_ref()
        && let Some(v) = c.as_u64()
    {
        return Some((lhs.as_ref(), v));
    }
    if let Expr::Const(c) = lhs.as_ref()
        && let Some(v) = c.as_u64()
    {
        return Some((rhs.as_ref(), v));
    }
    None
}

/// Recognized bit-reversal concatenation: `Concat(op[lo], op[lo+1], ..., op[lo+width-1])`.
#[derive(Debug, Clone, Copy)]
pub struct BitReverseMatch<'a> {
    pub operand: &'a Expr,
    pub lo: u32,
    pub width: u32,
}

/// Matches `Concat` of `width` single-bit slices of the same operand in ascending LSB-to-MSB order
/// (putting bit `lo` at MSB and bit `lo + width - 1` at LSB, i.e., `bitreverse`).
pub fn match_bitreverse(expr: &Expr) -> Option<BitReverseMatch<'_>> {
    let Expr::Concat { parts, width } = expr else {
        return None;
    };
    let w = *width;
    if !(2..=64).contains(&w) || parts.len() != w as usize {
        return None;
    }
    let Expr::Slice {
        operand: first_op,
        hi: first_hi,
        lo: base_lo,
    } = &parts[0]
    else {
        return None;
    };
    if *first_hi != *base_lo {
        return None;
    }
    let operand = first_op.as_ref();
    if *base_lo + w > operand.width() {
        return None;
    }
    for (k, part) in parts.iter().enumerate().skip(1) {
        let Expr::Slice { operand: op_k, hi, lo } = part else {
            return None;
        };
        if hi != lo || *lo != *base_lo + k as u32 || op_k.as_ref() != operand {
            return None;
        }
    }
    Some(BitReverseMatch {
        operand,
        lo: *base_lo,
        width: w,
    })
}

fn is_twos_comp_neg(expr: &Expr, target: &Expr) -> bool {
    match expr {
        Expr::Binary {
            op: BinaryOp::Sub,
            lhs,
            rhs,
            ..
        } => {
            matches!(lhs.as_ref(), Expr::Const(c) if c.as_u128() == Some(0))
                && rhs.as_ref() == target
        }
        Expr::Binary {
            op: BinaryOp::Add,
            lhs,
            rhs,
            ..
        } => {
            let check = |neg_not: &Expr, one: &Expr| -> bool {
                matches!(one, Expr::Const(c) if c.as_u128() == Some(1))
                    && matches!(neg_not, Expr::Unary { op: UnaryOp::BitNot, operand, .. } if operand.as_ref() == target)
            };
            check(lhs.as_ref(), rhs.as_ref()) || check(rhs.as_ref(), lhs.as_ref())
        }
        _ => false,
    }
}

/// Matches `reverse(reverse(x) & (0 - reverse(x)))`, which isolates the highest set bit of `x`.
pub fn match_highest_one(expr: &Expr) -> Option<BitReverseMatch<'_>> {
    let outer = match_bitreverse(expr)?;
    if outer.lo != 0 || outer.operand.width() != outer.width {
        return None;
    }
    let Expr::Binary {
        op: BinaryOp::BitAnd,
        lhs,
        rhs,
        width,
    } = outer.operand
    else {
        return None;
    };
    if *width != outer.width {
        return None;
    }
    let rev_inner = if is_twos_comp_neg(rhs.as_ref(), lhs.as_ref()) {
        lhs.as_ref()
    } else if is_twos_comp_neg(lhs.as_ref(), rhs.as_ref()) {
        rhs.as_ref()
    } else {
        return None;
    };
    let inner = match_bitreverse(rev_inner)?;
    if inner.width != outer.width {
        return None;
    }
    Some(inner)
}

/// Matched combinational whole-signal copy with one dynamic strided slice overwrite:
/// `dst[i*elem_w +: elem_w] = ((en && idx == i) ? val : src[i*elem_w +: elem_w])` for all `i = 0..count`.
#[derive(Debug, Clone)]
pub struct CombSliceMuxUpdate<'a> {
    pub consumed: usize,
    pub dst_sig: FlatSigId,
    pub src_sig: FlatSigId,
    pub total_w: u32,
    pub elem_w: u32,
    pub count: u32,
    pub en_expr: Option<&'a Expr>,
    pub idx_expr: &'a Expr,
    pub val_expr: &'a Expr,
}

fn parse_eq_or_gated_eq(cond: &Expr) -> Option<(Option<&Expr>, &Expr, u64)> {
    if let Some((idx, k)) = extract_eq_const(cond) {
        return Some((None, idx, k));
    }
    let Expr::Binary {
        op: BinaryOp::BitAnd,
        lhs,
        rhs,
        width: 1,
    } = cond
    else {
        return None;
    };
    if let Some((idx, k)) = extract_eq_const(rhs.as_ref()) {
        return Some((Some(lhs.as_ref()), idx, k));
    }
    if let Some((idx, k)) = extract_eq_const(lhs.as_ref()) {
        return Some((Some(rhs.as_ref()), idx, k));
    }
    None
}

/// Matches consecutive slice-mux combinational updates starting at `nodes[0]`:
/// `dst[i*elem_w +: elem_w] = (en && idx == i) ? val : src[i*elem_w +: elem_w]` across `i = 0..count`.
pub fn match_comb_slice_mux_update<'a>(
    nodes: &[CombNode],
    flat: &'a FlatDesign,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
) -> Option<CombSliceMuxUpdate<'a>> {
    let CombNode::Assign(a0) = *nodes.first()? else {
        return None;
    };
    let LValue::Slice {
        signal: dst_id,
        lo: 0,
        width: elem_w,
    } = flat.assigns[a0].lhs
    else {
        return None;
    };
    let dst_sig = FlatSigId(dst_id.0);
    if unpacked_arrays.contains_key(&dst_sig) {
        return None;
    }
    let total_w = flat.signal(dst_sig).width;
    if !(1..=64).contains(&elem_w) || total_w <= elem_w || total_w % elem_w != 0 {
        return None;
    }
    let count = total_w / elem_w;
    if count < 4 || nodes.len() < count as usize {
        return None;
    }

    let Expr::Mux {
        cond,
        then_val,
        else_val,
        width,
    } = &flat.assigns[a0].rhs
    else {
        return None;
    };
    if *width != elem_w {
        return None;
    }
    let (en_expr, idx_expr, k0) = parse_eq_or_gated_eq(cond)?;
    if k0 != 0 || idx_expr.width() == 0 || idx_expr.width() > 64 {
        return None;
    }
    if let Some(en) = en_expr
        && en.width() != 1
    {
        return None;
    }
    let (src_sig, src_w, src_lo0) = extract_signal_slice(else_val.as_ref(), elem_w)?;
    if src_sig == dst_sig || src_w != total_w || src_lo0 != 0 || unpacked_arrays.contains_key(&src_sig)
    {
        return None;
    }
    let val_expr = then_val.as_ref();
    if expr_reads_sig(idx_expr, dst_id)
        || expr_reads_sig(val_expr, dst_id)
        || en_expr.is_some_and(|e| expr_reads_sig(e, dst_id))
    {
        return None;
    }

    for i in 1..count {
        let CombNode::Assign(ai) = nodes[i as usize] else {
            return None;
        };
        let LValue::Slice {
            signal: d_i,
            lo: lo_i,
            width: w_i,
        } = flat.assigns[ai].lhs
        else {
            return None;
        };
        let exp_lo = i * elem_w;
        if d_i != dst_id || lo_i != exp_lo || w_i != elem_w {
            return None;
        }
        let Expr::Mux {
            cond: c_i,
            then_val: t_i,
            else_val: e_i,
            width: mw_i,
        } = &flat.assigns[ai].rhs
        else {
            return None;
        };
        if *mw_i != elem_w || t_i.as_ref() != val_expr {
            return None;
        }
        let (en_i, idx_i, k_i) = parse_eq_or_gated_eq(c_i)?;
        if k_i != u64::from(i) || en_i != en_expr || idx_i != idx_expr {
            return None;
        }
        let (s_i, sw_i, slo_i) = extract_signal_slice(e_i.as_ref(), elem_w)?;
        if s_i != src_sig || sw_i != total_w || slo_i != exp_lo {
            return None;
        }
    }

    Some(CombSliceMuxUpdate {
        consumed: count as usize,
        dst_sig,
        src_sig,
        total_w,
        elem_w,
        count,
        en_expr,
        idx_expr,
        val_expr,
    })
}

/// Checks if a signal `SignalId` appears anywhere inside an `Expr`.
pub fn expr_reads_sig(expr: &Expr, target: SignalId) -> bool {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => {
                if *id == target {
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

#[cfg(test)]
mod tests {
    use super::*;
    use neo_ir::BitConst;

    fn make_decoded_if(idx: Expr, k: u64, dst_sig: SignalId, lo: u32, rhs: Expr) -> Stmt {
        Stmt::If {
            cond: Expr::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(idx),
                rhs: Box::new(Expr::Const(BitConst::from_u64(k, 1))),
                width: 1,
            },
            then_stmts: vec![Stmt::Assign {
                lhs: LValue::Slice {
                    signal: dst_sig,
                    lo,
                    width: 1,
                },
                rhs,
            }],
            else_stmts: vec![],
        }
    }

    #[test]
    fn match_decoded_slice_writes_rejects_self_reading_index() {
        let sig = SignalId(0);
        let idx_self = Expr::Slice {
            operand: Box::new(Expr::Signal { id: sig, width: 2 }),
            hi: 0,
            lo: 0,
        };
        let one = Expr::Const(BitConst::from_u64(1, 1));
        let self_stmts = vec![
            make_decoded_if(idx_self.clone(), 0, sig, 0, one.clone()),
            make_decoded_if(idx_self, 1, sig, 1, one.clone()),
        ];
        assert!(match_decoded_slice_writes(&self_stmts).is_none());

        // Positive case: `idx` is a distinct signal.
        let idx_other = Expr::Signal {
            id: SignalId(1),
            width: 1,
        };
        let ok_stmts = vec![
            make_decoded_if(idx_other.clone(), 0, sig, 0, one.clone()),
            make_decoded_if(idx_other, 1, sig, 1, one),
        ];
        let matched = match_decoded_slice_writes(&ok_stmts);
        assert!(matches!(
            matched,
            Some((2, FlatSigId(0), 0, 1, 1, 2, _, _))
        ));
    }
}
