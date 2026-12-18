//! Expose fixed element shifts to the register-level pipeline analysis.
//! Run only on the fast model. Traces retain the original packed array.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use neo_ir::{BitConst, ClockEdge, Expr, HwType, LValue, SignalId, SignalKind, Stmt};

use crate::analysis::{visit_expr_sigs, visit_stmt_sig_io};
use crate::flatten::{FlatDesign, FlatSigId, FlatTiming};

pub(crate) fn split_dynamic_delays(flat: &mut FlatDesign) {
    let orig_sig_len = flat.signals.len();
    let mut candidates: Vec<(usize, FlatSigId, u32, u32)> = Vec::new();
    for index in 0..orig_sig_len {
        let sig = &flat.signals[index];
        let HwType::Array { element, length } = &sig.hw_type else {
            continue;
        };
        let width = element.width();
        if sig.kind == SignalKind::Reg
            && matches!(sig.timing, Some(FlatTiming::Dynamic { .. }))
            && *length >= 2
            && width > 0
            && width.checked_mul(*length) == Some(sig.width)
        {
            candidates.push((index, sig.id, width, *length));
        }
    }
    if candidates.is_empty() {
        return;
    }

    let candidate_set: HashSet<FlatSigId> = candidates.iter().map(|&(_, id, _, _)| id).collect();
    let idx = DelayScanIndex::build(flat, &candidate_set);

    let recognized: Vec<(usize, FlatSigId, u32, u32, Delay)> = candidates
        .into_iter()
        .filter_map(|(index, id, width, length)| {
            recognize(flat, &idx, id, width, length).map(|d| (index, id, width, length, d))
        })
        .collect();
    if recognized.is_empty() {
        return;
    }

    let mut names: HashSet<_> = flat.signals.iter().map(|s| s.name.clone()).collect();
    let mut deferred_reset_splices: Vec<(usize, usize, Vec<Stmt>)> = Vec::new();

    for (index, _id, width, length, delay) in recognized {
        // Reuse the original ID for the last element. All of its readers were
        // proven to be exact last-element projections.
        let mut stage = flat.signals[index].clone();
        let element = match &stage.hw_type {
            HwType::Array { element, .. } => element.as_ref().clone(),
            _ => unreachable!(),
        };
        stage.width = width;
        stage.hw_type = element;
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
            // Constants are MSB first, while element zero is the low word.
            let new_stmts: Vec<Stmt> = ids
                .iter()
                .rev()
                .enumerate()
                .map(|(i, &signal)| {
                    let start = i * width as usize;
                    Stmt::Assign {
                        lhs: LValue::Whole { signal },
                        rhs: Expr::Const(BitConst {
                            width,
                            bits: bits[start..start + width as usize].to_owned(),
                        }),
                    }
                })
                .collect();
            deferred_reset_splices.push((delay.block, pos, new_stmts));
        }
        for i in delay.outputs {
            flat.assigns[i].rhs = Expr::Signal {
                id: SignalId(index as u32),
                width,
            };
        }
    }

    deferred_reset_splices.sort_by_key(|&(b, pos, _)| (b, Reverse(pos)));
    for (b, pos, new_stmts) in deferred_reset_splices {
        if let Some(reset) = &mut flat.seq_blocks[b].reset {
            reset.stmts.splice(pos..=pos, new_stmts);
        }
    }
}

struct DelayScanIndex {
    blocked: HashSet<FlatSigId>,
    assign_readers: HashMap<FlatSigId, Vec<usize>>,
    seq_touchers: HashMap<FlatSigId, Vec<(usize, usize)>>,
    rst_touchers: HashMap<FlatSigId, Vec<(usize, usize)>>,
}

impl DelayScanIndex {
    fn build(flat: &FlatDesign, candidates: &HashSet<FlatSigId>) -> Self {
        let mut blocked = HashSet::new();
        for p in &flat.ports {
            blocked.insert(p.signal);
        }
        for m in &flat.memories {
            blocked.extend([m.raddr, m.rdata, m.waddr, m.wdata, m.wmask]);
            blocked.extend(m.enable);
            blocked.extend(m.read_enable);
        }
        for a in &flat.assertions {
            blocked.insert(a.predicate);
        }
        for inst in &flat.submodule_insts {
            blocked.extend(inst.reset_sig);
            blocked.extend(inst.comb_out_input_sigs.iter().copied());
            blocked.extend(inst.edge_input_sigs.iter().copied());
            blocked.extend(inst.state_out_sigs.iter().flatten().copied());
            blocked.extend(inst.comb_out_sigs.iter().flatten().copied());
        }
        let mut ws = Vec::new();
        let mut rs = Vec::new();
        for cb in &flat.comb_blocks {
            ws.clear();
            rs.clear();
            visit_stmt_sig_io(
                &cb.stmts,
                &mut |s| ws.push(s),
                &mut |s| rs.push(s),
            );
            blocked.extend(ws.iter().copied());
            blocked.extend(rs.iter().copied());
        }

        let mut assign_readers: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        for (i, assign) in flat.assigns.iter().enumerate() {
            blocked.insert(FlatSigId(assign.lhs.signal().0));
            visit_expr_sigs(&assign.rhs, |s| {
                if candidates.contains(&s) {
                    let list = assign_readers.entry(s).or_default();
                    if list.last().copied() != Some(i) {
                        list.push(i);
                    }
                }
            });
        }

        let mut seq_touchers: HashMap<FlatSigId, Vec<(usize, usize)>> = HashMap::new();
        let mut rst_touchers: HashMap<FlatSigId, Vec<(usize, usize)>> = HashMap::new();
        let record_touched = |map: &mut HashMap<FlatSigId, Vec<(usize, usize)>>,
                              sigs: &[FlatSigId],
                              b: usize,
                              i: usize| {
            for &s in sigs {
                if candidates.contains(&s) {
                    let list = map.entry(s).or_default();
                    if list.last().copied() != Some((b, i)) {
                        list.push((b, i));
                    }
                }
            }
        };
        for (b, block) in flat.seq_blocks.iter().enumerate() {
            for (i, stmt) in block.stmts.iter().enumerate() {
                ws.clear();
                rs.clear();
                visit_stmt_sig_io(
                    std::slice::from_ref(stmt),
                    &mut |s| ws.push(s),
                    &mut |s| rs.push(s),
                );
                record_touched(&mut seq_touchers, &ws, b, i);
                record_touched(&mut seq_touchers, &rs, b, i);
            }
            if let Some(rst) = &block.reset {
                for (i, stmt) in rst.stmts.iter().enumerate() {
                    ws.clear();
                    rs.clear();
                    visit_stmt_sig_io(
                        std::slice::from_ref(stmt),
                        &mut |s| ws.push(s),
                        &mut |s| rs.push(s),
                    );
                    record_touched(&mut rst_touchers, &ws, b, i);
                    record_touched(&mut rst_touchers, &rs, b, i);
                }
            }
        }

        Self {
            blocked,
            assign_readers,
            seq_touchers,
            rst_touchers,
        }
    }
}

struct Delay {
    block: usize,
    moves: Vec<usize>,
    reset: Option<(usize, String)>,
    outputs: Vec<usize>,
}

fn recognize(
    flat: &FlatDesign,
    idx: &DelayScanIndex,
    id: FlatSigId,
    width: u32,
    length: u32,
) -> Option<Delay> {
    if idx.blocked.contains(&id) {
        return None;
    }
    let total = flat.signal(id).width;
    let is_element = |expr: &Expr, start: u32| {
        matches!(expr, Expr::Slice { operand, lo, hi } if *lo == start && *hi == start + width - 1
            && matches!(**operand, Expr::Signal { id: s, .. } if s.0 == id.0))
    };

    let reader_indices = idx.assign_readers.get(&id)?;
    let mut outputs = Vec::with_capacity(reader_indices.len());
    for &i in reader_indices {
        if is_element(&flat.assigns[i].rhs, total - width) {
            outputs.push(i);
        } else {
            return None;
        }
    }
    if outputs.is_empty() {
        return None;
    }

    let mut writer = None;
    let mut moves = Vec::new();
    for &(b, i) in idx.seq_touchers.get(&id)? {
        let block = &flat.seq_blocks[b];
        let stmt = &block.stmts[i];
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
            let mut has_self = false;
            visit_expr_sigs(rhs, |s| {
                if s == id {
                    has_self = true;
                }
            });
            if has_self {
                return None;
            }
        } else if !is_element(rhs, lo - width) {
            return None;
        }
        moves.push(i);
    }

    let mut reset = None;
    if let Some(rst_list) = idx.rst_touchers.get(&id) {
        for &(b, i) in rst_list {
            let rst = flat.seq_blocks[b].reset.as_ref()?;
            let stmt = &rst.stmts[i];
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

    (moves.len() == length as usize).then_some(Delay {
        block: writer?,
        moves,
        reset,
        outputs,
    })
}
