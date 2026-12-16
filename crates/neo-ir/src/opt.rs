use std::collections::{HashMap, HashSet};

use crate::types::{
    BinaryOp, BitConst, Expr, HwType, Implementation, IrAssign, IrDesign, IrModule, LValue,
    SignalId, SignalKind, Stmt, UnaryOp,
};

/// Folds a standalone IR expression into a [`BitConst`] if it is purely constant.
pub fn fold_const_expr(expr: &Expr) -> Option<BitConst> {
    let mut folded = expr.clone();
    fold_expr(&mut folded);
    match folded {
        Expr::Const(c) => Some(c),
        _ => None,
    }
}

/// Runs sound, behavior-preserving IR optimization passes across every module in `design`:
/// 1. Constant folding (expressions and constant-condition `Stmt::If`),
/// 2. Pure alias wire copy propagation,
/// 3. Dead internal wire elimination.
pub fn optimize_design(design: &mut IrDesign) {
    for module in &mut design.modules {
        optimize_module(module);
        if let Some(meta) = design.module_timing.get_mut(&module.id) {
            let live: HashSet<SignalId> = module.signals.iter().map(|s| s.id).collect();
            meta.signal_timings.retain(|sid, _| live.contains(sid));
        }
    }
}

/// Runs IR optimization passes on a single [`IrModule`] until fixed point (up to 4 iterations).
pub fn optimize_module(m: &mut IrModule) {
    for _ in 0..4 {
        let mut changed = false;
        changed |= fold_constants_module(m);
        changed |= copy_propagate_module(m);
        changed |= eliminate_dead_wires_module(m);
        if !changed {
            break;
        }
    }
}

fn fold_constants_module(m: &mut IrModule) -> bool {
    let mut changed = false;
    for assign in &mut m.assigns {
        changed |= fold_expr(&mut assign.rhs);
    }
    for block in &mut m.comb_blocks {
        changed |= fold_stmts(&mut block.stmts);
    }
    for block in &mut m.seq_blocks {
        changed |= fold_stmts(&mut block.stmts);
        if let Some(reset) = &mut block.reset {
            changed |= fold_stmts(&mut reset.stmts);
        }
    }
    changed
}

fn fold_stmts(stmts: &mut Vec<Stmt>) -> bool {
    let mut changed = false;
    let old = std::mem::take(stmts);
    for stmt in old {
        match stmt {
            Stmt::Assign { lhs, mut rhs } => {
                changed |= fold_expr(&mut rhs);
                stmts.push(Stmt::Assign { lhs, rhs });
            }
            Stmt::If {
                mut cond,
                mut then_stmts,
                mut else_stmts,
            } => {
                changed |= fold_expr(&mut cond);
                changed |= fold_stmts(&mut then_stmts);
                changed |= fold_stmts(&mut else_stmts);
                if let Expr::Const(ref c) = cond
                    && let Some(v) = c.as_u128()
                {
                    changed = true;
                    if v != 0 {
                        stmts.extend(then_stmts);
                    } else {
                        stmts.extend(else_stmts);
                    }
                } else {
                    stmts.push(Stmt::If {
                        cond,
                        then_stmts,
                        else_stmts,
                    });
                }
            }
            Stmt::Case {
                mut scrutinee,
                unique,
                mut items,
                mut default,
            } => {
                changed |= fold_expr(&mut scrutinee);
                for item in &mut items {
                    changed |= fold_stmts(&mut item.stmts);
                }
                changed |= fold_stmts(&mut default);
                stmts.push(Stmt::Case {
                    scrutinee,
                    unique,
                    items,
                    default,
                });
            }
        }
    }
    changed
}

fn mask_u128(val: u128, width: u32) -> u128 {
    if width == 0 {
        0
    } else if width >= 128 {
        val
    } else {
        val & ((1u128 << width) - 1)
    }
}

fn sign_extend_i128(val: u128, width: u32) -> i128 {
    if width == 0 {
        return 0;
    }
    if width >= 128 {
        return val as i128;
    }
    let shift = 128 - width;
    ((val << shift) as i128) >> shift
}

fn dummy_expr() -> Expr {
    Expr::Const(BitConst {
        width: 0,
        bits: String::new(),
    })
}

enum FoldFrame {
    Unary {
        op: UnaryOp,
        operand_box: Box<Expr>,
        width: u32,
    },
    Binary {
        op: BinaryOp,
        lhs_box: Box<Expr>,
        rhs_box: Box<Expr>,
        width: u32,
    },
    Slice {
        operand_box: Option<Box<Expr>>,
        hi: u32,
        lo: u32,
    },
    ZeroExtend {
        operand_box: Box<Expr>,
        width: u32,
    },
    SignExtend {
        operand_box: Box<Expr>,
        width: u32,
    },
    Repeat {
        operand_box: Box<Expr>,
        count: u32,
        width: u32,
    },
    Concat {
        len: usize,
        width: u32,
    },
    Mux {
        cond_box: Box<Expr>,
        then_box: Box<Expr>,
        else_box: Box<Expr>,
        width: u32,
    },
    Select {
        index_box: Box<Expr>,
        len: usize,
        default_zero: bool,
        width: u32,
    },
}

enum FoldTask {
    Visit(Expr),
    PushValue(Expr),
    Reduce(FoldFrame),
}

enum SliceConcatPart {
    Whole(Expr),
    Sliced(Expr, u32, u32),
}

fn fold_unary_const(op: UnaryOp, operand: &Expr, width: u32) -> Option<Expr> {
    let Expr::Const(c) = operand else {
        return None;
    };
    if c.bits.len() != c.width as usize || !c.bits.bytes().all(|b| b == b'0' || b == b'1') {
        return None;
    }
    let folded = match op {
        UnaryOp::BitNot => {
            let bits: String = c
                .bits
                .bytes()
                .map(|b| if b == b'0' { '1' } else { '0' })
                .collect();
            BitConst { width, bits }
        }
        UnaryOp::LogNot => BitConst::from_u64(u64::from(c.bits.bytes().all(|b| b == b'0')), 1),
        UnaryOp::RedAnd => BitConst::from_u64(u64::from(c.bits.bytes().all(|b| b == b'1')), 1),
        UnaryOp::RedOr => BitConst::from_u64(u64::from(c.bits.bytes().any(|b| b == b'1')), 1),
        UnaryOp::RedXor => {
            let ones = c.bits.bytes().filter(|&b| b == b'1').count();
            BitConst::from_u64((ones & 1) as u64, 1)
        }
    };
    Some(Expr::Const(folded))
}

fn fold_binary_const(op: BinaryOp, lhs: &Expr, rhs: &Expr, width: u32) -> Option<Expr> {
    let (Expr::Const(lc), Expr::Const(rc)) = (lhs, rhs) else {
        return None;
    };
    let (Some(a), Some(b)) = (lc.as_u128(), rc.as_u128()) else {
        return None;
    };
    if lc.width > 128 || rc.width > 128 || width > 128 {
        return None;
    }
    let lw = lc.width;
    let res: Option<(u128, u32)> = match op {
        BinaryOp::BitAnd => Some((mask_u128(a & b, width), width)),
        BinaryOp::BitOr => Some((mask_u128(a | b, width), width)),
        BinaryOp::BitXor => Some((mask_u128(a ^ b, width), width)),
        BinaryOp::Add => Some((mask_u128(a.wrapping_add(b), width), width)),
        BinaryOp::Sub => Some((mask_u128(a.wrapping_sub(b), width), width)),
        BinaryOp::Mul => Some((mask_u128(a.wrapping_mul(b), width), width)),
        BinaryOp::Div if b != 0 => Some((mask_u128(a / b, width), width)),
        BinaryOp::Rem if b != 0 => Some((mask_u128(a % b, width), width)),
        BinaryOp::Shl => {
            let v = if b >= u128::from(width) {
                0
            } else {
                mask_u128(a << (b as u32), width)
            };
            Some((v, width))
        }
        BinaryOp::LShr => {
            let v = if b >= u128::from(lw) {
                0
            } else {
                mask_u128(a >> (b as u32), width)
            };
            Some((v, width))
        }
        BinaryOp::AShr => {
            let sa = sign_extend_i128(a, lw);
            let v = if b >= u128::from(lw) {
                if sa < 0 {
                    mask_u128(u128::MAX, width)
                } else {
                    0
                }
            } else {
                mask_u128((sa >> (b as u32)) as u128, width)
            };
            Some((v, width))
        }
        BinaryOp::Eq => Some((u128::from(a == b), 1)),
        BinaryOp::Neq => Some((u128::from(a != b), 1)),
        BinaryOp::ULt => Some((u128::from(a < b), 1)),
        BinaryOp::ULte => Some((u128::from(a <= b), 1)),
        BinaryOp::UGt => Some((u128::from(a > b), 1)),
        BinaryOp::UGte => Some((u128::from(a >= b), 1)),
        BinaryOp::SLt => Some((
            u128::from(sign_extend_i128(a, lw) < sign_extend_i128(b, lw)),
            1,
        )),
        BinaryOp::SLte => Some((
            u128::from(sign_extend_i128(a, lw) <= sign_extend_i128(b, lw)),
            1,
        )),
        BinaryOp::SGt => Some((
            u128::from(sign_extend_i128(a, lw) > sign_extend_i128(b, lw)),
            1,
        )),
        BinaryOp::SGte => Some((
            u128::from(sign_extend_i128(a, lw) >= sign_extend_i128(b, lw)),
            1,
        )),
        BinaryOp::Div | BinaryOp::Rem => None,
    };
    res.map(|(v, w)| Expr::Const(BitConst::from_u128(v, w)))
}

fn slice_concat_has_overlap(parts: &[Expr], ow: u32, lo: u32, hi: u32) -> bool {
    let req_lo = lo;
    let req_hi_excl = hi + 1;
    let mut cursor_hi = ow;
    for p in parts {
        let pw = p.width();
        if pw == 0 {
            continue;
        }
        let Some(part_lo) = cursor_hi.checked_sub(pw) else {
            break;
        };
        let part_hi_excl = cursor_hi;
        cursor_hi = part_lo;
        let ov_lo = req_lo.max(part_lo);
        let ov_hi_excl = req_hi_excl.min(part_hi_excl);
        if ov_lo < ov_hi_excl {
            return true;
        }
    }
    false
}

fn split_slice_concat_parts(
    parts: Vec<Expr>,
    ow: u32,
    lo: u32,
    hi: u32,
) -> Vec<SliceConcatPart> {
    let req_lo = lo;
    let req_hi_excl = hi + 1;
    let mut cursor_hi = ow;
    let mut sub_parts = Vec::new();
    for p in parts {
        let pw = p.width();
        if pw == 0 {
            continue;
        }
        let Some(part_lo) = cursor_hi.checked_sub(pw) else {
            break;
        };
        let part_hi_excl = cursor_hi;
        cursor_hi = part_lo;
        let ov_lo = req_lo.max(part_lo);
        let ov_hi_excl = req_hi_excl.min(part_hi_excl);
        if ov_lo < ov_hi_excl {
            let rel_lo = ov_lo - part_lo;
            let rel_hi = ov_hi_excl - 1 - part_lo;
            if rel_lo == 0 && rel_hi + 1 == pw {
                sub_parts.push(SliceConcatPart::Whole(p));
            } else {
                sub_parts.push(SliceConcatPart::Sliced(p, rel_hi, rel_lo));
            }
        }
    }
    sub_parts
}

fn reduce_slice(
    operand_val: Expr,
    operand_box: Option<Box<Expr>>,
    hi: u32,
    lo: u32,
    tasks: &mut Vec<FoldTask>,
    values: &mut Vec<Expr>,
    changed: &mut bool,
) {
    let ow = operand_val.width();
    if lo == 0 && ow > 0 && hi.checked_add(1) == Some(ow) {
        *changed = true;
        values.push(operand_val);
    } else if let Expr::Const(c) = &operand_val
        && ow > 0
        && lo <= hi
        && hi < ow
        && c.bits.len() == ow as usize
        && c.bits.is_ascii()
    {
        let start = (ow - 1 - hi) as usize;
        let end = (ow - lo) as usize;
        *changed = true;
        values.push(Expr::Const(BitConst {
            width: hi - lo + 1,
            bits: c.bits[start..end].to_string(),
        }));
    } else if let Expr::Slice { lo: inner_lo, .. } = &operand_val
        && lo <= hi
        && hi < ow
        && let (Some(new_hi), Some(new_lo)) = (inner_lo.checked_add(hi), inner_lo.checked_add(lo))
    {
        let Expr::Slice {
            operand: mut inner, ..
        } = operand_val
        else {
            unreachable!();
        };
        let inner_expr = std::mem::replace(&mut *inner, dummy_expr());
        let shell = operand_box.or(Some(inner));
        *changed = true;
        tasks.push(FoldTask::Reduce(FoldFrame::Slice {
            operand_box: shell,
            hi: new_hi,
            lo: new_lo,
        }));
        tasks.push(FoldTask::PushValue(inner_expr));
    } else if let Expr::Concat { parts, .. } = &operand_val
        && ow > 0
        && lo <= hi
        && hi < ow
        && slice_concat_has_overlap(parts, ow, lo, hi)
    {
        let Expr::Concat { parts, .. } = operand_val else {
            unreachable!();
        };
        let sub_parts = split_slice_concat_parts(parts, ow, lo, hi);
        let len = sub_parts.len();
        debug_assert!(len > 0);
        *changed = true;
        if len > 1 {
            tasks.push(FoldTask::Reduce(FoldFrame::Concat {
                len,
                width: hi - lo + 1,
            }));
        }
        let mut reuse_box = if len == 1 { operand_box } else { None };
        for sp in sub_parts.into_iter().rev() {
            match sp {
                SliceConcatPart::Whole(p) => tasks.push(FoldTask::PushValue(p)),
                SliceConcatPart::Sliced(p, rel_hi, rel_lo) => {
                    tasks.push(FoldTask::Reduce(FoldFrame::Slice {
                        operand_box: reuse_box.take(),
                        hi: rel_hi,
                        lo: rel_lo,
                    }));
                    tasks.push(FoldTask::PushValue(p));
                }
            }
        }
    } else if matches!(&operand_val, Expr::Mux { .. }) && lo <= hi && hi < ow {
        let Expr::Mux {
            mut cond,
            mut then_val,
            mut else_val,
            ..
        } = operand_val
        else {
            unreachable!();
        };
        let cond_expr = std::mem::replace(&mut *cond, dummy_expr());
        let then_expr = std::mem::replace(&mut *then_val, dummy_expr());
        let else_expr = std::mem::replace(&mut *else_val, dummy_expr());
        *changed = true;
        values.push(cond_expr);
        tasks.push(FoldTask::Reduce(FoldFrame::Mux {
            cond_box: cond,
            then_box: then_val,
            else_box: else_val,
            width: hi - lo + 1,
        }));
        tasks.push(FoldTask::Reduce(FoldFrame::Slice {
            operand_box: None,
            hi,
            lo,
        }));
        tasks.push(FoldTask::PushValue(else_expr));
        tasks.push(FoldTask::Reduce(FoldFrame::Slice {
            operand_box,
            hi,
            lo,
        }));
        tasks.push(FoldTask::PushValue(then_expr));
    } else {
        let operand = match operand_box {
            Some(mut b) => {
                *b = operand_val;
                b
            }
            None => Box::new(operand_val),
        };
        values.push(Expr::Slice { operand, hi, lo });
    }
}

fn fold_expr(expr: &mut Expr) -> bool {
    if matches!(expr, Expr::Const(_) | Expr::Signal { .. }) {
        return false;
    }

    let root = std::mem::replace(expr, dummy_expr());
    let mut tasks: Vec<FoldTask> = vec![FoldTask::Visit(root)];
    let mut values: Vec<Expr> = Vec::new();
    let mut changed = false;

    while let Some(task) = tasks.pop() {
        match task {
            FoldTask::Visit(node) => match node {
                Expr::Const(_) | Expr::Signal { .. } => values.push(node),
                Expr::Unary {
                    op,
                    mut operand,
                    width,
                } => {
                    let child = std::mem::replace(&mut *operand, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::Unary {
                        op,
                        operand_box: operand,
                        width,
                    }));
                    tasks.push(FoldTask::Visit(child));
                }
                Expr::Binary {
                    op,
                    mut lhs,
                    mut rhs,
                    width,
                } => {
                    let l = std::mem::replace(&mut *lhs, dummy_expr());
                    let r = std::mem::replace(&mut *rhs, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::Binary {
                        op,
                        lhs_box: lhs,
                        rhs_box: rhs,
                        width,
                    }));
                    tasks.push(FoldTask::Visit(r));
                    tasks.push(FoldTask::Visit(l));
                }
                Expr::Slice {
                    mut operand,
                    hi,
                    lo,
                } => {
                    let child = std::mem::replace(&mut *operand, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::Slice {
                        operand_box: Some(operand),
                        hi,
                        lo,
                    }));
                    tasks.push(FoldTask::Visit(child));
                }
                Expr::ZeroExtend { mut operand, width } => {
                    let child = std::mem::replace(&mut *operand, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::ZeroExtend {
                        operand_box: operand,
                        width,
                    }));
                    tasks.push(FoldTask::Visit(child));
                }
                Expr::SignExtend { mut operand, width } => {
                    let child = std::mem::replace(&mut *operand, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::SignExtend {
                        operand_box: operand,
                        width,
                    }));
                    tasks.push(FoldTask::Visit(child));
                }
                Expr::Repeat {
                    mut operand,
                    count,
                    width,
                } => {
                    let child = std::mem::replace(&mut *operand, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::Repeat {
                        operand_box: operand,
                        count,
                        width,
                    }));
                    tasks.push(FoldTask::Visit(child));
                }
                Expr::Concat { parts, width } => {
                    let len = parts.len();
                    tasks.push(FoldTask::Reduce(FoldFrame::Concat { len, width }));
                    for p in parts.into_iter().rev() {
                        tasks.push(FoldTask::Visit(p));
                    }
                }
                Expr::Mux {
                    mut cond,
                    mut then_val,
                    mut else_val,
                    width,
                } => {
                    let c = std::mem::replace(&mut *cond, dummy_expr());
                    let t = std::mem::replace(&mut *then_val, dummy_expr());
                    let e = std::mem::replace(&mut *else_val, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::Mux {
                        cond_box: cond,
                        then_box: then_val,
                        else_box: else_val,
                        width,
                    }));
                    tasks.push(FoldTask::Visit(e));
                    tasks.push(FoldTask::Visit(t));
                    tasks.push(FoldTask::Visit(c));
                }
                Expr::Select {
                    mut index,
                    elements,
                    default_zero,
                    width,
                } => {
                    let len = elements.len();
                    let idx_expr = std::mem::replace(&mut *index, dummy_expr());
                    tasks.push(FoldTask::Reduce(FoldFrame::Select {
                        index_box: index,
                        len,
                        default_zero,
                        width,
                    }));
                    for el in elements.into_iter().rev() {
                        tasks.push(FoldTask::Visit(el));
                    }
                    tasks.push(FoldTask::Visit(idx_expr));
                }
            },
            FoldTask::PushValue(v) => values.push(v),
            FoldTask::Reduce(frame) => match frame {
                FoldFrame::Unary {
                    op,
                    mut operand_box,
                    width,
                } => {
                    let operand_val = values.pop().unwrap();
                    if let Some(folded) = fold_unary_const(op, &operand_val, width) {
                        changed = true;
                        values.push(folded);
                    } else {
                        *operand_box = operand_val;
                        values.push(Expr::Unary {
                            op,
                            operand: operand_box,
                            width,
                        });
                    }
                }
                FoldFrame::Binary {
                    op,
                    mut lhs_box,
                    mut rhs_box,
                    width,
                } => {
                    let rhs_val = values.pop().unwrap();
                    let lhs_val = values.pop().unwrap();
                    if let Some(folded) = fold_binary_const(op, &lhs_val, &rhs_val, width) {
                        changed = true;
                        values.push(folded);
                    } else {
                        *lhs_box = lhs_val;
                        *rhs_box = rhs_val;
                        values.push(Expr::Binary {
                            op,
                            lhs: lhs_box,
                            rhs: rhs_box,
                            width,
                        });
                    }
                }
                FoldFrame::Slice {
                    operand_box,
                    hi,
                    lo,
                } => {
                    let operand_val = values.pop().unwrap();
                    reduce_slice(
                        operand_val,
                        operand_box,
                        hi,
                        lo,
                        &mut tasks,
                        &mut values,
                        &mut changed,
                    );
                }
                FoldFrame::ZeroExtend {
                    mut operand_box,
                    width,
                } => {
                    let operand_val = values.pop().unwrap();
                    let ow = operand_val.width();
                    if width == ow {
                        changed = true;
                        values.push(operand_val);
                    } else if let Expr::Const(c) = &operand_val
                        && width > ow
                        && c.bits.len() == ow as usize
                    {
                        let mut bits = "0".repeat((width - ow) as usize);
                        bits.push_str(&c.bits);
                        changed = true;
                        values.push(Expr::Const(BitConst { width, bits }));
                    } else {
                        *operand_box = operand_val;
                        values.push(Expr::ZeroExtend {
                            operand: operand_box,
                            width,
                        });
                    }
                }
                FoldFrame::SignExtend {
                    mut operand_box,
                    width,
                } => {
                    let operand_val = values.pop().unwrap();
                    let ow = operand_val.width();
                    if width == ow {
                        changed = true;
                        values.push(operand_val);
                    } else if let Expr::Const(c) = &operand_val
                        && width > ow
                        && c.bits.len() == ow as usize
                    {
                        let sign = c.bits.chars().next().unwrap_or('0');
                        let mut bits: String =
                            std::iter::repeat_n(sign, (width - ow) as usize).collect();
                        bits.push_str(&c.bits);
                        changed = true;
                        values.push(Expr::Const(BitConst { width, bits }));
                    } else {
                        *operand_box = operand_val;
                        values.push(Expr::SignExtend {
                            operand: operand_box,
                            width,
                        });
                    }
                }
                FoldFrame::Repeat {
                    mut operand_box,
                    count,
                    width,
                } => {
                    let operand_val = values.pop().unwrap();
                    if count == 1 {
                        changed = true;
                        values.push(operand_val);
                    } else if let Expr::Const(c) = &operand_val
                        && width <= 1024
                        && c.bits.len() == c.width as usize
                    {
                        changed = true;
                        values.push(Expr::Const(BitConst {
                            width,
                            bits: c.bits.repeat(count as usize),
                        }));
                    } else {
                        *operand_box = operand_val;
                        values.push(Expr::Repeat {
                            operand: operand_box,
                            count,
                            width,
                        });
                    }
                }
                FoldFrame::Concat { len, width } => {
                    let start = values.len() - len;
                    let mut merged: Vec<Expr> = Vec::with_capacity(len);
                    let mut did_merge = false;
                    for p in values.drain(start..) {
                        if let (Some(Expr::Const(prev)), Expr::Const(cur)) =
                            (merged.last_mut(), &p)
                            && prev.bits.len() == prev.width as usize
                            && cur.bits.len() == cur.width as usize
                        {
                            prev.bits.push_str(&cur.bits);
                            prev.width = prev.width.saturating_add(cur.width);
                            did_merge = true;
                        } else {
                            merged.push(p);
                        }
                    }
                    if merged.len() == 1 {
                        changed = true;
                        values.push(merged.pop().unwrap());
                    } else {
                        if did_merge {
                            changed = true;
                        }
                        values.push(Expr::Concat {
                            parts: merged,
                            width,
                        });
                    }
                }
                FoldFrame::Mux {
                    mut cond_box,
                    mut then_box,
                    mut else_box,
                    width,
                } => {
                    let else_v = values.pop().unwrap();
                    let then_v = values.pop().unwrap();
                    let cond_v = values.pop().unwrap();
                    if let Expr::Const(c) = &cond_v
                        && let Some(v) = c.as_u128()
                    {
                        changed = true;
                        values.push(if v != 0 { then_v } else { else_v });
                    } else {
                        *cond_box = cond_v;
                        *then_box = then_v;
                        *else_box = else_v;
                        values.push(Expr::Mux {
                            cond: cond_box,
                            then_val: then_box,
                            else_val: else_box,
                            width,
                        });
                    }
                }
                FoldFrame::Select {
                    mut index_box,
                    len,
                    default_zero,
                    width,
                } => {
                    let start = values.len() - len;
                    let mut elems: Vec<Expr> = values.drain(start..).collect();
                    let idx_v = values.pop().unwrap();
                    if let Expr::Const(c) = &idx_v
                        && let Some(idx) = c.as_u128()
                    {
                        if let Some(i) = usize::try_from(idx).ok().filter(|&i| i < elems.len()) {
                            changed = true;
                            values.push(elems.swap_remove(i));
                        } else if default_zero {
                            changed = true;
                            values.push(Expr::Const(BitConst::zero(width)));
                        } else if let Some(last) = elems.pop() {
                            changed = true;
                            values.push(last);
                        } else {
                            *index_box = idx_v;
                            values.push(Expr::Select {
                                index: index_box,
                                elements: elems,
                                default_zero,
                                width,
                            });
                        }
                    } else {
                        *index_box = idx_v;
                        values.push(Expr::Select {
                            index: index_box,
                            elements: elems,
                            default_zero,
                            width,
                        });
                    }
                }
            },
        }
    }

    *expr = values.pop().unwrap();
    debug_assert!(values.is_empty());
    changed
}

fn collect_module_root_signals(
    m: &IrModule,
    include_stmt_reads: bool,
    out: &mut HashSet<SignalId>,
) {
    for p in &m.properties {
        out.extend([p.predicate, p.clock]);
        out.extend(p.reset);
    }
    for p in &m.ports {
        out.insert(p.signal);
    }
    for intf in &m.interfaces {
        for f in &intf.fields {
            out.insert(f.signal);
        }
    }
    for inst in &m.instances {
        for (_, sid) in &inst.connections {
            out.insert(*sid);
        }
    }
    match &m.implementation {
        Implementation::Rtl | Implementation::External => {}
        Implementation::Memory { clock, enable, .. } => {
            out.insert(*clock);
            out.extend(*enable);
        }
    }
    let collect_stmts: fn(&[Stmt], &mut HashSet<SignalId>) = if include_stmt_reads {
        collect_stmt_all_signals
    } else {
        collect_stmt_lhs_signals
    };
    for block in &m.comb_blocks {
        collect_stmts(&block.stmts, out);
    }
    for block in &m.seq_blocks {
        out.insert(block.clock);
        collect_stmts(&block.stmts, out);
        if let Some(reset) = &block.reset {
            out.insert(reset.signal);
            collect_stmts(&reset.stmts, out);
        }
    }
}

fn copy_propagate_module(m: &mut IrModule) -> bool {
    let sig_map: HashMap<SignalId, &crate::IrSignal> =
        m.signals.iter().map(|s| (s.id, s)).collect();

    // Exclude any signal referenced by ports, interfaces, instance connections, memory control,
    // procedural LHS, or seq clocks.
    let mut pinned: HashSet<SignalId> = HashSet::new();
    collect_module_root_signals(m, false, &mut pinned);

    // Count continuous assign drivers per signal and record whole-signal alias candidates.
    let mut assign_count: HashMap<SignalId, usize> = HashMap::new();
    let mut direct_alias: HashMap<SignalId, Expr> = HashMap::new();
    for assign in &m.assigns {
        let sid = assign.lhs.signal();
        *assign_count.entry(sid).or_insert(0) += 1;
        if let LValue::Whole { signal } = assign.lhs
            && !pinned.contains(&signal)
            && let Some(&sig) = sig_map.get(&signal)
            && sig.kind == SignalKind::Wire
            && sig.width > 0
            && !matches!(sig.hw_type, HwType::Clock)
        {
            match &assign.rhs {
                Expr::Signal { id, width }
                    if *id != signal
                        && *width == sig.width
                        && sig_map
                            .get(id)
                            .is_some_and(|s| !matches!(s.hw_type, HwType::Clock)) =>
                {
                    direct_alias.insert(signal, assign.rhs.clone());
                }
                Expr::Const(c) if c.width == sig.width => {
                    direct_alias.insert(signal, assign.rhs.clone());
                }
                _ => {}
            }
        }
    }

    direct_alias.retain(|sid, _| assign_count.get(sid).copied() == Some(1));
    if direct_alias.is_empty() {
        return false;
    }

    // Resolve transitive alias chains (breaking if a cycle is encountered).
    let mut resolved: HashMap<SignalId, Expr> = HashMap::new();
    for (&sid, rhs) in &direct_alias {
        let mut cur = rhs.clone();
        let mut seen: HashSet<SignalId> = HashSet::new();
        seen.insert(sid);
        let mut cyclic = false;
        while let Expr::Signal { id: next, .. } = cur {
            if !seen.insert(next) {
                cyclic = true;
                break;
            }
            if let Some(next_rhs) = direct_alias.get(&next) {
                cur = next_rhs.clone();
            } else {
                break;
            }
        }
        if !cyclic {
            resolved.insert(sid, cur);
        }
    }
    if resolved.is_empty() {
        return false;
    }

    let mut changed = false;
    for assign in &mut m.assigns {
        // Don't rewrite an alias wire's own defining assignment.
        if let LValue::Whole { signal } = assign.lhs
            && resolved.contains_key(&signal)
        {
            continue;
        }
        changed |= substitute_expr(&mut assign.rhs, &resolved);
    }
    for block in &mut m.comb_blocks {
        changed |= substitute_stmts(&mut block.stmts, &resolved);
    }
    for block in &mut m.seq_blocks {
        changed |= substitute_stmts(&mut block.stmts, &resolved);
        if let Some(reset) = &mut block.reset {
            changed |= substitute_stmts(&mut reset.stmts, &resolved);
        }
    }
    changed
}

fn substitute_stmts(stmts: &mut [Stmt], map: &HashMap<SignalId, Expr>) -> bool {
    let mut changed = false;
    for stmt in stmts {
        match stmt {
            Stmt::Assign { rhs, .. } => {
                changed |= substitute_expr(rhs, map);
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                changed |= substitute_expr(cond, map);
                changed |= substitute_stmts(then_stmts, map);
                changed |= substitute_stmts(else_stmts, map);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                changed |= substitute_expr(scrutinee, map);
                for item in items {
                    changed |= substitute_stmts(&mut item.stmts, map);
                }
                changed |= substitute_stmts(default, map);
            }
        }
    }
    changed
}

fn substitute_expr(root: &mut Expr, map: &HashMap<SignalId, Expr>) -> bool {
    match root {
        Expr::Const(_) => return false,
        Expr::Signal { id, .. } => {
            if let Some(rep) = map.get(id) {
                *root = rep.clone();
                return true;
            }
            return false;
        }
        _ => {}
    }

    let mut changed = false;
    let mut stack: Vec<&mut Expr> = vec![root];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => {
                if let Some(rep) = map.get(id) {
                    *expr = rep.clone();
                    changed = true;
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
            Expr::Concat { parts, .. } => {
                for p in parts.iter_mut().rev() {
                    stack.push(p);
                }
            }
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
                for el in elements.iter_mut().rev() {
                    stack.push(el);
                }
                stack.push(index);
            }
        }
    }
    changed
}

fn eliminate_dead_wires_module(m: &mut IrModule) -> bool {
    let mut live: HashSet<SignalId> = HashSet::new();
    collect_module_root_signals(m, true, &mut live);
    for s in &m.signals {
        if s.kind != SignalKind::Wire {
            live.insert(s.id);
        }
    }

    // Reverse-dependency worklist liveness over continuous assigns.
    let mut drivers_of: HashMap<SignalId, Vec<usize>> = HashMap::new();
    for (idx, assign) in m.assigns.iter().enumerate() {
        drivers_of.entry(assign.lhs.signal()).or_default().push(idx);
    }
    let mut worklist: Vec<SignalId> = live.iter().copied().collect();
    let mut reads_buf: Vec<SignalId> = Vec::new();
    while let Some(sid) = worklist.pop() {
        if let Some(assign_indices) = drivers_of.get(&sid) {
            for &idx in assign_indices {
                reads_buf.clear();
                collect_expr_signals(&m.assigns[idx].rhs, &mut reads_buf);
                for &r in &reads_buf {
                    if live.insert(r) {
                        worklist.push(r);
                    }
                }
            }
        }
    }

    let orig_assigns = m.assigns.len();
    let orig_signals = m.signals.len();
    let keep_assign = |a: &IrAssign| live.contains(&a.lhs.signal());
    m.assigns.retain(keep_assign);
    m.signals.retain(|s| live.contains(&s.id));
    m.assigns.len() != orig_assigns || m.signals.len() != orig_signals
}

fn collect_stmt_lhs_signals(stmts: &[Stmt], out: &mut HashSet<SignalId>) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                out.insert(lhs.signal());
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                collect_stmt_lhs_signals(then_stmts, out);
                collect_stmt_lhs_signals(else_stmts, out);
            }
            Stmt::Case { items, default, .. } => {
                for item in items {
                    collect_stmt_lhs_signals(&item.stmts, out);
                }
                collect_stmt_lhs_signals(default, out);
            }
        }
    }
}

fn collect_stmt_all_signals(stmts: &[Stmt], out: &mut HashSet<SignalId>) {
    let mut rhs_buf = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                out.insert(lhs.signal());
                rhs_buf.clear();
                collect_expr_signals(rhs, &mut rhs_buf);
                out.extend(rhs_buf.iter().copied());
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                rhs_buf.clear();
                collect_expr_signals(cond, &mut rhs_buf);
                out.extend(rhs_buf.iter().copied());
                collect_stmt_all_signals(then_stmts, out);
                collect_stmt_all_signals(else_stmts, out);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                rhs_buf.clear();
                collect_expr_signals(scrutinee, &mut rhs_buf);
                out.extend(rhs_buf.iter().copied());
                for item in items {
                    collect_stmt_all_signals(&item.stmts, out);
                }
                collect_stmt_all_signals(default, out);
            }
        }
    }
}

pub fn collect_expr_signals(root: &Expr, out: &mut Vec<SignalId>) {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => out.push(*id),
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(operand),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(lhs);
                stack.push(rhs);
            }
            Expr::Concat { parts, .. } => {
                for p in parts {
                    stack.push(p);
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                stack.push(cond);
                stack.push(then_val);
                stack.push(else_val);
            }
            Expr::Select {
                index, elements, ..
            } => {
                stack.push(index);
                for el in elements {
                    stack.push(el);
                }
            }
        }
    }
}
