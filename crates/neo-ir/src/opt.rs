use std::collections::{HashMap, HashSet};

use crate::types::{
    BinaryOp, BitConst, Expr, HwType, IrAssign, IrDesign, IrModule, LValue, SignalId, SignalKind,
    Stmt, UnaryOp,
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

fn fold_expr(expr: &mut Expr) -> bool {
    let mut changed = false;
    match expr {
        Expr::Const(_) | Expr::Signal { .. } => return false,
        Expr::Unary { operand, .. }
        | Expr::Slice { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => {
            changed |= fold_expr(operand);
        }
        Expr::Binary { lhs, rhs, .. } => {
            changed |= fold_expr(lhs);
            changed |= fold_expr(rhs);
        }
        Expr::Concat { parts, .. } => {
            for p in parts {
                changed |= fold_expr(p);
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            changed |= fold_expr(cond);
            changed |= fold_expr(then_val);
            changed |= fold_expr(else_val);
        }
        Expr::Select {
            index, elements, ..
        } => {
            changed |= fold_expr(index);
            for el in elements {
                changed |= fold_expr(el);
            }
        }
    }

    let replacement: Option<Expr> = match expr {
        Expr::Unary { op, operand, width } => {
            if let Expr::Const(c) = operand.as_ref()
                && c.bits.len() == c.width as usize
                && c.bits.bytes().all(|b| b == b'0' || b == b'1')
            {
                let folded = match op {
                    UnaryOp::BitNot => {
                        let bits: String = c
                            .bits
                            .bytes()
                            .map(|b| if b == b'0' { '1' } else { '0' })
                            .collect();
                        BitConst {
                            width: *width,
                            bits,
                        }
                    }
                    UnaryOp::LogNot => {
                        BitConst::from_u64(u64::from(c.bits.bytes().all(|b| b == b'0')), 1)
                    }
                    UnaryOp::RedAnd => {
                        BitConst::from_u64(u64::from(c.bits.bytes().all(|b| b == b'1')), 1)
                    }
                    UnaryOp::RedOr => {
                        BitConst::from_u64(u64::from(c.bits.bytes().any(|b| b == b'1')), 1)
                    }
                    UnaryOp::RedXor => {
                        let ones = c.bits.bytes().filter(|&b| b == b'1').count();
                        BitConst::from_u64((ones & 1) as u64, 1)
                    }
                };
                Some(Expr::Const(folded))
            } else {
                None
            }
        }
        Expr::Binary {
            op,
            lhs,
            rhs,
            width,
        } => {
            if let (Expr::Const(lc), Expr::Const(rc)) = (lhs.as_ref(), rhs.as_ref())
                && let (Some(a), Some(b)) = (lc.as_u128(), rc.as_u128())
                && lc.width <= 128
                && rc.width <= 128
                && *width <= 128
            {
                let lw = lc.width;
                let res: Option<(u128, u32)> = match op {
                    BinaryOp::BitAnd => Some((mask_u128(a & b, *width), *width)),
                    BinaryOp::BitOr => Some((mask_u128(a | b, *width), *width)),
                    BinaryOp::BitXor => Some((mask_u128(a ^ b, *width), *width)),
                    BinaryOp::Add => Some((mask_u128(a.wrapping_add(b), *width), *width)),
                    BinaryOp::Sub => Some((mask_u128(a.wrapping_sub(b), *width), *width)),
                    BinaryOp::Mul => Some((mask_u128(a.wrapping_mul(b), *width), *width)),
                    BinaryOp::Div if b != 0 => Some((mask_u128(a / b, *width), *width)),
                    BinaryOp::Rem if b != 0 => Some((mask_u128(a % b, *width), *width)),
                    BinaryOp::Shl => {
                        let v = if b >= u128::from(*width) {
                            0
                        } else {
                            mask_u128(a << (b as u32), *width)
                        };
                        Some((v, *width))
                    }
                    BinaryOp::LShr => {
                        let v = if b >= u128::from(lw) {
                            0
                        } else {
                            mask_u128(a >> (b as u32), *width)
                        };
                        Some((v, *width))
                    }
                    BinaryOp::AShr => {
                        let sa = sign_extend_i128(a, lw);
                        let v = if b >= u128::from(lw) {
                            if sa < 0 { mask_u128(u128::MAX, *width) } else { 0 }
                        } else {
                            mask_u128((sa >> (b as u32)) as u128, *width)
                        };
                        Some((v, *width))
                    }
                    BinaryOp::Eq => Some((u128::from(a == b), 1)),
                    BinaryOp::Neq => Some((u128::from(a != b), 1)),
                    BinaryOp::ULt => Some((u128::from(a < b), 1)),
                    BinaryOp::ULte => Some((u128::from(a <= b), 1)),
                    BinaryOp::UGt => Some((u128::from(a > b), 1)),
                    BinaryOp::UGte => Some((u128::from(a >= b), 1)),
                    BinaryOp::SLt => {
                        Some((u128::from(sign_extend_i128(a, lw) < sign_extend_i128(b, lw)), 1))
                    }
                    BinaryOp::SLte => Some((
                        u128::from(sign_extend_i128(a, lw) <= sign_extend_i128(b, lw)),
                        1,
                    )),
                    BinaryOp::SGt => {
                        Some((u128::from(sign_extend_i128(a, lw) > sign_extend_i128(b, lw)), 1))
                    }
                    BinaryOp::SGte => Some((
                        u128::from(sign_extend_i128(a, lw) >= sign_extend_i128(b, lw)),
                        1,
                    )),
                    BinaryOp::Div | BinaryOp::Rem => None,
                };
                res.map(|(v, w)| Expr::Const(BitConst::from_u128(v, w)))
            } else {
                None
            }
        }
        Expr::Slice { operand, hi, lo } => {
            let ow = operand.width();
            if *lo == 0 && ow > 0 && *hi + 1 == ow {
                Some((**operand).clone())
            } else if let Expr::Const(c) = operand.as_ref()
                && ow > 0
                && *lo <= *hi
                && *hi < ow
                && c.bits.len() == ow as usize
            {
                let start = (ow - 1 - *hi) as usize;
                let end = (ow - *lo) as usize;
                Some(Expr::Const(BitConst {
                    width: *hi - *lo + 1,
                    bits: c.bits[start..end].to_string(),
                }))
            } else if let Expr::Slice {
                operand: inner,
                lo: inner_lo,
                ..
            } = operand.as_ref()
                && *lo <= *hi
                && *hi < ow
            {
                Some(Expr::Slice {
                    operand: inner.clone(),
                    hi: inner_lo + *hi,
                    lo: inner_lo + *lo,
                })
            } else if let Expr::Concat { parts, .. } = operand.as_ref()
                && ow > 0
                && *lo <= *hi
                && *hi < ow
            {
                let req_lo = *lo;
                let req_hi_excl = *hi + 1;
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
                            sub_parts.push(p.clone());
                        } else {
                            sub_parts.push(Expr::Slice {
                                operand: Box::new(p.clone()),
                                hi: rel_hi,
                                lo: rel_lo,
                            });
                        }
                    }
                }
                match sub_parts.len() {
                    0 => None,
                    1 => sub_parts.pop(),
                    _ => Some(Expr::Concat {
                        parts: sub_parts,
                        width: *hi - *lo + 1,
                    }),
                }
            } else if let Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } = operand.as_ref()
                && *lo <= *hi
                && *hi < ow
            {
                Some(Expr::Mux {
                    cond: cond.clone(),
                    then_val: Box::new(Expr::Slice {
                        operand: then_val.clone(),
                        hi: *hi,
                        lo: *lo,
                    }),
                    else_val: Box::new(Expr::Slice {
                        operand: else_val.clone(),
                        hi: *hi,
                        lo: *lo,
                    }),
                    width: *hi - *lo + 1,
                })
            } else {
                None
            }
        }
        Expr::ZeroExtend { operand, width } => {
            let ow = operand.width();
            if *width == ow {
                Some((**operand).clone())
            } else if let Expr::Const(c) = operand.as_ref()
                && *width > ow
                && c.bits.len() == ow as usize
            {
                let mut bits = "0".repeat((*width - ow) as usize);
                bits.push_str(&c.bits);
                Some(Expr::Const(BitConst {
                    width: *width,
                    bits,
                }))
            } else {
                None
            }
        }
        Expr::SignExtend { operand, width } => {
            let ow = operand.width();
            if *width == ow {
                Some((**operand).clone())
            } else if let Expr::Const(c) = operand.as_ref()
                && *width > ow
                && c.bits.len() == ow as usize
            {
                let sign = c.bits.chars().next().unwrap_or('0');
                let mut bits: String = std::iter::repeat_n(sign, (*width - ow) as usize).collect();
                bits.push_str(&c.bits);
                Some(Expr::Const(BitConst {
                    width: *width,
                    bits,
                }))
            } else {
                None
            }
        }
        Expr::Repeat {
            operand,
            count,
            width,
        } => {
            if *count == 1 {
                Some((**operand).clone())
            } else if let Expr::Const(c) = operand.as_ref()
                && *width <= 1024
                && c.bits.len() == c.width as usize
            {
                Some(Expr::Const(BitConst {
                    width: *width,
                    bits: c.bits.repeat(*count as usize),
                }))
            } else {
                None
            }
        }
        Expr::Concat { parts, width } => {
            let mut merged: Vec<Expr> = Vec::with_capacity(parts.len());
            let mut did_merge = false;
            for p in parts.drain(..) {
                if let (Some(Expr::Const(prev)), Expr::Const(cur)) = (merged.last_mut(), &p)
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
                Some(merged.pop().unwrap())
            } else {
                *parts = merged;
                if did_merge {
                    changed = true;
                }
                let _ = width;
                None
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            if let Expr::Const(c) = cond.as_ref()
                && let Some(v) = c.as_u128()
            {
                Some(if v != 0 {
                    (**then_val).clone()
                } else {
                    (**else_val).clone()
                })
            } else {
                None
            }
        }
        Expr::Select {
            index,
            elements,
            default_zero,
            width,
        } => {
            if let Expr::Const(c) = index.as_ref()
                && let Some(idx) = c.as_u128()
            {
                if let Some(elem) = elements.get(idx as usize) {
                    Some(elem.clone())
                } else if *default_zero {
                    Some(Expr::Const(BitConst::zero(*width)))
                } else {
                    elements.last().cloned()
                }
            } else {
                None
            }
        }
        Expr::Const(_) | Expr::Signal { .. } => None,
    };

    if let Some(mut rep) = replacement {
        fold_expr(&mut rep);
        *expr = rep;
        changed = true;
    }
    changed
}

fn copy_propagate_module(m: &mut IrModule) -> bool {
    let sig_map: HashMap<SignalId, &crate::IrSignal> =
        m.signals.iter().map(|s| (s.id, s)).collect();

    // Exclude any signal referenced by ports, interfaces, instance connections, procedural LHS, or seq clocks.
    let mut pinned: HashSet<SignalId> = HashSet::new();
    for p in &m.properties {
        pinned.extend([p.predicate, p.clock]);
        pinned.extend(p.reset);
    }
    for p in &m.ports {
        pinned.insert(p.signal);
    }
    for intf in &m.interfaces {
        for f in &intf.fields {
            pinned.insert(f.signal);
        }
    }
    for inst in &m.instances {
        for (_, sid) in &inst.connections {
            pinned.insert(*sid);
        }
    }
    for block in &m.comb_blocks {
        collect_stmt_lhs_signals(&block.stmts, &mut pinned);
    }
    for block in &m.seq_blocks {
        pinned.insert(block.clock);
        collect_stmt_lhs_signals(&block.stmts, &mut pinned);
        if let Some(reset) = &block.reset {
            pinned.insert(reset.signal);
            collect_stmt_lhs_signals(&reset.stmts, &mut pinned);
        }
    }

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

fn substitute_expr(expr: &mut Expr, map: &HashMap<SignalId, Expr>) -> bool {
    match expr {
        Expr::Signal { id, .. } => {
            if let Some(rep) = map.get(id) {
                *expr = rep.clone();
                return true;
            }
            false
        }
        Expr::Const(_) => false,
        Expr::Unary { operand, .. }
        | Expr::Slice { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => substitute_expr(operand, map),
        Expr::Binary { lhs, rhs, .. } => {
            let a = substitute_expr(lhs, map);
            let b = substitute_expr(rhs, map);
            a || b
        }
        Expr::Concat { parts, .. } => {
            let mut c = false;
            for p in parts {
                c |= substitute_expr(p, map);
            }
            c
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            let a = substitute_expr(cond, map);
            let b = substitute_expr(then_val, map);
            let c = substitute_expr(else_val, map);
            a || b || c
        }
        Expr::Select {
            index, elements, ..
        } => {
            let mut c = substitute_expr(index, map);
            for el in elements {
                c |= substitute_expr(el, map);
            }
            c
        }
    }
}

fn eliminate_dead_wires_module(m: &mut IrModule) -> bool {
    let mut live: HashSet<SignalId> = HashSet::new();
    for p in &m.properties {
        live.extend([p.predicate, p.clock]);
        live.extend(p.reset);
    }
    for p in &m.ports {
        live.insert(p.signal);
    }
    for intf in &m.interfaces {
        for f in &intf.fields {
            live.insert(f.signal);
        }
    }
    for inst in &m.instances {
        for (_, sid) in &inst.connections {
            live.insert(*sid);
        }
    }
    for s in &m.signals {
        if s.kind != SignalKind::Wire {
            live.insert(s.id);
        }
    }
    for block in &m.comb_blocks {
        collect_stmt_all_signals(&block.stmts, &mut live);
    }
    for block in &m.seq_blocks {
        live.insert(block.clock);
        collect_stmt_all_signals(&block.stmts, &mut live);
        if let Some(reset) = &block.reset {
            live.insert(reset.signal);
            collect_stmt_all_signals(&reset.stmts, &mut live);
        }
    }

    // Fixed-point backward liveness over continuous assigns.
    let mut assign_reads: Vec<Vec<SignalId>> = Vec::with_capacity(m.assigns.len());
    for assign in &m.assigns {
        let mut r = Vec::new();
        collect_expr_signals(&assign.rhs, &mut r);
        assign_reads.push(r);
    }
    loop {
        let mut added = false;
        for (idx, assign) in m.assigns.iter().enumerate() {
            if live.contains(&assign.lhs.signal()) {
                for &r in &assign_reads[idx] {
                    if live.insert(r) {
                        added = true;
                    }
                }
            }
        }
        if !added {
            break;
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
