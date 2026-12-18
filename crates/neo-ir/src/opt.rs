use std::collections::{HashMap, HashSet};

use crate::types::{
    BinaryOp, BitConst, Expr, HwType, Implementation, IrAssign, IrDesign, IrModule,
    IrModuleDebug, LValue, PortDir, SignalId, SignalKind, Stmt, UnaryOp,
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
/// 1. Constant & algebraic folding,
/// 2. Pure alias wire copy propagation (preserving user signal names),
/// 3. Instance port passthrough folding,
/// 4. Dead internal wire elimination.
pub fn optimize_design(design: &mut IrDesign) {
    for module in &mut design.modules {
        let debug = design.module_debug.get_mut(&module.id);
        optimize_module_with_debug(module, debug);
    }
    if fold_instance_passthroughs(design) {
        for module in &mut design.modules {
            let debug = design.module_debug.get_mut(&module.id);
            optimize_module_with_debug(module, debug);
        }
    }
    for module in &design.modules {
        let live: HashSet<SignalId> = module.signals.iter().map(|s| s.id).collect();
        if let Some(meta) = design.module_timing.get_mut(&module.id) {
            meta.signal_timings.retain(|sid, _| live.contains(sid));
        }
        if let Some(dbg) = design.module_debug.get_mut(&module.id) {
            dbg.retain_live_signals(&live);
        }
    }
}

/// Runs IR optimization passes on a single [`IrModule`] until fixed point (up to 4 iterations).
pub fn optimize_module(m: &mut IrModule) {
    optimize_module_with_debug(m, None);
}

fn optimize_module_with_debug(m: &mut IrModule, mut debug: Option<&mut IrModuleDebug>) {
    for _ in 0..4 {
        let mut changed = false;
        changed |= fold_constants_module(m);
        changed |= copy_propagate_module(m, debug.as_deref_mut());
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

fn fold_if_chain(
    mut cond: Expr,
    mut then_stmts: Vec<Stmt>,
    mut else_stmts: Vec<Stmt>,
    changed: &mut bool,
    out: &mut Vec<Stmt>,
) {
    let mut arms: Vec<(Expr, Vec<Stmt>)> = Vec::new();
    let tail_stmts: Vec<Stmt> = loop {
        *changed |= fold_expr(&mut cond);
        *changed |= fold_stmts(&mut then_stmts);
        if let Expr::Const(ref c) = cond
            && let Some(v) = c.as_u128()
        {
            *changed = true;
            if v != 0 {
                break then_stmts;
            }
            if else_stmts.len() == 1
                && matches!(else_stmts[0], Stmt::If { .. })
                && let Stmt::If {
                    cond: nc,
                    then_stmts: nt,
                    else_stmts: ne,
                } = else_stmts.pop().unwrap()
            {
                cond = nc;
                then_stmts = nt;
                else_stmts = ne;
                continue;
            }
            *changed |= fold_stmts(&mut else_stmts);
            break else_stmts;
        }
        if else_stmts.len() == 1
            && matches!(else_stmts[0], Stmt::If { .. })
            && let Stmt::If {
                cond: nc,
                then_stmts: nt,
                else_stmts: ne,
            } = else_stmts.pop().unwrap()
        {
            arms.push((cond, then_stmts));
            cond = nc;
            then_stmts = nt;
            else_stmts = ne;
            continue;
        }
        *changed |= fold_stmts(&mut else_stmts);
        arms.push((cond, then_stmts));
        break else_stmts;
    };

    let mut acc = tail_stmts;
    while let Some((c, t)) = arms.pop() {
        if t.is_empty() && acc.is_empty() {
            *changed = true;
        } else if t.is_empty() {
            let mut inv = Expr::Unary {
                op: UnaryOp::LogNot,
                operand: Box::new(c),
                width: 1,
            };
            fold_expr(&mut inv);
            *changed = true;
            acc = vec![Stmt::If {
                cond: inv,
                then_stmts: acc,
                else_stmts: Vec::new(),
            }];
        } else {
            acc = vec![Stmt::If {
                cond: c,
                then_stmts: t,
                else_stmts: acc,
            }];
        }
    }
    out.extend(acc);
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
                cond,
                then_stmts,
                else_stmts,
            } => {
                fold_if_chain(cond, then_stmts, else_stmts, &mut changed, stmts);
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
                if let Expr::Const(ref sc) = scrutinee
                    && sc.bits.len() == sc.width as usize
                    && sc.bits.bytes().all(|b| b == b'0' || b == b'1')
                {
                    changed = true;
                    if let Some(matched) = items.into_iter().find(|item| {
                        item.patterns
                            .iter()
                            .any(|p| p.width == sc.width && p.bits == sc.bits)
                    }) {
                        stmts.extend(matched.stmts);
                    } else {
                        stmts.extend(default);
                    }
                } else if items.iter().all(|item| item.stmts.is_empty()) && default.is_empty() {
                    changed = true;
                } else {
                    stmts.push(Stmt::Case {
                        scrutinee,
                        unique,
                        items,
                        default,
                    });
                }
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
    } else if matches!(&operand_val, Expr::ZeroExtend { .. }) && lo <= hi && hi < ow {
        let Expr::ZeroExtend {
            operand: mut inner, ..
        } = operand_val
        else {
            unreachable!();
        };
        let xw = inner.width();
        if xw > 0 && hi < xw {
            let inner_expr = std::mem::replace(&mut *inner, dummy_expr());
            let shell = operand_box.or(Some(inner));
            *changed = true;
            tasks.push(FoldTask::Reduce(FoldFrame::Slice {
                operand_box: shell,
                hi,
                lo,
            }));
            tasks.push(FoldTask::PushValue(inner_expr));
        } else if lo >= xw {
            *changed = true;
            values.push(Expr::Const(BitConst::zero(hi - lo + 1)));
        } else {
            let new_w = hi - lo + 1;
            let inner_expr = std::mem::replace(&mut *inner, dummy_expr());
            *changed = true;
            if lo == 0 {
                tasks.push(FoldTask::Reduce(FoldFrame::ZeroExtend {
                    operand_box: inner,
                    width: new_w,
                }));
                tasks.push(FoldTask::PushValue(inner_expr));
            } else {
                tasks.push(FoldTask::Reduce(FoldFrame::ZeroExtend {
                    operand_box: operand_box.unwrap_or_else(|| Box::new(dummy_expr())),
                    width: new_w,
                }));
                tasks.push(FoldTask::Reduce(FoldFrame::Slice {
                    operand_box: Some(inner),
                    hi: xw - 1,
                    lo,
                }));
                tasks.push(FoldTask::PushValue(inner_expr));
            }
        }
    } else if matches!(&operand_val, Expr::SignExtend { .. })
        && lo <= hi
        && hi < ow
        && let Expr::SignExtend { operand: ref inner, .. } = operand_val
        && inner.width() > 0
        && hi < inner.width()
    {
        let Expr::SignExtend {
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
            hi,
            lo,
        }));
        tasks.push(FoldTask::PushValue(inner_expr));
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
                        let expr = Expr::Unary {
                            op,
                            operand: operand_box,
                            width,
                        };
                        if let Some(simp) = simplify_unary_expr(&expr) {
                            changed = true;
                            values.push(simp);
                        } else {
                            values.push(expr);
                        }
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
                    } else if let Some(simp) =
                        simplify_binary_expr(op, &lhs_val, &rhs_val, width)
                    {
                        changed = true;
                        values.push(simp);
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
                    let drained: Vec<Expr> = values.drain(start..).collect();
                    let mut merged: Vec<Expr> = Vec::with_capacity(len);
                    let mut did_merge = false;

                    fn push_concat_part(
                        merged: &mut Vec<Expr>,
                        did_merge: &mut bool,
                        part: Expr,
                    ) {
                        if let Expr::Concat { parts, .. } = part {
                            *did_merge = true;
                            for p in parts {
                                push_concat_part(merged, did_merge, p);
                            }
                            return;
                        }
                        if part.width() == 0 {
                            *did_merge = true;
                            return;
                        }
                        match (merged.last_mut(), &part) {
                            (Some(Expr::Const(prev)), Expr::Const(cur))
                                if prev.bits.len() == prev.width as usize
                                    && cur.bits.len() == cur.width as usize =>
                            {
                                prev.bits.push_str(&cur.bits);
                                prev.width = prev.width.saturating_add(cur.width);
                                *did_merge = true;
                            }
                            (
                                Some(Expr::Slice {
                                    operand: op1,
                                    hi: hi1,
                                    lo: lo1,
                                }),
                                Expr::Slice {
                                    operand: op2,
                                    hi: hi2,
                                    lo: lo2,
                                },
                            ) if op1 == op2 && hi2.checked_add(1) == Some(*lo1) => {
                                *lo1 = *lo2;
                                *did_merge = true;
                                if *lo1 == 0 && hi1.checked_add(1) == Some(op1.width()) {
                                    let whole = (**op1).clone();
                                    *merged.last_mut().unwrap() = whole;
                                }
                            }
                            _ => merged.push(part),
                        }
                    }

                    for p in drained {
                        push_concat_part(&mut merged, &mut did_merge, p);
                    }
                    if merged.is_empty() {
                        changed = true;
                        values.push(Expr::Const(BitConst::zero(width)));
                    } else if merged.len() == 1 {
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
                    let mut cond_v = values.pop().unwrap();
                    if let Expr::Const(c) = &cond_v
                        && let Some(v) = c.as_u128()
                    {
                        changed = true;
                        values.push(if v != 0 { then_v } else { else_v });
                    } else if then_v == else_v {
                        changed = true;
                        values.push(then_v);
                    } else {
                        let (then_v, else_v) = if let Expr::Unary {
                            op: UnaryOp::BitNot | UnaryOp::LogNot,
                            operand,
                            width: 1,
                        } = &cond_v
                            && operand.width() == 1
                        {
                            changed = true;
                            cond_v = (**operand).clone();
                            (else_v, then_v)
                        } else {
                            (then_v, else_v)
                        };
                        if width == 1
                            && let (Expr::Const(tc), Expr::Const(ec)) = (&then_v, &else_v)
                        {
                            if tc.as_u128() == Some(1) && ec.as_u128() == Some(0) {
                                changed = true;
                                values.push(cond_v);
                                continue;
                            }
                            if tc.as_u128() == Some(0) && ec.as_u128() == Some(1) {
                                changed = true;
                                let inv = Expr::Unary {
                                    op: UnaryOp::BitNot,
                                    operand: Box::new(cond_v),
                                    width: 1,
                                };
                                values.push(simplify_unary_expr(&inv).unwrap_or(inv));
                                continue;
                            }
                        }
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
        Implementation::Rtl | Implementation::External | Implementation::ClockGate => {}
        Implementation::Memory {
            clock,
            enable,
            read_clock,
            read_enable,
            ..
        } => {
            out.insert(*clock);
            out.extend(*enable);
            out.extend(*read_clock);
            out.extend(*read_enable);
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

fn is_synthetic_signal(
    sid: SignalId,
    name: &str,
    debug: Option<&IrModuleDebug>,
) -> bool {
    if debug.is_some_and(|d| d.synthetic_signals.contains(&sid)) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "__dead_alias_",
        "_reg_",
        "_case_",
        "_match_",
        "_lfn_",
        "_rhs_",
        "_sdiv_",
        "_srem_",
        "_gate_",
        "_property_",
        "_assert_",
        "_assume_",
        "_cover_",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

fn const_is_zero(c: &BitConst) -> bool {
    !c.bits.is_empty() && c.bits.len() == c.width as usize && c.bits.bytes().all(|b| b == b'0')
}

fn const_is_all_ones(c: &BitConst) -> bool {
    !c.bits.is_empty() && c.bits.len() == c.width as usize && c.bits.bytes().all(|b| b == b'1')
}

fn const_is_one(c: &BitConst) -> bool {
    c.width > 0
        && c.bits.len() == c.width as usize
        && c.bits.as_bytes().last() == Some(&b'1')
        && c.bits[..c.bits.len() - 1].bytes().all(|b| b == b'0')
}

fn simplify_unary_expr(expr: &Expr) -> Option<Expr> {
    let Expr::Unary { op, operand, width } = expr else {
        return None;
    };
    match op {
        UnaryOp::BitNot => {
            if let Expr::Unary {
                op: UnaryOp::BitNot,
                operand: inner,
                width: iw,
            } = operand.as_ref()
                && iw == width
            {
                return Some((**inner).clone());
            }
            None
        }
        UnaryOp::RedOr | UnaryOp::RedAnd | UnaryOp::RedXor => {
            if *width == 1 && operand.width() == 1 {
                return Some((**operand).clone());
            }
            None
        }
        UnaryOp::LogNot if *width == 1 => match operand.as_ref() {
            Expr::Unary {
                op: UnaryOp::LogNot | UnaryOp::BitNot,
                operand: inner,
                ..
            } if inner.width() == 1 => Some((**inner).clone()),
            Expr::Binary {
                op: BinaryOp::Eq,
                lhs,
                rhs,
                ..
            } => Some(Expr::Binary {
                op: BinaryOp::Neq,
                lhs: lhs.clone(),
                rhs: rhs.clone(),
                width: 1,
            }),
            Expr::Binary {
                op: BinaryOp::Neq,
                lhs,
                rhs,
                ..
            } => Some(Expr::Binary {
                op: BinaryOp::Eq,
                lhs: lhs.clone(),
                rhs: rhs.clone(),
                width: 1,
            }),
            _ => None,
        },
        UnaryOp::LogNot => None,
    }
}

fn extract_sig_bit_slice(expr: &Expr) -> Option<(SignalId, u32, u32, u32)> {
    match expr {
        Expr::Slice { operand, hi, lo } => {
            if let Expr::Signal { id, width } = operand.as_ref() {
                Some((*id, *width, *lo, *hi))
            } else {
                None
            }
        }
        Expr::Unary {
            op: UnaryOp::RedOr,
            operand,
            width: 1,
        } => {
            if let Expr::Slice {
                operand: inner,
                hi,
                lo,
            } = operand.as_ref()
                && let Expr::Signal { id, width } = inner.as_ref()
            {
                Some((*id, *width, *lo, *hi))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn simplify_binary_expr(op: BinaryOp, lhs: &Expr, rhs: &Expr, width: u32) -> Option<Expr> {
    if width == 0 {
        return None;
    }
    let lw = lhs.width();
    let rw = rhs.width();
    match op {
        BinaryOp::Add => {
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) && lw == width {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_zero(c)) && rw == width {
                return Some(rhs.clone());
            }
            None
        }
        BinaryOp::Sub => {
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) && lw == width {
                return Some(lhs.clone());
            }
            None
        }
        BinaryOp::BitAnd => {
            if matches!(lhs, Expr::Const(c) if const_is_zero(c))
                || matches!(rhs, Expr::Const(c) if const_is_zero(c))
            {
                return Some(Expr::Const(BitConst::zero(width)));
            }
            if matches!(rhs, Expr::Const(c) if const_is_all_ones(c)) && lw == width {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_all_ones(c)) && rw == width {
                return Some(rhs.clone());
            }
            if lhs == rhs && lw == width {
                return Some(lhs.clone());
            }
            None
        }
        BinaryOp::BitOr => {
            if matches!(lhs, Expr::Const(c) if const_is_all_ones(c))
                || matches!(rhs, Expr::Const(c) if const_is_all_ones(c))
            {
                return Some(Expr::Const(BitConst {
                    width,
                    bits: "1".repeat(width as usize),
                }));
            }
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) && lw == width {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_zero(c)) && rw == width {
                return Some(rhs.clone());
            }
            if lhs == rhs && lw == width {
                return Some(lhs.clone());
            }
            if width == 1
                && let (Some((id_l, sig_w, lo_l, hi_l)), Some((id_r, _, lo_r, hi_r))) =
                    (extract_sig_bit_slice(lhs), extract_sig_bit_slice(rhs))
                && id_l == id_r
                && (hi_l.checked_add(1) == Some(lo_r) || hi_r.checked_add(1) == Some(lo_l))
            {
                let lo = lo_l.min(lo_r);
                let hi = hi_l.max(hi_r);
                let sliced = if lo == 0 && hi.checked_add(1) == Some(sig_w) {
                    Expr::Signal {
                        id: id_l,
                        width: sig_w,
                    }
                } else {
                    Expr::Slice {
                        operand: Box::new(Expr::Signal {
                            id: id_l,
                            width: sig_w,
                        }),
                        hi,
                        lo,
                    }
                };
                return Some(Expr::Unary {
                    op: UnaryOp::RedOr,
                    operand: Box::new(sliced),
                    width: 1,
                });
            }
            None
        }
        BinaryOp::BitXor => {
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) && lw == width {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_zero(c)) && rw == width {
                return Some(rhs.clone());
            }
            if lhs == rhs && lw == width {
                return Some(Expr::Const(BitConst::zero(width)));
            }
            None
        }
        BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => {
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) && lw == width {
                return Some(lhs.clone());
            }
            None
        }
        BinaryOp::Mul => {
            if matches!(lhs, Expr::Const(c) if const_is_zero(c))
                || matches!(rhs, Expr::Const(c) if const_is_zero(c))
            {
                return Some(Expr::Const(BitConst::zero(width)));
            }
            if matches!(rhs, Expr::Const(c) if const_is_one(c)) && lw == width {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_one(c)) && rw == width {
                return Some(rhs.clone());
            }
            None
        }
        BinaryOp::Eq if width == 1 && lw == 1 && rw == 1 => {
            if matches!(rhs, Expr::Const(c) if const_is_one(c)) {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_one(c)) {
                return Some(rhs.clone());
            }
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) {
                let inv = Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(lhs.clone()),
                    width: 1,
                };
                return Some(simplify_unary_expr(&inv).unwrap_or(inv));
            }
            if matches!(lhs, Expr::Const(c) if const_is_zero(c)) {
                let inv = Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(rhs.clone()),
                    width: 1,
                };
                return Some(simplify_unary_expr(&inv).unwrap_or(inv));
            }
            None
        }
        BinaryOp::Neq if width == 1 && lw == 1 && rw == 1 => {
            if matches!(rhs, Expr::Const(c) if const_is_zero(c)) {
                return Some(lhs.clone());
            }
            if matches!(lhs, Expr::Const(c) if const_is_zero(c)) {
                return Some(rhs.clone());
            }
            if matches!(rhs, Expr::Const(c) if const_is_one(c)) {
                let inv = Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(lhs.clone()),
                    width: 1,
                };
                return Some(simplify_unary_expr(&inv).unwrap_or(inv));
            }
            if matches!(lhs, Expr::Const(c) if const_is_one(c)) {
                let inv = Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(rhs.clone()),
                    width: 1,
                };
                return Some(simplify_unary_expr(&inv).unwrap_or(inv));
            }
            None
        }
        _ => None,
    }
}

fn fold_instance_passthroughs(design: &mut IrDesign) -> bool {
    let mut port_dirs: HashMap<(crate::ModuleId, String), PortDir> = HashMap::new();
    for m in &design.modules {
        for p in &m.ports {
            port_dirs.insert((m.id, p.name.clone()), p.dir);
        }
    }

    let mut any_changed = false;
    for _ in 0..4 {
        let mut round_changed = false;
        for m in &mut design.modules {
            if !matches!(m.implementation, Implementation::Rtl) || m.instances.is_empty() {
                continue;
            }
            let debug = design.module_debug.get(&m.id);
            let sig_map: HashMap<SignalId, &crate::IrSignal> =
                m.signals.iter().map(|s| (s.id, s)).collect();

            let mut inst_in_conns: HashMap<SignalId, usize> = HashMap::new();
            let mut inst_out_conns: HashMap<SignalId, usize> = HashMap::new();
            for inst in &m.instances {
                for (pname, sid) in &inst.connections {
                    match port_dirs.get(&(inst.module, pname.clone())) {
                        Some(PortDir::Input) => {
                            *inst_in_conns.entry(*sid).or_insert(0) += 1;
                        }
                        Some(PortDir::Output) => {
                            *inst_out_conns.entry(*sid).or_insert(0) += 1;
                        }
                        None => {}
                    }
                }
            }

            let mut other_ext_refs: HashSet<SignalId> = HashSet::new();
            for p in &m.properties {
                other_ext_refs.extend([p.predicate, p.clock]);
                other_ext_refs.extend(p.reset);
            }
            for intf in &m.interfaces {
                for f in &intf.fields {
                    other_ext_refs.insert(f.signal);
                }
            }

            let mut assigns_of: HashMap<SignalId, Vec<usize>> = HashMap::new();
            let mut single_sig_reader_assign: HashMap<SignalId, Vec<(usize, SignalId)>> =
                HashMap::new();
            let mut rhs_reads: HashMap<SignalId, usize> = HashMap::new();
            let mut reads_buf = Vec::new();
            for (idx, assign) in m.assigns.iter().enumerate() {
                assigns_of.entry(assign.lhs.signal()).or_default().push(idx);
                reads_buf.clear();
                collect_expr_signals(&assign.rhs, &mut reads_buf);
                for &r in &reads_buf {
                    *rhs_reads.entry(r).or_insert(0) += 1;
                }
                if let (
                    LValue::Whole { signal: dst },
                    Expr::Signal { id: src, width },
                ) = (&assign.lhs, &assign.rhs)
                    && sig_map.get(dst).is_some_and(|s| s.width == *width)
                {
                    single_sig_reader_assign
                        .entry(*src)
                        .or_default()
                        .push((idx, *dst));
                }
            }

            let mut comb_writes: HashSet<SignalId> = HashSet::new();
            let mut seq_writes: HashSet<SignalId> = HashSet::new();
            for block in &m.comb_blocks {
                collect_stmt_lhs_signals(&block.stmts, &mut comb_writes);
                collect_stmt_rhs_signals(&block.stmts, &mut rhs_reads);
            }
            for block in &m.seq_blocks {
                other_ext_refs.insert(block.clock);
                collect_stmt_lhs_signals(&block.stmts, &mut seq_writes);
                collect_stmt_rhs_signals(&block.stmts, &mut rhs_reads);
                if let Some(reset) = &block.reset {
                    other_ext_refs.insert(reset.signal);
                    collect_stmt_lhs_signals(&reset.stmts, &mut seq_writes);
                    collect_stmt_rhs_signals(&reset.stmts, &mut rhs_reads);
                }
            }

            let mut conn_rewrites: Vec<(usize, usize, SignalId)> = Vec::new();
            let mut drop_assigns: HashSet<usize> = HashSet::new();
            let mut touched: HashSet<SignalId> = HashSet::new();

            for (inst_idx, inst) in m.instances.iter().enumerate() {
                let inst_prefix = format!("{}_", inst.name);
                for (conn_idx, (pname, sig_id_ref)) in inst.connections.iter().enumerate() {
                    let sig_id = *sig_id_ref;
                    if touched.contains(&sig_id) || other_ext_refs.contains(&sig_id) {
                        continue;
                    }
                    let Some(&sig) = sig_map.get(&sig_id) else {
                        continue;
                    };
                    if sig.kind != SignalKind::Wire
                        || sig.width == 0
                        || matches!(sig.hw_type, HwType::Clock)
                    {
                        continue;
                    }
                    let eligible = is_synthetic_signal(sig_id, &sig.name, debug)
                        || sig.name.starts_with(&inst_prefix);
                    if !eligible || comb_writes.contains(&sig_id) || seq_writes.contains(&sig_id) {
                        continue;
                    }
                    match port_dirs.get(&(inst.module, pname.clone())) {
                        Some(PortDir::Input) => {
                            if inst_in_conns.get(&sig_id).copied().unwrap_or(0) != 1
                                || inst_out_conns.get(&sig_id).copied().unwrap_or(0) != 0
                                || rhs_reads.get(&sig_id).copied().unwrap_or(0) != 0
                            {
                                continue;
                            }
                            let Some(assign_indices) = assigns_of.get(&sig_id) else {
                                continue;
                            };
                            if assign_indices.len() != 1 {
                                continue;
                            }
                            let a_idx = assign_indices[0];
                            if drop_assigns.contains(&a_idx) {
                                continue;
                            }
                            let assign = &m.assigns[a_idx];
                            if let (
                                LValue::Whole { signal: lhs_sig },
                                Expr::Signal { id: src_id, width },
                            ) = (&assign.lhs, &assign.rhs)
                                && *lhs_sig == sig_id
                                && *src_id != sig_id
                                && *width == sig.width
                                && !touched.contains(src_id)
                                && sig_map.get(src_id).is_some_and(|s| {
                                    s.width == sig.width && !matches!(s.hw_type, HwType::Clock)
                                })
                            {
                                conn_rewrites.push((inst_idx, conn_idx, *src_id));
                                drop_assigns.insert(a_idx);
                                touched.insert(sig_id);
                                touched.insert(*src_id);
                            }
                        }
                        Some(PortDir::Output) => {
                            if inst_out_conns.get(&sig_id).copied().unwrap_or(0) != 1
                                || inst_in_conns.get(&sig_id).copied().unwrap_or(0) != 0
                                || assigns_of.contains_key(&sig_id)
                                || rhs_reads.get(&sig_id).copied().unwrap_or(0) != 1
                            {
                                continue;
                            }
                            let Some(readers) = single_sig_reader_assign.get(&sig_id) else {
                                continue;
                            };
                            if readers.len() != 1 {
                                continue;
                            }
                            let (a_idx, dst_id) = readers[0];
                            if dst_id == sig_id
                                || drop_assigns.contains(&a_idx)
                                || touched.contains(&dst_id)
                            {
                                continue;
                            }
                            let Some(&dst_sig) = sig_map.get(&dst_id) else {
                                continue;
                            };
                            if !matches!(dst_sig.kind, SignalKind::Wire | SignalKind::PortOutput)
                                || dst_sig.width != sig.width
                                || matches!(dst_sig.hw_type, HwType::Clock)
                            {
                                continue;
                            }
                            if dst_sig.kind == SignalKind::PortOutput
                                && rhs_reads.get(&dst_id).copied().unwrap_or(0) != 0
                            {
                                continue;
                            }
                            let dst_single_driver = assigns_of
                                .get(&dst_id)
                                .is_some_and(|v| v.len() == 1 && v[0] == a_idx)
                                && !comb_writes.contains(&dst_id)
                                && !seq_writes.contains(&dst_id)
                                && inst_out_conns.get(&dst_id).copied().unwrap_or(0) == 0;
                            if !dst_single_driver {
                                continue;
                            }
                            conn_rewrites.push((inst_idx, conn_idx, dst_id));
                            drop_assigns.insert(a_idx);
                            touched.insert(sig_id);
                            touched.insert(dst_id);
                        }
                        None => {}
                    }
                }
            }
            drop(sig_map);

            if !conn_rewrites.is_empty() {
                for (inst_idx, conn_idx, new_sig) in conn_rewrites {
                    m.instances[inst_idx].connections[conn_idx].1 = new_sig;
                }
                let mut idx = 0usize;
                m.assigns.retain(|_| {
                    let keep = !drop_assigns.contains(&idx);
                    idx += 1;
                    keep
                });
                eliminate_dead_wires_module(m);
                round_changed = true;
                any_changed = true;
            }
        }
        if !round_changed {
            break;
        }
    }
    any_changed
}

fn is_rich_hw_type(ty: &HwType) -> bool {
    !matches!(ty, HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock)
}

fn copy_propagate_module(m: &mut IrModule, mut debug: Option<&mut IrModuleDebug>) -> bool {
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

    // Resolve transitive alias chains with memoization (breaking if a cycle is encountered).
    let mut resolved: HashMap<SignalId, Expr> = HashMap::new();
    let mut cyclic_set: HashSet<SignalId> = HashSet::new();
    for (&sid, rhs) in &direct_alias {
        if resolved.contains_key(&sid) || cyclic_set.contains(&sid) {
            continue;
        }
        let mut chain = vec![sid];
        let mut cur = rhs.clone();
        let mut seen: HashSet<SignalId> = HashSet::new();
        seen.insert(sid);
        let mut hit_cycle = false;
        while let Expr::Signal { id: next, .. } = cur {
            if let Some(target) = resolved.get(&next) {
                cur = target.clone();
                break;
            }
            if cyclic_set.contains(&next) || !seen.insert(next) {
                hit_cycle = true;
                break;
            }
            if let Some(next_rhs) = direct_alias.get(&next) {
                chain.push(next);
                cur = next_rhs.clone();
            } else {
                break;
            }
        }
        if hit_cycle {
            cyclic_set.extend(chain);
        } else {
            for node in chain {
                resolved.insert(node, cur.clone());
            }
        }
    }

    let mut changed = false;

    if !resolved.is_empty() {
        // When a user-named alias wire points to a compiler-generated temporary signal
        // (e.g. `logic dec = case ...;` -> `assign dec = _case_0`), preserve the user name
        // by transferring it onto the target before eliminating the alias.
        let mut live_names: HashSet<String> = m
            .signals
            .iter()
            .filter(|s| !resolved.contains_key(&s.id))
            .map(|s| s.name.clone())
            .collect();
        let mut sorted_aliases: Vec<SignalId> = resolved.keys().copied().collect();
        sorted_aliases.sort_by_key(|s| s.0);
        let mut renamed_targets: HashSet<SignalId> = HashSet::new();
        let mut renames: Vec<(SignalId, SignalId, String, Option<HwType>)> = Vec::new();

        for alias_sid in sorted_aliases {
            let Some(&alias_sig) = sig_map.get(&alias_sid) else {
                continue;
            };
            if is_synthetic_signal(alias_sid, &alias_sig.name, debug.as_deref()) {
                continue;
            }
            let Some(Expr::Signal { id: target_sid, .. }) = resolved.get(&alias_sid) else {
                continue;
            };
            let target_sid = *target_sid;
            if renamed_targets.contains(&target_sid) {
                continue;
            }
            let Some(&target_sig) = sig_map.get(&target_sid) else {
                continue;
            };
            if !matches!(target_sig.kind, SignalKind::Wire | SignalKind::Reg)
                || !is_synthetic_signal(target_sid, &target_sig.name, debug.as_deref())
            {
                continue;
            }
            if live_names.contains(&alias_sig.name) {
                continue;
            }
            live_names.insert(alias_sig.name.clone());
            renamed_targets.insert(target_sid);
            let upgraded_ty = if !is_rich_hw_type(&target_sig.hw_type)
                && is_rich_hw_type(&alias_sig.hw_type)
                && target_sig.width == alias_sig.width
            {
                Some(alias_sig.hw_type.clone())
            } else {
                None
            };
            renames.push((alias_sid, target_sid, alias_sig.name.clone(), upgraded_ty));
        }
        drop(sig_map);

        if !renames.is_empty() {
            let mut sig_index: HashMap<SignalId, usize> = HashMap::new();
            for (idx, sig) in m.signals.iter().enumerate() {
                sig_index.insert(sig.id, idx);
            }
            for (alias_sid, target_sid, user_name, upgraded_ty) in renames {
                if let (Some(&a_idx), Some(&t_idx)) =
                    (sig_index.get(&alias_sid), sig_index.get(&target_sid))
                {
                    m.signals[a_idx].name = format!("__dead_alias_{}", alias_sid.0);
                    m.signals[t_idx].name = user_name;
                    if let Some(ty) = upgraded_ty {
                        m.signals[t_idx].hw_type = ty;
                    }
                    if let Some(dbg) = debug.as_deref_mut() {
                        dbg.synthetic_signals.insert(alias_sid);
                        dbg.synthetic_signals.remove(&target_sid);
                        if !dbg.signal_locs.contains_key(&target_sid)
                            && let Some(loc) = dbg.signal_locs.get(&alias_sid).cloned()
                        {
                            dbg.signal_locs.insert(target_sid, loc);
                        }
                        if !dbg.signal_notes.contains_key(&target_sid)
                            && let Some(note) = dbg.signal_notes.get(&alias_sid).cloned()
                        {
                            dbg.signal_notes.insert(target_sid, note);
                        }
                        if !dbg.masked_case_patterns.contains_key(&target_sid)
                            && let Some(pats) = dbg.masked_case_patterns.get(&alias_sid).cloned()
                        {
                            dbg.masked_case_patterns.insert(target_sid, pats);
                        }
                    }
                    changed = true;
                }
            }
        }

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
    } else {
        drop(sig_map);
    }

    changed |= fold_output_port_aliases(m, debug.as_deref_mut());
    changed
}

/// Folds `assign out_port = _temp_wire;` when `out_port` is a `PortOutput` with no other drivers
/// and `_temp_wire` is a synthetic combinational `Wire` read nowhere else, writing directly to
/// `out_port` in `assigns` / `comb_blocks`.
fn fold_output_port_aliases(m: &mut IrModule, mut debug: Option<&mut IrModuleDebug>) -> bool {
    if !matches!(m.implementation, Implementation::Rtl) {
        return false;
    }
    let sig_map: HashMap<SignalId, &crate::IrSignal> =
        m.signals.iter().map(|s| (s.id, s)).collect();

    // Signals referenced as ports/interfaces/instances/properties/memory/seq-clocks/seq-LHS.
    let mut ext_refs: HashSet<SignalId> = HashSet::new();
    for p in &m.properties {
        ext_refs.extend([p.predicate, p.clock]);
        ext_refs.extend(p.reset);
    }
    for intf in &m.interfaces {
        for f in &intf.fields {
            ext_refs.insert(f.signal);
        }
    }
    for inst in &m.instances {
        for (_, sid) in &inst.connections {
            ext_refs.insert(*sid);
        }
    }
    if let Implementation::Memory {
        clock,
        enable,
        read_clock,
        read_enable,
        ..
    } = &m.implementation
    {
        ext_refs.insert(*clock);
        ext_refs.extend(*enable);
        ext_refs.extend(*read_clock);
        ext_refs.extend(*read_enable);
    }

    // Count all writes and reads across the module.
    let mut assign_writes: HashMap<SignalId, usize> = HashMap::new();
    let mut comb_writes: HashSet<SignalId> = HashSet::new();
    let mut seq_writes: HashSet<SignalId> = HashSet::new();
    let mut read_counts: HashMap<SignalId, usize> = HashMap::new();
    let mut reads_buf = Vec::new();

    for assign in &m.assigns {
        *assign_writes.entry(assign.lhs.signal()).or_insert(0) += 1;
        reads_buf.clear();
        collect_expr_signals(&assign.rhs, &mut reads_buf);
        for &r in &reads_buf {
            *read_counts.entry(r).or_insert(0) += 1;
        }
    }
    for block in &m.comb_blocks {
        collect_stmt_lhs_signals(&block.stmts, &mut comb_writes);
        collect_stmt_rhs_signals(&block.stmts, &mut read_counts);
    }
    for block in &m.seq_blocks {
        ext_refs.insert(block.clock);
        collect_stmt_lhs_signals(&block.stmts, &mut seq_writes);
        collect_stmt_rhs_signals(&block.stmts, &mut read_counts);
        if let Some(reset) = &block.reset {
            ext_refs.insert(reset.signal);
            collect_stmt_lhs_signals(&reset.stmts, &mut seq_writes);
            collect_stmt_rhs_signals(&reset.stmts, &mut read_counts);
        }
    }

    let mut inst_or_prop_refs: HashSet<SignalId> = HashSet::new();
    for p in &m.properties {
        inst_or_prop_refs.extend([p.predicate, p.clock]);
        inst_or_prop_refs.extend(p.reset);
    }
    for inst in &m.instances {
        for &(_, s) in &inst.connections {
            inst_or_prop_refs.insert(s);
        }
    }

    // Identify candidates: `assign port_out = Signal(syn_wire)`.
    let mut wire_to_port: HashMap<SignalId, SignalId> = HashMap::new();
    let mut drop_assign_indices: HashSet<usize> = HashSet::new();
    let mut claimed_ports: HashSet<SignalId> = HashSet::new();

    for (idx, assign) in m.assigns.iter().enumerate() {
        let LValue::Whole { signal: port_sid } = assign.lhs else {
            continue;
        };
        let Expr::Signal { id: wire_sid, width } = assign.rhs else {
            continue;
        };
        if port_sid == wire_sid || wire_to_port.contains_key(&wire_sid) || claimed_ports.contains(&port_sid) {
            continue;
        }
        let (Some(&port_sig), Some(&wire_sig)) = (sig_map.get(&port_sid), sig_map.get(&wire_sid)) else {
            continue;
        };
        if port_sig.kind != SignalKind::PortOutput
            || wire_sig.kind != SignalKind::Wire
            || port_sig.width == 0
            || port_sig.width != width
            || wire_sig.width != width
            || matches!(port_sig.hw_type, HwType::Clock)
            || matches!(wire_sig.hw_type, HwType::Clock)
            || !is_synthetic_signal(wire_sid, &wire_sig.name, debug.as_deref())
        {
            continue;
        }
        // `port_sid` must only be driven by this single assign and not connected to instances/etc.
        // (`interfaces` on `port_sid` is fine because `port_sid` is a module port).
        let port_driven_elsewhere = assign_writes.get(&port_sid).copied().unwrap_or(0) != 1
            || comb_writes.contains(&port_sid)
            || seq_writes.contains(&port_sid)
            || inst_or_prop_refs.contains(&port_sid);
        let wire_safe = !ext_refs.contains(&wire_sid)
            && !seq_writes.contains(&wire_sid)
            && (assign_writes.contains_key(&wire_sid) || comb_writes.contains(&wire_sid))
            && read_counts.get(&wire_sid).copied().unwrap_or(0) == 1
            && read_counts.get(&port_sid).copied().unwrap_or(0) == 0;
        if port_driven_elsewhere || !wire_safe {
            continue;
        }
        wire_to_port.insert(wire_sid, port_sid);
        claimed_ports.insert(port_sid);
        drop_assign_indices.insert(idx);
    }
    drop(sig_map);

    if wire_to_port.is_empty() {
        return false;
    }

    if let Some(dbg) = debug.as_deref_mut() {
        for (&wire_sid, &port_sid) in &wire_to_port {
            if !dbg.signal_notes.contains_key(&port_sid)
                && let Some(note) = dbg.signal_notes.get(&wire_sid).cloned()
            {
                dbg.signal_notes.insert(port_sid, note);
            }
            if let Some(pats) = dbg.masked_case_patterns.remove(&wire_sid) {
                dbg.masked_case_patterns.insert(port_sid, pats);
            }
            if !dbg.assign_locs.contains_key(&port_sid)
                && let Some(loc) = dbg.assign_locs.remove(&wire_sid)
            {
                dbg.assign_locs.insert(port_sid, loc);
            }
        }
    }

    let mut new_assigns = Vec::with_capacity(m.assigns.len() - drop_assign_indices.len());
    for (idx, mut assign) in std::mem::take(&mut m.assigns).into_iter().enumerate() {
        if drop_assign_indices.contains(&idx) {
            continue;
        }
        if let Some(&port_sid) = wire_to_port.get(&assign.lhs.signal()) {
            rewrite_lvalue_signal(&mut assign.lhs, port_sid);
        }
        new_assigns.push(assign);
    }
    m.assigns = new_assigns;

    for block in &mut m.comb_blocks {
        rewrite_stmt_lhs_signals(&mut block.stmts, &wire_to_port);
    }
    true
}

fn rewrite_lvalue_signal(lhs: &mut LValue, new_sig: SignalId) {
    match lhs {
        LValue::Whole { signal } | LValue::Slice { signal, .. } => *signal = new_sig,
    }
}

fn rewrite_stmt_lhs_signals(stmts: &mut [Stmt], map: &HashMap<SignalId, SignalId>) {
    let mut stack: Vec<&mut [Stmt]> = vec![stmts];
    while let Some(slice) = stack.pop() {
        for stmt in slice {
            match stmt {
                Stmt::Assign { lhs, .. } => {
                    if let Some(&new_sig) = map.get(&lhs.signal()) {
                        rewrite_lvalue_signal(lhs, new_sig);
                    }
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    stack.push(else_stmts.as_mut_slice());
                    stack.push(then_stmts.as_mut_slice());
                }
                Stmt::Case { items, default, .. } => {
                    stack.push(default.as_mut_slice());
                    for item in items.iter_mut().rev() {
                        stack.push(item.stmts.as_mut_slice());
                    }
                }
            }
        }
    }
}

fn collect_stmt_rhs_signals(stmts: &[Stmt], counts: &mut HashMap<SignalId, usize>) {
    let mut buf = Vec::new();
    let mut stack = vec![stmts];
    while let Some(slice) = stack.pop() {
        for stmt in slice {
            match stmt {
                Stmt::Assign { rhs, .. } => {
                    buf.clear();
                    collect_expr_signals(rhs, &mut buf);
                    for &r in &buf {
                        *counts.entry(r).or_insert(0) += 1;
                    }
                }
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    buf.clear();
                    collect_expr_signals(cond, &mut buf);
                    for &r in &buf {
                        *counts.entry(r).or_insert(0) += 1;
                    }
                    stack.push(else_stmts.as_slice());
                    stack.push(then_stmts.as_slice());
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    buf.clear();
                    collect_expr_signals(scrutinee, &mut buf);
                    for &r in &buf {
                        *counts.entry(r).or_insert(0) += 1;
                    }
                    stack.push(default.as_slice());
                    for item in items.iter().rev() {
                        stack.push(item.stmts.as_slice());
                    }
                }
            }
        }
    }
}

fn substitute_stmts(stmts: &mut [Stmt], map: &HashMap<SignalId, Expr>) -> bool {
    let mut changed = false;
    let mut stack: Vec<&mut [Stmt]> = vec![stmts];
    while let Some(slice) = stack.pop() {
        for stmt in slice {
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
                    stack.push(else_stmts.as_mut_slice());
                    stack.push(then_stmts.as_mut_slice());
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    changed |= substitute_expr(scrutinee, map);
                    stack.push(default.as_mut_slice());
                    for item in items.iter_mut().rev() {
                        stack.push(item.stmts.as_mut_slice());
                    }
                }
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
    let mut stack = vec![stmts];
    while let Some(slice) = stack.pop() {
        for stmt in slice {
            match stmt {
                Stmt::Assign { lhs, .. } => {
                    out.insert(lhs.signal());
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    stack.push(else_stmts.as_slice());
                    stack.push(then_stmts.as_slice());
                }
                Stmt::Case { items, default, .. } => {
                    stack.push(default.as_slice());
                    for item in items.iter().rev() {
                        stack.push(item.stmts.as_slice());
                    }
                }
            }
        }
    }
}

fn collect_stmt_all_signals(stmts: &[Stmt], out: &mut HashSet<SignalId>) {
    let mut rhs_buf = Vec::new();
    let mut stack = vec![stmts];
    while let Some(slice) = stack.pop() {
        for stmt in slice {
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
                    stack.push(else_stmts.as_slice());
                    stack.push(then_stmts.as_slice());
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
                    stack.push(default.as_slice());
                    for item in items.iter().rev() {
                        stack.push(item.stmts.as_slice());
                    }
                }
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
