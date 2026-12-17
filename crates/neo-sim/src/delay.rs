//! Expose fixed element shifts to the register-level pipeline analysis.
//! Run only on the fast model. Traces retain the original packed array.

use std::collections::HashSet;

use neo_ir::{BitConst, ClockEdge, Expr, HwType, LValue, SignalId, SignalKind, Stmt};

use crate::analysis::{collect_expr_sigs, collect_stmt_sig_io};
use crate::flatten::{FlatDesign, FlatSigId, FlatTiming};

pub(crate) fn split_dynamic_delays(flat: &mut FlatDesign) {
    let mut names: HashSet<_> = flat.signals.iter().map(|s| s.name.clone()).collect();
    for index in 0..flat.signals.len() {
        let sig = &flat.signals[index];
        let HwType::Array { element, length } = &sig.hw_type else {
            continue;
        };
        let width = element.width();
        if sig.kind != SignalKind::Reg
            || !matches!(sig.timing, Some(FlatTiming::Dynamic { .. }))
            || *length < 2
            || width == 0
            || width.checked_mul(*length) != Some(sig.width)
        {
            continue;
        }
        let Some(delay) = recognize(flat, sig.id, width, *length) else {
            continue;
        };

        // Reuse the original ID for the last element. All of its readers were
        // proven to be exact last-element projections.
        let length = *length;
        let mut stage = sig.clone();
        stage.width = width;
        stage.hw_type = *element.clone();
        flat.signals[index] = stage.clone();
        let mut ids = Vec::new();
        for i in 1..length {
            let mut reg = stage.clone();
            reg.id = FlatSigId(flat.signals.len() as u32);
            reg.name = format!("{}_delay_{i}", stage.name);
            while !names.insert(reg.name.clone()) {
                reg.name.push('_');
            }
            ids.push(SignalId(reg.id.0));
            flat.signals.push(reg);
        }
        ids.push(SignalId(index as u32));
        let block = &mut flat.seq_blocks[delay.block];
        for (i, stmt) in delay.moves.into_iter().enumerate() {
            let Stmt::Assign { lhs, rhs } = &mut block.stmts[stmt] else {
                unreachable!()
            };
            *lhs = LValue::Whole { signal: ids[i] };
            if i > 0 {
                *rhs = Expr::Signal {
                    id: ids[i - 1],
                    width,
                };
            }
        }
        if let Some((pos, bits)) = delay.reset {
            let reset = block.reset.as_mut().unwrap();
            // Constants are MSB first, while element zero is the low word.
            reset.stmts.splice(
                pos..=pos,
                ids.iter().rev().enumerate().map(|(i, &signal)| {
                    let start = i * width as usize;
                    Stmt::Assign {
                        lhs: LValue::Whole { signal },
                        rhs: Expr::Const(BitConst {
                            width,
                            bits: bits[start..start + width as usize].to_owned(),
                        }),
                    }
                }),
            );
        }
        for i in delay.outputs {
            flat.assigns[i].rhs = Expr::Signal {
                id: SignalId(index as u32),
                width,
            };
        }
    }
}

struct Delay {
    block: usize,
    moves: Vec<usize>,
    reset: Option<(usize, String)>,
    outputs: Vec<usize>,
}

fn recognize(flat: &FlatDesign, id: FlatSigId, width: u32, length: u32) -> Option<Delay> {
    let total = flat.signal(id).width;
    let is_element = |expr: &Expr, start: u32| {
        matches!(expr, Expr::Slice { operand, lo, hi } if *lo == start && *hi == start + width - 1
            && matches!(**operand, Expr::Signal { id: s, .. } if s.0 == id.0))
    };
    let reads = |expr: &Expr| {
        let mut signals = HashSet::new();
        collect_expr_sigs(expr, &mut signals);
        signals.contains(&id)
    };
    let touches = |stmts: &[Stmt]| {
        let (mut writes, mut reads) = (HashSet::new(), HashSet::new());
        collect_stmt_sig_io(stmts, &mut writes, &mut reads);
        writes.contains(&id) || reads.contains(&id)
    };
    if flat.ports.iter().any(|p| p.signal == id)
        || flat.memories.iter().any(|m| {
            [m.raddr, m.rdata, m.waddr, m.wdata, m.wmask].contains(&id)
                || m.enable == Some(id)
                || m.read_enable == Some(id)
        })
        || flat.assertions.iter().any(|a| a.predicate == id)
        || flat.comb_blocks.iter().any(|b| touches(&b.stmts))
    {
        return None;
    }
    let mut outputs = Vec::new();
    for (i, assign) in flat.assigns.iter().enumerate() {
        if assign.lhs.signal().0 == id.0 {
            return None;
        }
        if is_element(&assign.rhs, total - width) {
            outputs.push(i);
        } else if reads(&assign.rhs) {
            return None;
        }
    }
    if outputs.is_empty() {
        return None;
    }

    let mut writer = None;
    let mut moves = Vec::new();
    let mut reset = None;
    for (b, block) in flat.seq_blocks.iter().enumerate() {
        for (i, stmt) in block.stmts.iter().enumerate() {
            if !touches(std::slice::from_ref(stmt)) {
                continue;
            }
            let Stmt::Assign {
                lhs:
                    LValue::Slice {
                        signal,
                        lo,
                        width: w,
                    },
                rhs,
            } = stmt
            else {
                return None;
            };
            if signal.0 != id.0
                || *w != width
                || moves.len() >= length as usize
                || *lo != moves.len() as u32 * width
                || block.edge != ClockEdge::Posedge
                || *writer.get_or_insert(b) != b
            {
                return None;
            }
            if *lo == 0 {
                if reads(rhs) {
                    return None;
                }
            } else if !is_element(rhs, lo - width) {
                return None;
            }
            moves.push(i);
        }
        if let Some(rst) = &block.reset {
            for (i, stmt) in rst.stmts.iter().enumerate() {
                if !touches(std::slice::from_ref(stmt)) {
                    continue;
                }
                let Stmt::Assign {
                    lhs: LValue::Whole { signal },
                    rhs: Expr::Const(c),
                } = stmt
                else {
                    return None;
                };
                if signal.0 != id.0
                    || writer != Some(b)
                    || reset.is_some()
                    || c.bits.len() != total as usize
                    || !c.bits.is_ascii()
                {
                    return None;
                }
                reset = Some((i, c.bits.clone()));
            }
        }
    }
    (moves.len() == length as usize).then_some(Delay {
        block: writer?,
        moves,
        reset,
        outputs,
    })
}
