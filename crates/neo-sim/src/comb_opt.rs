//! Sound combinational optimizations for `neo-sim`:
//! 1. **Sparse bitmask combinational loop re-rolling (5A):** Recognizes unrolled `0..N` bit
//!    assignments to output bitmasks (`dst[base+i] = mask[i] && inv && rest(i)`) and fuses
//!    all targets sharing the same `(mask, inv)` into a single `while (m) { i = ctz(m); ... }`
//!    sparse bit-scan loop, eliminating dead intermediate per-slot wires (`w_ready`, `w_available_*`).
//! 2. **Demand-driven guard sinking & dead-wire pruning (5B):** Sinks `pre_seq_comb_nodes`
//!    under 1-bit guards `G` whenever every consumer is guarded by `G` or the expression is
//!    provably `0` when `G == 0` (e.g. `w_dispatch`, `c_alu_valid`, `c_mul_valid`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use neo_ir::{BinaryOp, Expr, LValue, SignalKind, Stmt, UnaryOp};

use crate::analysis::{
    CombNode, collect_expr_sigs, collect_stmt_sig_io, visit_expr_sigs, visit_stmt_sig_io,
};
use crate::fast_hash::{FastMap, FastSet};
use crate::flatten::{FlatDesign, FlatSigId};
use crate::patterns::{match_priority_encode, match_select_onehot, match_strided_select};
use crate::seq_opt::{
    IndexedAction, IndexedExpr, IndexedGuard, IndexedStmt, OrMaskTerm, SeqMutTracker, WireDefs,
    action_safe_at_pos,
};

/// A slot-parameterized combinational expression over loop index `i` (`0 <= i < count`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CombIdxExpr {
    /// Loop-invariant expression.
    Invariant(Expr),
    /// The loop index `i` itself (with bit-width `width`).
    LoopIndex { width: u32 },
    /// Strided slice `sig[base_lo + i*stride .. +elem_w]`.
    StridedSlice {
        sig: FlatSigId,
        base_w: u32,
        base_lo: u32,
        stride: u32,
        elem_w: u32,
    },
    /// Strided `Select` reading `sig[base_lo + idx_expr(i)*stride .. +elem_w]`.
    DynamicSelect {
        sig: FlatSigId,
        base_w: u32,
        base_lo: u32,
        stride: u32,
        elem_w: u32,
        count: u32,
        default_zero: bool,
        exact_pow2: bool,
        index: Box<CombIdxExpr>,
    },
    Unary {
        op: UnaryOp,
        operand: Box<CombIdxExpr>,
        width: u32,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<CombIdxExpr>,
        rhs: Box<CombIdxExpr>,
        width: u32,
    },
}

impl CombIdxExpr {
    pub fn width(&self) -> u32 {
        match self {
            CombIdxExpr::Invariant(e) => e.width(),
            CombIdxExpr::LoopIndex { width }
            | CombIdxExpr::Unary { width, .. }
            | CombIdxExpr::Binary { width, .. } => *width,
            CombIdxExpr::StridedSlice { elem_w, .. }
            | CombIdxExpr::DynamicSelect { elem_w, .. } => *elem_w,
        }
    }
}

/// One target bitmask written inside a fused sparse combinational bit-scan loop.
#[derive(Debug, Clone)]
pub struct SparseCombTarget {
    pub dst_sig: FlatSigId,
    pub dst_base_lo: u32,
    /// Per-slot predicate evaluated inside the loop (excluding the shared `mask[i]` and `inv_guards`
    /// and excluding any `common_slot_guards` hoisted above all targets!).
    pub extra_conds: Vec<CombIdxExpr>,
}

/// A fused sparse combinational bit-scan loop replacing unrolled `0..count` bit assignments.
#[derive(Debug, Clone)]
pub struct SparseCombLoop {
    pub count: u32,
    pub mask_sig: FlatSigId,
    pub mask_w: u32,
    pub mask_lo: u32,
    /// Additional positive 1-bit-per-slot masks intersected with `mask_sig`.
    pub extra_pos_masks: Vec<(FlatSigId, u32, u32)>,
    /// Negated 1-bit-per-slot masks intersected via `& ~mask`.
    pub neg_masks: Vec<(FlatSigId, u32, u32)>,
    pub inv_guards: Vec<Expr>,
    /// Per-slot conjuncts shared by ALL targets in this loop (evaluated once per active bit!).
    pub common_slot_guards: Vec<CombIdxExpr>,
    pub targets: Vec<SparseCombTarget>,
    /// All signals read by this loop (`mask_sig`, `extra_pos_masks`, `neg_masks`, `inv_guards`, slot conds).
    pub reads: HashSet<FlatSigId>,
    /// All `CombNode`s absorbed into this loop (the target bit-assigns + any dead local wires).
    pub absorbed_nodes: HashSet<CombNode>,
    /// Topological index in `nodes` where the loop preserves RAW/WAR order.
    pub emit_at_index: usize,
}

/// Analyzes a combinational node list (`eval_state_comb` or `eval_comb`) and detects sparse
/// bitmask-gated `0..N` bit-assignment runs that can be fused into compact `while (m)` loops.
pub fn find_sparse_comb_loops(
    nodes: &[CombNode],
    external_live: &HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> Vec<SparseCombLoop> {
    // 1. Collect all single-bit slice assignments and whole-wire assignments among `nodes` so we
    //    can inline local temporaries like `w_ready[i]`, `w_available_i`, `w_memory_op_i`.
    let mut whole_defs: HashMap<FlatSigId, (usize, &Expr)> = HashMap::new();
    let mut bit_defs: HashMap<(FlatSigId, u32), (usize, &Expr)> = HashMap::new();
    let mut writer_counts: HashMap<FlatSigId, usize> = HashMap::new();
    let mut bit_writer_counts: HashMap<(FlatSigId, u32), usize> = HashMap::new();
    let mut non_bit_written_sigs: HashSet<FlatSigId> = HashSet::new();
    let mut multi_bit_slices: HashMap<FlatSigId, Vec<(u32, u32)>> = HashMap::new();
    let mut bit_assign_nodes: HashMap<FlatSigId, Vec<(u32, usize, CombNode, &Expr)>> =
        HashMap::new();
    let mut whole_read_sigs: HashSet<FlatSigId> = HashSet::new();

    for (pos, &node) in nodes.iter().enumerate() {
        match node {
            CombNode::Assign(ai) => {
                let a = &flat.assigns[ai];
                collect_non_single_bit_reads(&a.rhs, &mut whole_read_sigs);
                let sig = FlatSigId(a.lhs.signal().0);
                *writer_counts.entry(sig).or_insert(0) += 1;
                match a.lhs {
                    LValue::Whole { .. } => {
                        whole_defs.insert(sig, (pos, &a.rhs));
                        non_bit_written_sigs.insert(sig);
                    }
                    LValue::Slice { lo, width: 1, .. } => {
                        *bit_writer_counts.entry((sig, lo)).or_insert(0) += 1;
                        bit_defs.insert((sig, lo), (pos, &a.rhs));
                        bit_assign_nodes
                            .entry(sig)
                            .or_default()
                            .push((lo, pos, node, &a.rhs));
                    }
                    LValue::Slice { lo, width, .. } => {
                        if width > 0 {
                            multi_bit_slices
                                .entry(sig)
                                .or_default()
                                .push((lo, lo.saturating_add(width)));
                        }
                    }
                }
            }
            CombNode::CombBlock(bi) => {
                let mut w = HashSet::new();
                collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut w, &mut whole_read_sigs);
                for s in w {
                    *writer_counts.entry(s).or_insert(0) += 1;
                    non_bit_written_sigs.insert(s);
                }
            }
            CombNode::MemoryRead { memory, .. } => {
                let ram = &flat.memories[memory];
                *writer_counts.entry(ram.rdata).or_insert(0) += 1;
                non_bit_written_sigs.insert(ram.rdata);
                if !ram.synchronous {
                    whole_read_sigs.insert(ram.raddr);
                }
            }
        }
    }
    // Only keep single-writer definitions for inlining.
    whole_defs.retain(|sig, _| writer_counts.get(sig) == Some(&1));
    bit_defs.retain(|&(sig, lo), _| {
        !non_bit_written_sigs.contains(&sig)
            && bit_writer_counts.get(&(sig, lo)) == Some(&1)
            && !multi_bit_slices
                .get(&sig)
                .is_some_and(|rs| rs.iter().any(|&(s_lo, s_hi)| lo >= s_lo && lo < s_hi))
    });

    // 2. For each signal `dst_sig` that has `N >= 4` (`N <= 64`) contiguous 1-bit slice writes
    //    (and all writers of `dst_sig` are those 1-bit writes), try to recognize a bitmask-gated run!
    #[derive(Clone)]
    struct CandTarget {
        dst_sig: FlatSigId,
        base_lo: u32,
        count: u32,
        mask_sig: FlatSigId,
        mask_w: u32,
        mask_lo: u32,
        extra_pos_masks: Vec<(FlatSigId, u32, u32)>,
        neg_masks: Vec<(FlatSigId, u32, u32)>,
        inv_guards: Vec<Expr>,
        slot_conds: Vec<CombIdxExpr>,
        target_nodes: Vec<CombNode>,
        last_pos: usize,
    }

    let mut cands: Vec<CandTarget> = Vec::new();
    let mut sorted_sigs: Vec<FlatSigId> = bit_assign_nodes.keys().copied().collect();
    sorted_sigs.sort();

    for dst_sig in sorted_sigs {
        // Must be an externally-live signal (e.g. cached state wire or port) or multi-bit mask
        // with N >= 4 bits (skip small 2-3 bit masks where straight-line is already tiny).
        let entries = &bit_assign_nodes[&dst_sig];
        let n = entries.len();
        if !(4..=64).contains(&n) || writer_counts.get(&dst_sig) != Some(&n) {
            continue;
        }
        // Target signals that are either externally live (ports / cached state wires) OR read as
        // a whole/multi-bit mask by another node in `nodes` (e.g. local `w_alu_request` feeding an
        // `AgeArbiter`), skipping purely bit-by-bit intermediates like `w_ready` which inline!
        if !external_live.contains(&dst_sig) && !whole_read_sigs.contains(&dst_sig) {
            continue;
        }
        let mut sorted_entries = entries.clone();
        sorted_entries.sort_by_key(|e| e.0);
        let base_lo = sorted_entries[0].0;
        if !(0..n).all(|i| sorted_entries[i].0 == base_lo + i as u32) {
            continue;
        }

        // Expand each `rhs_i` by inlining single-writer local wires/bits, then flatten `BitAnd`.
        let mut term_lists: Vec<Vec<Expr>> = Vec::with_capacity(n);
        let mut ok_expand = true;
        for &(_, _, _, rhs) in &sorted_entries {
            let expanded = inline_local_expr(rhs, &whole_defs, &bit_defs, external_live, 0);
            if expanded.is_none() {
                ok_expand = false;
                break;
            }
            let mut terms = Vec::new();
            flatten_bitand_owned(expanded.unwrap(), &mut terms);
            term_lists.push(terms);
        }
        if !ok_expand {
            continue;
        }
        let m = term_lists[0].len();
        if m == 0 || term_lists.iter().any(|ts| ts.len() != m) {
            continue;
        }

        // Partition the `m` conjunct columns into masks, negated masks, `inv_guards`, and `slot_conds`.
        let mut inv_guards: Vec<Expr> = Vec::new();
        let mut slot_conds: Vec<CombIdxExpr> = Vec::new();
        let mut mask_opt: Option<(FlatSigId, u32, u32)> = None;
        let mut extra_pos_masks: Vec<(FlatSigId, u32, u32)> = Vec::new();
        let mut neg_masks: Vec<(FlatSigId, u32, u32)> = Vec::new();
        let mut parse_ok = true;

        for col_idx in 0..m {
            let col: Vec<&Expr> = term_lists.iter().map(|ts| &ts[col_idx]).collect();
            if col.iter().all(|e| *e == col[0]) {
                inv_guards.push(col[0].clone());
                continue;
            }
            if let Some((msig, mw, mlo)) = extract_reg_or_wire_bit_slice(col[0])
                && mlo + (n as u32) <= mw
                && (1..n).all(|i| {
                    matches!(extract_reg_or_wire_bit_slice(col[i]), Some((s, w, lo)) if s == msig && w == mw && lo == mlo + i as u32)
                })
            {
                let mtuple = (msig, mw, mlo);
                if mask_opt.is_none() {
                    mask_opt = Some(mtuple);
                } else if mask_opt != Some(mtuple) && !extra_pos_masks.contains(&mtuple) {
                    extra_pos_masks.push(mtuple);
                }
                continue;
            }
            if let Some((msig, mw, mlo)) = extract_negated_bit_slice(col[0])
                && mlo + (n as u32) <= mw
                && (1..n).all(|i| {
                    matches!(extract_negated_bit_slice(col[i]), Some((s, w, lo)) if s == msig && w == mw && lo == mlo + i as u32)
                })
            {
                let mtuple = (msig, mw, mlo);
                if !neg_masks.contains(&mtuple) {
                    neg_masks.push(mtuple);
                }
                continue;
            }
            if let Some(cie) = parse_comb_idx_expr_with_defs(&col, Some(&whole_defs), 0) {
                slot_conds.push(cie);
            } else {
                parse_ok = false;
                break;
            }
        }
        if !parse_ok {
            continue;
        }
        let Some((mask_sig, mask_w, mask_lo)) = mask_opt else {
            continue;
        };
        extra_pos_masks.sort_unstable();
        neg_masks.sort_unstable();
        let last_pos = sorted_entries.iter().map(|e| e.1).max().unwrap_or(0);
        let target_nodes = sorted_entries.iter().map(|e| e.2).collect();
        cands.push(CandTarget {
            dst_sig,
            base_lo,
            count: n as u32,
            mask_sig,
            mask_w,
            mask_lo,
            extra_pos_masks,
            neg_masks,
            inv_guards,
            slot_conds,
            target_nodes,
            last_pos,
        });
    }

    if cands.is_empty() {
        return Vec::new();
    }

    // 3. Group candidates sharing the exact same mask/neg-mask/guard signature.
    let mut groups: Vec<Vec<CandTarget>> = Vec::new();
    for c in cands {
        if let Some(g) = groups.iter_mut().find(|g| {
            g[0].count == c.count
                && g[0].mask_sig == c.mask_sig
                && g[0].mask_w == c.mask_w
                && g[0].mask_lo == c.mask_lo
                && g[0].extra_pos_masks == c.extra_pos_masks
                && g[0].neg_masks == c.neg_masks
                && g[0].inv_guards == c.inv_guards
        }) {
            g.push(c);
        } else {
            groups.push(vec![c]);
        }
    }

    // 4. For each group, hoist common `slot_conds` shared by ALL targets, and compute absorbed nodes
    //    (target nodes + any non-external-live local wire nodes that become dead after absorbing targets!).
    let mut node_written: Vec<Vec<FlatSigId>> = Vec::with_capacity(nodes.len());
    let mut node_reads: Vec<Vec<FlatSigId>> = Vec::with_capacity(nodes.len());
    let mut writers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    let mut readers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    let mut node_to_pos: HashMap<CombNode, usize> = HashMap::with_capacity(nodes.len());
    let mut rs_buf: HashSet<FlatSigId> = HashSet::new();

    for (pos, &node) in nodes.iter().enumerate() {
        node_to_pos.insert(node, pos);
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        ws.sort();
        ws.dedup();
        for &w in &ws {
            writers_by_sig.entry(w).or_default().push(pos);
        }
        node_written.push(ws);

        rs_buf.clear();
        collect_comb_node_read_sigs(node, flat, &mut rs_buf);
        let rs: Vec<FlatSigId> = rs_buf.iter().copied().collect();
        for &r in &rs {
            readers_by_sig.entry(r).or_default().push(pos);
        }
        node_reads.push(rs);
    }
    let initially_unreferenced: Vec<usize> = (0..nodes.len())
        .filter(|&pos| {
            !node_written[pos].is_empty()
                && node_written[pos]
                    .iter()
                    .all(|w| !external_live.contains(w) && !readers_by_sig.contains_key(w))
        })
        .collect();

    let mut loops = Vec::new();
    for g in groups {
        let count = g[0].count;
        let mask_sig = g[0].mask_sig;
        let mask_w = g[0].mask_w;
        let mask_lo = g[0].mask_lo;
        let extra_pos_masks = g[0].extra_pos_masks.clone();
        let neg_masks = g[0].neg_masks.clone();
        let inv_guards = g[0].inv_guards.clone();
        let emit_at_index = g.iter().map(|c| c.last_pos).max().unwrap_or(0);

        // Find slot_conds present in every target of the group.
        let mut common_slot_guards: Vec<CombIdxExpr> = Vec::new();
        for cond in &g[0].slot_conds {
            if g.iter().skip(1).all(|c| c.slot_conds.contains(cond))
                && !common_slot_guards.contains(cond)
            {
                common_slot_guards.push(cond.clone());
            }
        }

        let mut absorbed_nodes: HashSet<CombNode> = HashSet::new();
        let mut queue: VecDeque<usize> = VecDeque::new();
        let mut targets = Vec::with_capacity(g.len());
        for c in g {
            for tn in c.target_nodes {
                if absorbed_nodes.insert(tn)
                    && let Some(&pos) = node_to_pos.get(&tn)
                {
                    queue.push_back(pos);
                }
            }
            let extra_conds: Vec<CombIdxExpr> = c
                .slot_conds
                .into_iter()
                .filter(|sc| !common_slot_guards.contains(sc))
                .collect();
            targets.push(SparseCombTarget {
                dst_sig: c.dst_sig,
                dst_base_lo: c.base_lo,
                extra_conds,
            });
        }

        // Fixed-point dead-node absorption: any non-external-live node in `nodes` whose written
        // signal(s) are NOT read by any remaining non-absorbed node or by this loop itself is dead!
        let mut loop_reads: HashSet<FlatSigId> = HashSet::new();
        loop_reads.insert(mask_sig);
        for &(ms, _, _) in &extra_pos_masks {
            loop_reads.insert(ms);
        }
        for &(ms, _, _) in &neg_masks {
            loop_reads.insert(ms);
        }
        for ig in &inv_guards {
            collect_expr_sigs(ig, &mut loop_reads);
        }
        for csg in &common_slot_guards {
            collect_comb_idx_expr_sigs(csg, &mut loop_reads);
        }
        for t in &targets {
            for ec in &t.extra_conds {
                collect_comb_idx_expr_sigs(ec, &mut loop_reads);
            }
        }
        for &pos in &initially_unreferenced {
            if !node_written[pos].iter().any(|w| loop_reads.contains(w))
                && absorbed_nodes.insert(nodes[pos])
            {
                queue.push_back(pos);
            }
        }
        let mut removed_reads: HashMap<FlatSigId, usize> = HashMap::new();
        let is_sig_live = |s: FlatSigId, removed_reads: &HashMap<FlatSigId, usize>| -> bool {
            external_live.contains(&s)
                || loop_reads.contains(&s)
                || removed_reads.get(&s).copied().unwrap_or(0)
                    < readers_by_sig.get(&s).map_or(0, Vec::len)
        };
        while let Some(pos) = queue.pop_front() {
            for &r in &node_reads[pos] {
                *removed_reads.entry(r).or_insert(0) += 1;
                if !is_sig_live(r, &removed_reads)
                    && let Some(wpos_list) = writers_by_sig.get(&r)
                {
                    for &wpos in wpos_list {
                        if !absorbed_nodes.contains(&nodes[wpos])
                            && !node_written[wpos].is_empty()
                            && node_written[wpos]
                                .iter()
                                .all(|&w| !is_sig_live(w, &removed_reads))
                        {
                            absorbed_nodes.insert(nodes[wpos]);
                            queue.push_back(wpos);
                        }
                    }
                }
            }
        }

        // Ensure `emit_at_index` is valid: all signals read by this loop are written BEFORE
        // `emit_at_index`, and no remaining consumer of any target appears at/before `emit_at_index`.
        let target_sigs: HashSet<FlatSigId> = targets.iter().map(|t| t.dst_sig).collect();
        let all_reads_ready = loop_reads.iter().all(|s| {
            writers_by_sig.get(s).is_none_or(|wpos_list| {
                wpos_list
                    .iter()
                    .all(|&pos| pos < emit_at_index || absorbed_nodes.contains(&nodes[pos]))
            })
        }) && target_sigs.iter().all(|s| {
            readers_by_sig.get(s).is_none_or(|rpos_list| {
                rpos_list
                    .iter()
                    .all(|&pos| pos > emit_at_index || absorbed_nodes.contains(&nodes[pos]))
            })
        });
        if all_reads_ready {
            loops.push(SparseCombLoop {
                count,
                mask_sig,
                mask_w,
                mask_lo,
                extra_pos_masks,
                neg_masks,
                inv_guards,
                common_slot_guards,
                targets,
                reads: loop_reads,
                absorbed_nodes,
                emit_at_index,
            });
        }
    }
    loops
}

fn collect_non_single_bit_reads(expr: &Expr, out: &mut HashSet<FlatSigId>) {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => {
                out.insert(FlatSigId(id.0));
            }
            Expr::Slice { operand, hi, lo } => {
                if hi == lo && matches!(operand.as_ref(), Expr::Signal { .. }) {
                    // Single-bit slice read of a signal: skip so bit-by-bit intermediates
                    // like `w_ready[i]` are inlined rather than treated as bitmask targets.
                } else {
                    stack.push(operand);
                }
            }
            Expr::Unary { operand, .. }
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
                index,
                elements,
                width,
                ..
            } => {
                stack.push(index);
                if let Some(ss) = match_strided_select(elements, *width) {
                    out.insert(ss.sig);
                } else {
                    for el in elements {
                        stack.push(el);
                    }
                }
            }
        }
    }
}

fn inline_local_expr(
    expr: &Expr,
    whole_defs: &HashMap<FlatSigId, (usize, &Expr)>,
    bit_defs: &HashMap<(FlatSigId, u32), (usize, &Expr)>,
    external_live: &HashSet<FlatSigId>,
    inline_depth: u32,
) -> Option<Expr> {
    if inline_depth > 16 {
        return None;
    }
    match expr {
        Expr::Const(_) => Some(expr.clone()),
        Expr::Signal { id, .. } => {
            let sig = FlatSigId(id.0);
            if !external_live.contains(&sig)
                && let Some(&(_, def)) = whole_defs.get(&sig)
            {
                return inline_local_expr(def, whole_defs, bit_defs, external_live, inline_depth + 1);
            }
            Some(expr.clone())
        }
        Expr::Slice { operand, hi, lo } => {
            if hi == lo
                && let Expr::Signal { id, .. } = operand.as_ref()
            {
                let sig = FlatSigId(id.0);
                if !external_live.contains(&sig)
                    && let Some(&(_, def)) = bit_defs.get(&(sig, *lo))
                {
                    return inline_local_expr(
                        def,
                        whole_defs,
                        bit_defs,
                        external_live,
                        inline_depth + 1,
                    );
                }
            }
            Some(Expr::Slice {
                operand: Box::new(inline_local_expr(
                    operand,
                    whole_defs,
                    bit_defs,
                    external_live,
                    inline_depth,
                )?),
                hi: *hi,
                lo: *lo,
            })
        }
        Expr::Unary { op, operand, width } => Some(Expr::Unary {
            op: *op,
            operand: Box::new(inline_local_expr(
                operand,
                whole_defs,
                bit_defs,
                external_live,
                inline_depth,
            )?),
            width: *width,
        }),
        Expr::Binary {
            op,
            lhs,
            rhs,
            width,
        } => Some(Expr::Binary {
            op: *op,
            lhs: Box::new(inline_local_expr(
                lhs,
                whole_defs,
                bit_defs,
                external_live,
                inline_depth,
            )?),
            rhs: Box::new(inline_local_expr(
                rhs,
                whole_defs,
                bit_defs,
                external_live,
                inline_depth,
            )?),
            width: *width,
        }),
        Expr::Select {
            index,
            elements,
            default_zero,
            width,
        } => {
            let new_idx = inline_local_expr(index, whole_defs, bit_defs, external_live, inline_depth)?;
            if match_strided_select(elements, *width).is_some() {
                return Some(Expr::Select {
                    index: Box::new(new_idx),
                    elements: elements.clone(),
                    default_zero: *default_zero,
                    width: *width,
                });
            }
            let mut new_els = Vec::with_capacity(elements.len());
            for el in elements {
                new_els.push(inline_local_expr(
                    el,
                    whole_defs,
                    bit_defs,
                    external_live,
                    inline_depth,
                )?);
            }
            Some(Expr::Select {
                index: Box::new(new_idx),
                elements: new_els,
                default_zero: *default_zero,
                width: *width,
            })
        }
        _ => Some(expr.clone()),
    }
}

fn flatten_bitand_owned(expr: Expr, out: &mut Vec<Expr>) {
    if let Expr::Binary {
        op: BinaryOp::BitAnd,
        lhs,
        rhs,
        width: 1,
    } = expr
    {
        flatten_bitand_owned(*lhs, out);
        flatten_bitand_owned(*rhs, out);
    } else {
        out.push(expr);
    }
}

fn extract_reg_or_wire_bit_slice(expr: &Expr) -> Option<(FlatSigId, u32, u32)> {
    match expr {
        Expr::Slice { operand, hi, lo } if hi == lo => {
            if let Expr::Signal { id, width } = operand.as_ref() {
                Some((FlatSigId(id.0), *width, *lo))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_negated_bit_slice(expr: &Expr) -> Option<(FlatSigId, u32, u32)> {
    match expr {
        Expr::Unary {
            op: UnaryOp::LogNot | UnaryOp::BitNot,
            operand,
            width: 1,
        } => extract_reg_or_wire_bit_slice(operand),
        _ => None,
    }
}

fn expr_node_count(expr: &Expr, limit: usize) -> usize {
    let mut stack = vec![expr];
    let mut n = 0usize;
    while let Some(e) = stack.pop() {
        n += 1;
        if n >= limit {
            return n;
        }
        match e {
            Expr::Const(_) | Expr::Signal { .. } => {}
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(operand),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(lhs);
                stack.push(rhs);
            }
            Expr::Concat { parts, .. } => stack.extend(parts.iter()),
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
                stack.extend(elements.iter());
            }
        }
    }
    n
}

fn parse_comb_idx_expr_with_defs(
    col: &[&Expr],
    whole_defs: Option<&HashMap<FlatSigId, (usize, &Expr)>>,
    depth: u32,
) -> Option<CombIdxExpr> {
    let n = col.len();
    if col.iter().all(|e| *e == col[0]) {
        return Some(CombIdxExpr::Invariant(col[0].clone()));
    }
    // Check `Const(0), Const(1), ..., Const(n-1)` -> LoopIndex!
    if let Expr::Const(c0) = col[0]
        && c0.as_u64() == Some(0)
        && (1..n).all(|i| matches!(col[i], Expr::Const(ci) if ci.width == c0.width && ci.as_u64() == Some(i as u64)))
    {
        return Some(CombIdxExpr::LoopIndex { width: c0.width });
    }
    // Check strided slice of a signal.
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
                return Some(CombIdxExpr::StridedSlice {
                    sig: FlatSigId(id0.0),
                    base_w: *bw0,
                    base_lo: *lo0,
                    stride,
                    elem_w,
                });
            }
        }
    }
    // Check strided `Expr::Select` with slot-varying index (e.g. `done.select(producer[s][i])`).
    if let Expr::Select {
        index: idx0,
        elements: els0,
        default_zero: dz0,
        width: w0,
    } = col[0]
        && idx0.width() <= 64
        && let Some(ss0) = match_strided_select(els0, *w0)
    {
        let mut idx_col = Vec::with_capacity(n);
        idx_col.push(idx0.as_ref());
        let mut all_same_table = true;
        for e in col.iter().skip(1) {
            let Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } = e
            else {
                all_same_table = false;
                break;
            };
            if default_zero != dz0
                || width != w0
                || index.width() != idx0.width()
                || match_strided_select(elements, *width) != Some(ss0)
            {
                all_same_table = false;
                break;
            }
            idx_col.push(index.as_ref());
        }
        if all_same_table
            && let Some(parsed_idx) = parse_comb_idx_expr_with_defs(&idx_col, whole_defs, depth)
        {
            let exact_pow2 = idx0.width() < 32 && ss0.count == (1u32 << idx0.width());
            return Some(CombIdxExpr::DynamicSelect {
                sig: ss0.sig,
                base_w: ss0.base_w,
                base_lo: ss0.base_lo,
                stride: ss0.stride,
                elem_w: ss0.elem_w,
                count: ss0.count,
                default_zero: *dz0,
                exact_pow2,
                index: Box::new(parsed_idx),
            });
        }
    }
    // Check Unary op.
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
        return Some(CombIdxExpr::Unary {
            op: *op0,
            operand: Box::new(parse_comb_idx_expr_with_defs(&op_col, whole_defs, depth)?),
            width: *w0,
        });
    }
    // Check Binary op.
    if let Expr::Binary {
        op: op0,
        width: w0,
        ..
    } = col[0]
    {
        let mut l_col = Vec::with_capacity(n);
        let mut r_col = Vec::with_capacity(n);
        for e in col {
            let Expr::Binary { op, lhs, rhs, width } = e else {
                return None;
            };
            if op != op0 || width != w0 {
                return None;
            }
            l_col.push(lhs.as_ref());
            r_col.push(rhs.as_ref());
        }
        return Some(CombIdxExpr::Binary {
            op: *op0,
            lhs: Box::new(parse_comb_idx_expr_with_defs(&l_col, whole_defs, depth)?),
            rhs: Box::new(parse_comb_idx_expr_with_defs(&r_col, whole_defs, depth)?),
            width: *w0,
        });
    }
    // Expand slot-varying external-live wires (e.g. `c_core__system_op_i`) via `whole_defs`.
    if depth < 4
        && let Some(wdefs) = whole_defs
        && col.iter().all(|e| matches!(e, Expr::Signal { .. }))
    {
        let mut expanded: Vec<&Expr> = Vec::with_capacity(n);
        for e in col {
            let Expr::Signal { id, .. } = e else {
                return None;
            };
            let (_, def) = wdefs.get(&FlatSigId(id.0))?;
            if expr_node_count(def, 25) > 24 {
                return None;
            }
            expanded.push(*def);
        }
        return parse_comb_idx_expr_with_defs(&expanded, whole_defs, depth + 1);
    }
    None
}

pub(crate) fn collect_comb_idx_expr_sigs(e: &CombIdxExpr, out: &mut HashSet<FlatSigId>) {
    match e {
        CombIdxExpr::Invariant(expr) => collect_expr_sigs(expr, out),
        CombIdxExpr::LoopIndex { .. } => {}
        CombIdxExpr::StridedSlice { sig, .. } => {
            out.insert(*sig);
        }
        CombIdxExpr::DynamicSelect { sig, index, .. } => {
            out.insert(*sig);
            collect_comb_idx_expr_sigs(index, out);
        }
        CombIdxExpr::Unary { operand, .. } => collect_comb_idx_expr_sigs(operand, out),
        CombIdxExpr::Binary { lhs, rhs, .. } => {
            collect_comb_idx_expr_sigs(lhs, out);
            collect_comb_idx_expr_sigs(rhs, out);
        }
    }
}

pub(crate) fn collect_comb_node_written(
    node: CombNode,
    flat: &FlatDesign,
    out: &mut Vec<FlatSigId>,
) {
    match node {
        CombNode::MemoryRead { memory, .. } => out.push(flat.memories[memory].rdata),
        CombNode::Assign(ai) => out.push(FlatSigId(flat.assigns[ai].lhs.signal().0)),
        CombNode::CombBlock(bi) => {
            let mut w = HashSet::new();
            let mut r = HashSet::new();
            collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut w, &mut r);
            out.extend(w);
        }
    }
}

pub(crate) fn collect_comb_node_read_sigs(
    node: CombNode,
    flat: &FlatDesign,
    out: &mut HashSet<FlatSigId>,
) {
    match node {
        CombNode::MemoryRead { memory, .. } => {
            if !flat.memories[memory].synchronous {
                out.insert(flat.memories[memory].raddr);
            }
        }
        CombNode::Assign(ai) => collect_expr_sigs(&flat.assigns[ai].rhs, out),
        CombNode::CombBlock(bi) => {
            let mut w = HashSet::new();
            collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut w, out);
        }
    }
}

// ============================================================================
// 5B: Demand-Driven Guard Sinking & Dead-Wire Pruning for `pre_seq_comb_nodes`
// ============================================================================

/// Result of analyzing `pre_seq_comb_nodes` for dead wires and 1-bit execution guards.
pub struct PreSeqGuardPlan {
    /// Local signals that are dead (zero remaining uses after `seq_opt` expansion) and can be skipped.
    pub dead_sigs: HashSet<FlatSigId>,
    /// Ordered stack of guard signals `[g0, g1, ...]` for each `CombNode` in `pre_seq_comb_nodes`.
    /// When any `gi == 0`, either the node's outputs are never read, or they are provably `0`
    /// (matching their zero-initialization).
    pub node_guards: HashMap<CombNode, Vec<FlatSigId>>,
    /// Maps guard/enable signal `g` -> set of signals provably equal to `0` whenever `g == 0`.
    pub zero_when_guard_false: HashMap<FlatSigId, HashSet<FlatSigId>>,
    /// Intersection of runtime guard sets across all uses of each signal in `cached_state_wires`.
    pub external_sig_guards: HashMap<FlatSigId, HashSet<FlatSigId>>,
}

enum SigGuardEntry {
    Unconditional,
    RawSites(Vec<FastSet<FlatSigId>>),
    Collapsed(FastSet<FlatSigId>),
}

#[derive(Default)]
struct GuardUseTable {
    map: FastMap<FlatSigId, SigGuardEntry>,
}

impl GuardUseTable {
    #[inline]
    fn contains_key(&self, sig: &FlatSigId) -> bool {
        self.map.contains_key(sig)
    }

    #[inline]
    fn push_raw(&mut self, sig: FlatSigId, gs: &FastSet<FlatSigId>) {
        if gs.is_empty() {
            self.map.insert(sig, SigGuardEntry::Unconditional);
            return;
        }
        match self.map.get_mut(&sig) {
            Some(SigGuardEntry::Unconditional) => {}
            Some(SigGuardEntry::RawSites(sites)) => {
                if sites.last().is_none_or(|prev| prev != gs) {
                    sites.push(gs.clone());
                }
            }
            Some(SigGuardEntry::Collapsed(_)) => unreachable!("push_raw after collapse"),
            None => {
                self.map.insert(sig, SigGuardEntry::RawSites(vec![gs.clone()]));
            }
        }
    }

    fn push_collapsed(
        &mut self,
        sig: FlatSigId,
        gs: &FastSet<FlatSigId>,
        already_enriched: bool,
        enrich: &impl Fn(&mut FastSet<FlatSigId>),
    ) {
        if gs.is_empty() {
            self.map.insert(sig, SigGuardEntry::Unconditional);
            return;
        }
        match self.map.get_mut(&sig) {
            Some(SigGuardEntry::Unconditional) => {}
            Some(SigGuardEntry::Collapsed(prev)) => {
                if already_enriched {
                    prev.retain(|x| gs.contains(x));
                } else {
                    let mut enriched = gs.clone();
                    enrich(&mut enriched);
                    prev.retain(|x| enriched.contains(x));
                }
                if prev.is_empty() {
                    self.map.insert(sig, SigGuardEntry::Unconditional);
                }
            }
            Some(SigGuardEntry::RawSites(_)) => unreachable!("push_collapsed before collapse"),
            None => {
                let mut enriched = gs.clone();
                if !already_enriched {
                    enrich(&mut enriched);
                }
                self.map.insert(sig, SigGuardEntry::Collapsed(enriched));
            }
        }
    }

    fn collapse_all(&mut self, enrich: &impl Fn(&mut FastSet<FlatSigId>)) {
        for entry in self.map.values_mut() {
            let taken = std::mem::replace(entry, SigGuardEntry::Unconditional);
            match taken {
                SigGuardEntry::RawSites(sites) => {
                    let mut iter = sites.into_iter();
                    let Some(mut common) = iter.next() else {
                        continue;
                    };
                    enrich(&mut common);
                    for mut gs in iter {
                        enrich(&mut gs);
                        common.retain(|x| gs.contains(x));
                        if common.is_empty() {
                            break;
                        }
                    }
                    if !common.is_empty() {
                        *entry = SigGuardEntry::Collapsed(common);
                    }
                }
                other => *entry = other,
            }
        }
    }

    #[cfg(test)]
    fn raw_sites(&self, sig: FlatSigId) -> &[FastSet<FlatSigId>] {
        match self.map.get(&sig) {
            Some(SigGuardEntry::RawSites(v)) => v.as_slice(),
            _ => &[],
        }
    }

    #[inline]
    fn get_collapsed(&self, sig: &FlatSigId) -> Option<Option<&FastSet<FlatSigId>>> {
        match self.map.get(sig)? {
            SigGuardEntry::Unconditional => Some(None),
            SigGuardEntry::Collapsed(s) => Some(Some(s)),
            SigGuardEntry::RawSites(_) => unreachable!("get_collapsed before collapse"),
        }
    }
}

/// Computes dead local wires and sound 1-bit execution guards for `pre_seq_comb_nodes`.
#[allow(clippy::too_many_arguments)]
pub fn plan_pre_seq_guards(
    pre_nodes: &[CombNode],
    optimized_seq_stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    unconditional_reads: &HashSet<FlatSigId>,
    extra_guarded_reads: &[(FlatSigId, HashSet<FlatSigId>)],
    cached_state_wires: &HashSet<FlatSigId>,
    cached_state_outputs: &HashSet<FlatSigId>,
    non_scalar_regs: &HashSet<FlatSigId>,
    initial_mutated_unshadowed: &HashSet<FlatSigId>,
    writable_unshadowed: &HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> PreSeqGuardPlan {
    // 1. Collect guarded reads from `optimized_seq_stmts` (matching what `emit_stmts_with_seq_opt`
    //    actually emits, including `IndexedAction`!).
    //    For each signal `s`, `use_guards` computes the INTERSECTION of all use-site guard sets!
    let mut in_scope_wires = cached_state_wires.clone();
    for &cnode in pre_nodes {
        let mut ws = Vec::new();
        collect_comb_node_written(cnode, flat, &mut ws);
        for s in ws {
            if flat.signal(s).kind == SignalKind::Wire {
                in_scope_wires.insert(s);
            }
        }
    }

    let mut use_guards = GuardUseTable::default();
    let empty_fast_gs = FastSet::default();
    for &s in unconditional_reads {
        use_guards.push_raw(s, &empty_fast_gs);
    }
    for (s, gs) in extra_guarded_reads {
        let fgs: FastSet<FlatSigId> = gs.iter().copied().collect();
        use_guards.push_raw(*s, &fgs);
    }
    let mut seq_tracker = SeqMutTracker::new(initial_mutated_unshadowed, writable_unshadowed);
    collect_seq_guarded_reads(
        optimized_seq_stmts,
        wire_defs,
        guaranteed_onehot,
        flat,
        &in_scope_wires,
        &empty_fast_gs,
        &mut seq_tracker,
        &mut use_guards,
    );

    // Build reverse/forward maps for `red_or`: if `g = red_or(x)`, then `g == 0` implies `x == 0`,
    // and `x == 0` implies `g == 0`!
    let mut red_or_of: FastMap<FlatSigId, FlatSigId> = FastMap::default();
    let mut red_or_fwd: FastMap<FlatSigId, Vec<FlatSigId>> = FastMap::default();
    let mut red_or_src_by_dst: FastMap<FlatSigId, Vec<FlatSigId>> = FastMap::default();
    // Map of signals defined as `g = a & b` so guard `{a, b}` implies `g`, and `a == 0` or `b == 0` implies `g == 0`.
    let mut bitand_aliases: Vec<(FlatSigId, FlatSigId, FlatSigId)> = Vec::new();
    let mut bitand_fwd: FastMap<FlatSigId, Vec<FlatSigId>> = FastMap::default();
    let mut bitand_by_op: FastMap<FlatSigId, Vec<(FlatSigId, FlatSigId)>> = FastMap::default();
    let mut bitand_by_dst: FastMap<FlatSigId, Vec<(FlatSigId, FlatSigId)>> = FastMap::default();

    // Collect single-writer whole-wire counts across `flat.assigns` and `flat.comb_blocks`.
    let mut flat_writer_counts: FastMap<FlatSigId, usize> = FastMap::default();
    let mut cb_written_sigs: FastSet<FlatSigId> = FastSet::default();
    for a in &flat.assigns {
        *flat_writer_counts
            .entry(FlatSigId(a.lhs.signal().0))
            .or_insert(0) += 1;
    }
    for cb in &flat.comb_blocks {
        let mut ws: Vec<FlatSigId> = Vec::new();
        visit_stmt_sig_io(
            &cb.stmts,
            &mut |w| ws.push(w),
            &mut |_| {},
        );
        ws.sort_unstable_by_key(|s| s.0);
        ws.dedup();
        for s in ws {
            *flat_writer_counts.entry(s).or_insert(0) += 1;
            cb_written_sigs.insert(s);
        }
    }
    for ram in &flat.memories {
        *flat_writer_counts.entry(ram.rdata).or_insert(0) += ram.reads as usize;
    }

    // Build `(dst, bit) -> src` source map over Concat/Slice/Signal assigns without CombBlock or overlapping writers.
    let mut assigns_by_dst: FastMap<FlatSigId, Vec<_>> = FastMap::default();
    for a in &flat.assigns {
        let dst = FlatSigId(a.lhs.signal().0);
        if !cb_written_sigs.contains(&dst) {
            assigns_by_dst.entry(dst).or_default().push(a);
        }
    }
    let mut bit_source_map: FastMap<(FlatSigId, u32), FlatSigId> = FastMap::default();
    for (dst, alist) in assigns_by_dst {
        let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(alist.len());
        for a in &alist {
            let (lo, w) = match a.lhs {
                LValue::Whole { .. } => (0, flat.signal(dst).width),
                LValue::Slice { lo, width, .. } => (lo, width),
            };
            if w > 0 {
                ranges.push((lo, lo + w));
            }
        }
        let non_overlapping = if ranges.len() <= 1 {
            true
        } else {
            ranges.sort_unstable();
            ranges.windows(2).all(|wp| wp[0].1 <= wp[1].0)
        };
        if non_overlapping {
            for a in alist {
                let base_lo = match a.lhs {
                    LValue::Whole { .. } => 0,
                    LValue::Slice { lo, .. } => lo,
                };
                record_concat_bit_sources(dst, base_lo, &a.rhs, &mut bit_source_map);
            }
        }
    }

    let bit_source_sigs: FastSet<FlatSigId> = bit_source_map.values().copied().collect();

    let mut wire_alias_src: FastMap<FlatSigId, FlatSigId> = FastMap::default();
    let mut wire_aliases_by_src: FastMap<FlatSigId, Vec<FlatSigId>> = FastMap::default();
    for a in &flat.assigns {
        let dst = FlatSigId(a.lhs.signal().0);
        if flat_writer_counts.get(&dst) != Some(&1) {
            continue;
        }
        if let LValue::Whole { .. } = a.lhs {
            if flat.signal(dst).width == 1 {
                match &a.rhs {
                    Expr::Unary {
                        op: UnaryOp::RedOr,
                        operand,
                        width: 1,
                    } => {
                        if let Expr::Signal { id, .. } = operand.as_ref() {
                            let src = FlatSigId(id.0);
                            red_or_of.insert(src, dst);
                            red_or_fwd.entry(src).or_default().push(dst);
                            red_or_src_by_dst.entry(dst).or_default().push(src);
                        }
                    }
                    Expr::Binary {
                        op: BinaryOp::BitAnd,
                        lhs,
                        rhs,
                        width: 1,
                    } => {
                        if let (Expr::Signal { id: l, .. }, Expr::Signal { id: r, .. }) =
                            (lhs.as_ref(), rhs.as_ref())
                        {
                            let ls = FlatSigId(l.0);
                            let rs = FlatSigId(r.0);
                            bitand_aliases.push((dst, ls, rs));
                            bitand_fwd.entry(ls).or_default().push(dst);
                            bitand_fwd.entry(rs).or_default().push(dst);
                            bitand_by_op.entry(ls).or_default().push((dst, rs));
                            if rs != ls {
                                bitand_by_op.entry(rs).or_default().push((dst, ls));
                            }
                            bitand_by_dst.entry(dst).or_default().push((ls, rs));
                        }
                    }
                    _ => {}
                }
            }
            if let Expr::Signal { id, .. } = &a.rhs {
                let src = FlatSigId(id.0);
                wire_alias_src.insert(dst, src);
                wire_aliases_by_src.entry(src).or_default().push(dst);
            }
        }
    }

    // Candidate 1-bit guards: red_or outputs, bitand outputs, and 1-bit signals used as guards.
    let mut cand_guards: Vec<FlatSigId> = Vec::new();
    let mut cand_guard_set: FastSet<FlatSigId> = FastSet::default();
    for &g in red_or_of.values() {
        if cand_guard_set.insert(g) {
            cand_guards.push(g);
        }
    }
    for &(g, _, _) in &bitand_aliases {
        if cand_guard_set.insert(g) {
            cand_guards.push(g);
        }
    }

    // Precompute writer/consumer maps and signal def positions over `pre_nodes` once.
    let mut sig_def_pos: FastMap<FlatSigId, usize> = FastMap::default();
    let mut writers_of: FastMap<FlatSigId, Vec<CombNode>> = FastMap::default();
    let mut consumers_of: FastMap<FlatSigId, Vec<CombNode>> = FastMap::default();
    let mut comb_block_writes: FastMap<CombNode, Vec<FlatSigId>> = FastMap::default();
    let mut pre_written: FastSet<FlatSigId> = FastSet::default();
    let mut pre_reg_cands: FastSet<FlatSigId> = FastSet::default();
    let mut rs_fast: FastSet<FlatSigId> = FastSet::default();
    let mut rs_std_scratch: HashSet<FlatSigId> = HashSet::new();

    for (pos, &node) in pre_nodes.iter().enumerate() {
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        ws.sort_unstable_by_key(|s| s.0);
        ws.dedup();
        if matches!(node, CombNode::CombBlock(_)) {
            comb_block_writes.insert(node, ws.clone());
        }
        for &s in &ws {
            sig_def_pos.insert(s, pos);
            pre_written.insert(s);
            writers_of.entry(s).or_default().push(node);
        }
        rs_fast.clear();
        match node {
            CombNode::MemoryRead { memory, .. } => {
                if !flat.memories[memory].synchronous {
                    rs_fast.insert(flat.memories[memory].raddr);
                }
            }
            CombNode::Assign(ai) => {
                let rhs = &flat.assigns[ai].rhs;
                visit_expr_sigs(rhs, |s| {
                    rs_fast.insert(s);
                });
                collect_expr_bit_sources(rhs, &wire_alias_src, &bit_source_map, &mut rs_fast);
                rs_std_scratch.clear();
                collect_reg_guard_cands(rhs, flat, &mut rs_std_scratch);
                pre_reg_cands.extend(rs_std_scratch.iter().copied());
            }
            CombNode::CombBlock(bi) => {
                let stmts = &flat.comb_blocks[bi].stmts;
                visit_stmt_sig_io(
                    stmts,
                    &mut |_| {},
                    &mut |r| {
                        rs_fast.insert(r);
                    },
                );
                collect_stmt_bit_sources(stmts, &wire_alias_src, &bit_source_map, &mut rs_fast);
                rs_std_scratch.clear();
                collect_stmt_reg_guard_cands(stmts, flat, &mut rs_std_scratch);
                pre_reg_cands.extend(rs_std_scratch.iter().copied());
            }
        }
        for &r in &rs_fast {
            consumers_of.entry(r).or_default().push(node);
            let fs = flat.signal(r);
            if fs.kind == SignalKind::Reg
                && (fs.width == 1 || ((1..=64).contains(&fs.width) && bit_source_sigs.contains(&r)))
            {
                pre_reg_cands.insert(r);
            }
        }
    }

    // Build zero-propagation seeds:
    // (a) (src_sig, g) from `red_or_of`,
    // (b) every 1-bit guard signal in `cand_guards` or `use_guards`,
    // (c) `<= 64`-bit Regs read in `pre_nodes` as 1-bit regs, BitAnd/Mux guards, or sliced masks.
    let mut seed_map: FastMap<FlatSigId, FastSet<FlatSigId>> = FastMap::default();
    for (&src_sig, &g) in &red_or_of {
        let entry = seed_map.entry(g).or_default();
        entry.insert(g);
        entry.insert(src_sig);
    }
    for &g in &cand_guards {
        seed_map.entry(g).or_default().insert(g);
    }
    for entry in use_guards.map.values() {
        if let SigGuardEntry::RawSites(sites) = entry {
            for gs in sites {
                for &g in gs {
                    if flat.signal(g).width == 1
                        && (pre_written.contains(&g)
                            || cached_state_wires.contains(&g)
                            || matches!(flat.signal(g).kind, SignalKind::Reg | SignalKind::PortInput))
                    {
                        seed_map.entry(g).or_default().insert(g);
                    }
                }
            }
        }
    }
    for r in pre_reg_cands {
        if !non_scalar_regs.contains(&r) {
            seed_map.entry(r).or_default().insert(r);
        }
    }

    let mut cb_nonzero_cache: FastMap<usize, FastSet<FlatSigId>> = FastMap::default();
    let invalidate_cb_cache = |sig: FlatSigId,
                               consumers_of: &FastMap<FlatSigId, Vec<CombNode>>,
                               cache: &mut FastMap<usize, FastSet<FlatSigId>>| {
        if let Some(cons) = consumers_of.get(&sig) {
            for &cnode in cons {
                if let CombNode::CombBlock(bi) = cnode {
                    cache.remove(&bi);
                }
            }
        }
    };

    // Forward sparse worklist zero-propagation per seed.
    let mut zero_when_guard_false: HashMap<FlatSigId, HashSet<FlatSigId>> =
        HashMap::with_capacity(seed_map.len());
    let mut sorted_seeds: Vec<FlatSigId> = seed_map.keys().copied().collect();
    sorted_seeds.sort();
    for seed in sorted_seeds {
        let zeros_init = seed_map.remove(&seed).unwrap();
        let mut zeros = zeros_init.clone();
        let mut queue: VecDeque<FlatSigId> = zeros_init.into_iter().collect();
        cb_nonzero_cache.clear();
        let mut checked_dst: FastSet<FlatSigId> = FastSet::default();
        while let Some(u) = queue.pop_front() {
            if let Some(aliases) = wire_aliases_by_src.get(&u) {
                for &dst in aliases {
                    if zeros.insert(dst) {
                        invalidate_cb_cache(dst, &consumers_of, &mut cb_nonzero_cache);
                        queue.push_back(dst);
                    }
                }
            }
            if let Some(ros) = red_or_fwd.get(&u) {
                for &dst in ros {
                    if zeros.insert(dst) {
                        invalidate_cb_cache(dst, &consumers_of, &mut cb_nonzero_cache);
                        queue.push_back(dst);
                    }
                }
            }
            if let Some(bas) = bitand_fwd.get(&u) {
                for &dst in bas {
                    if zeros.insert(dst) {
                        invalidate_cb_cache(dst, &consumers_of, &mut cb_nonzero_cache);
                        queue.push_back(dst);
                    }
                }
            }
            if let Some(cons) = consumers_of.get(&u) {
                checked_dst.clear();
                let mut try_mark_dst = |dst: FlatSigId| {
                    if zeros.contains(&dst) || !checked_dst.insert(dst) {
                        return;
                    }
                    let all_zero = writers_of.get(&dst).is_some_and(|ws| {
                        flat_writer_counts.get(&dst) == Some(&ws.len())
                            && !ws.is_empty()
                            && ws.iter().all(|&wn| match wn {
                                CombNode::Assign(wai) => expr_is_zero_when(
                                    &flat.assigns[wai].rhs,
                                    &zeros,
                                    &wire_alias_src,
                                    &bit_source_map,
                                ),
                                CombNode::CombBlock(wbi) => {
                                    if flat.submodule_eval_blocks.contains_key(&wbi) {
                                        false
                                    } else {
                                        let nonzero = cb_nonzero_cache
                                            .entry(wbi)
                                            .or_insert_with(|| {
                                                let mut nz = FastSet::default();
                                                collect_stmts_nonzero_writes(
                                                    &flat.comb_blocks[wbi].stmts,
                                                    &zeros,
                                                    &wire_alias_src,
                                                    &bit_source_map,
                                                    &mut nz,
                                                );
                                                nz
                                            });
                                        !nonzero.contains(&dst)
                                    }
                                }
                                CombNode::MemoryRead { .. } => false,
                            })
                    });
                    if all_zero {
                        zeros.insert(dst);
                        invalidate_cb_cache(dst, &consumers_of, &mut cb_nonzero_cache);
                        queue.push_back(dst);
                    }
                };
                for &cnode in cons {
                    match cnode {
                        CombNode::Assign(ai) => {
                            try_mark_dst(FlatSigId(flat.assigns[ai].lhs.signal().0));
                        }
                        CombNode::CombBlock(_) => {
                            if let Some(ws) = comb_block_writes.get(&cnode) {
                                for &dst in ws {
                                    try_mark_dst(dst);
                                }
                            }
                        }
                        CombNode::MemoryRead { .. } => {}
                    }
                }
            }
        }
        zero_when_guard_false.insert(seed, zeros.into_iter().collect());
    }

    // Build reverse index: sig -> sorted list of guards `g` under which `sig == 0` when `g == 0`.
    let mut zero_if_false_guards: FastMap<FlatSigId, Vec<FlatSigId>> = FastMap::default();
    for (&g, zeros) in &zero_when_guard_false {
        for &s in zeros {
            zero_if_false_guards.entry(s).or_default().push(g);
        }
    }
    for gs_list in zero_if_false_guards.values_mut() {
        gs_list.sort();
        gs_list.dedup();
    }

    // Enrich guard sets in O(|gs|): expand via `zero_if_false_guards` and `bitand_by_op` worklist.
    let enrich_guards = |gs: &mut FastSet<FlatSigId>| {
        if gs.is_empty() {
            return;
        }
        let mut work: Vec<FlatSigId> = gs.iter().copied().collect();
        while let Some(s) = work.pop() {
            if let Some(glist) = zero_if_false_guards.get(&s) {
                for &g in glist {
                    if gs.insert(g) {
                        work.push(g);
                    }
                }
            }
            if let Some(pairs) = bitand_by_op.get(&s) {
                for &(g, other) in pairs {
                    if gs.contains(&other) && gs.insert(g) {
                        work.push(g);
                    }
                }
            }
        }
    };
    use_guards.collapse_all(&enrich_guards);

    // 2. Walk `pre_nodes` in REVERSE topological order to compute:
    //    - dead local signals (no uses at all!)
    //    - effective guard intersection per signal/node!
    let mut dead_sigs: HashSet<FlatSigId> = HashSet::new();
    let mut node_guards: HashMap<CombNode, Vec<FlatSigId>> = HashMap::new();

    for (pos, &node) in pre_nodes.iter().enumerate().rev() {
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        ws.sort_unstable_by_key(|s| s.0);
        ws.dedup();

        // Check if EVERY signal written by this node has ZERO uses anywhere!
        let all_unused = !ws.is_empty() && ws.iter().all(|s| !use_guards.contains_key(s));
        if all_unused {
            for s in ws {
                dead_sigs.insert(s);
            }
            continue;
        }

        let is_submod_proxy = matches!(
            node,
            CombNode::CombBlock(bi) if flat.submodule_eval_blocks.contains_key(&bi)
        );
        // Compute intersection of collapsed guard sets across all used written signals.
        let mut common: Option<FastSet<FlatSigId>> = None;
        for &s in &ws {
            if let Some(site_opt) = use_guards.get_collapsed(&s) {
                match site_opt {
                    None => {
                        common = Some(FastSet::default());
                        break;
                    }
                    Some(site) => {
                        common = Some(match common {
                            None => site.clone(),
                            Some(mut prev) => {
                                prev.retain(|x| site.contains(x));
                                prev
                            }
                        });
                        if common.as_ref().is_some_and(FastSet::is_empty) {
                            break;
                        }
                    }
                }
            }
        }
        let mut eff_guards = common.unwrap_or_default();

        // Also add any guard `g` for which ALL written signals of this node are provably 0 when `g == 0`!
        if !is_submod_proxy
            && let Some((&first_w, rest_ws)) = ws.split_first()
            && let Some(cands) = zero_if_false_guards.get(&first_w)
        {
            for &g in cands {
                if !ws.contains(&g)
                    && rest_ws.iter().all(|s| {
                        zero_when_guard_false
                            .get(&g)
                            .is_some_and(|zeros| zeros.contains(s))
                    })
                {
                    eff_guards.insert(g);
                }
            }
        }
        // Filter out any guard `g` that is NOT available strictly before `pos`, is wider than 64 bits,
        // is an uncached wire/output omitted from `pre_nodes`, or is written by this node.
        let is_valid_guard = |g: &FlatSigId| {
            !ws.contains(g)
                && !non_scalar_regs.contains(g)
                && (1..=64).contains(&flat.signal(*g).width)
                && match sig_def_pos.get(g) {
                    Some(&gpos) => gpos < pos,
                    None => match flat.signal(*g).kind {
                        SignalKind::Wire => cached_state_wires.contains(g),
                        SignalKind::PortOutput => cached_state_outputs.contains(g),
                        SignalKind::PortInput | SignalKind::Reg => true,
                    },
                }
        };
        eff_guards.retain(is_valid_guard);
        enrich_guards(&mut eff_guards);
        eff_guards.retain(is_valid_guard);

        // Build a minimal, deterministically-ordered nested guard stack from `eff_guards`:
        // drop components implied by a combined guard (e.g. drop `a, b` if `g = a & b` is present,
        // and drop `src` if `g = red_or(src)` is present).
        if !eff_guards.is_empty() {
            let mut sorted_eff: Vec<FlatSigId> = eff_guards.iter().copied().collect();
            sorted_eff.sort_unstable_by_key(|s| s.0);
            let mut pruned = eff_guards;
            for &g in &sorted_eff {
                if let Some(pairs) = bitand_by_dst.get(&g)
                    && pruned.contains(&g)
                {
                    for &(l, r) in pairs {
                        pruned.remove(&l);
                        pruned.remove(&r);
                    }
                }
            }
            for &g in &sorted_eff {
                if let Some(srcs) = red_or_src_by_dst.get(&g)
                    && pruned.contains(&g)
                {
                    for &src in srcs {
                        pruned.remove(&src);
                        if let Some(aliases) = wire_aliases_by_src.get(&src) {
                            for &dst in aliases {
                                pruned.remove(&dst);
                            }
                        }
                    }
                }
            }
            let mut ordered: Vec<FlatSigId> = pruned.into_iter().collect();
            ordered.sort_by_key(|g| {
                let def_ord = sig_def_pos.get(g).map(|&p| p + 1).unwrap_or(0);
                (def_ord, !cand_guard_set.contains(g), g.0)
            });
            // Cap nesting depth at 5 to avoid over-nesting while retaining full scalar + wire guard stacks.
            if ordered.len() > 5 {
                let last = ordered[ordered.len() - 1];
                ordered.truncate(4);
                ordered.push(last);
            }
            // Mark every chosen guard as used under its enclosing prefix so it is never pruned dead.
            let mut prefix = FastSet::default();
            for &g in &ordered {
                use_guards.push_collapsed(g, &prefix, false, &enrich_guards);
                prefix.insert(g);
            }
            node_guards.insert(node, ordered);
        }

        // Propagate ONLY runtime-checked guards (`node_guards[node]`, enriched via `zero_if_false_guards`)
        // to this node's input reads so `external_sig_guards` and earlier nodes stay 100% sound.
        let mut actual_guards: FastSet<FlatSigId> = node_guards
            .get(&node)
            .map(|gs| gs.iter().copied().collect())
            .unwrap_or_default();
        if !actual_guards.is_empty() {
            enrich_guards(&mut actual_guards);
        }
        match node {
            CombNode::Assign(ai) => {
                collect_expr_guarded_reads_walk(
                    &flat.assigns[ai].rhs,
                    &actual_guards,
                    true,
                    &mut use_guards,
                    &enrich_guards,
                );
            }
            CombNode::MemoryRead { memory, .. } => {
                if !flat.memories[memory].synchronous {
                    use_guards.push_collapsed(
                        flat.memories[memory].raddr,
                        &actual_guards,
                        true,
                        &enrich_guards,
                    );
                }
            }
            CombNode::CombBlock(bi) => {
                visit_stmt_sig_io(
                    &flat.comb_blocks[bi].stmts,
                    &mut |_| {},
                    &mut |r| {
                        use_guards.push_collapsed(r, &actual_guards, true, &enrich_guards);
                    },
                );
            }
        }
    }

    let mut external_sig_guards: HashMap<FlatSigId, HashSet<FlatSigId>> = HashMap::new();
    for &s in cached_state_wires {
        if let Some(site_opt) = use_guards.get_collapsed(&s) {
            let hs: HashSet<FlatSigId> = match site_opt {
                None => HashSet::new(),
                Some(fs) => fs.iter().copied().collect(),
            };
            external_sig_guards.insert(s, hs);
        }
    }

    PreSeqGuardPlan {
        dead_sigs,
        node_guards,
        zero_when_guard_false,
        external_sig_guards,
    }
}

fn collect_reg_guard_cands(expr: &Expr, flat: &FlatDesign, out: &mut HashSet<FlatSigId>) {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Slice { operand, .. } => {
                if let Expr::Signal { id, width } = operand.as_ref()
                    && (1..=64).contains(width)
                    && flat.signal(FlatSigId(id.0)).kind == SignalKind::Reg
                {
                    out.insert(FlatSigId(id.0));
                }
                stack.push(operand);
            }
            Expr::Unary { op, operand, .. } => {
                if *op == UnaryOp::RedOr
                    && let Expr::Signal { id, width } = operand.as_ref()
                    && (1..=64).contains(width)
                    && flat.signal(FlatSigId(id.0)).kind == SignalKind::Reg
                {
                    out.insert(FlatSigId(id.0));
                }
                stack.push(operand);
            }
            Expr::Binary { op, lhs, rhs, .. } => {
                if *op == BinaryOp::BitAnd {
                    for side in [lhs.as_ref(), rhs.as_ref()] {
                        if let Expr::Signal { id, width } = side
                            && (1..=64).contains(width)
                            && flat.signal(FlatSigId(id.0)).kind == SignalKind::Reg
                        {
                            out.insert(FlatSigId(id.0));
                        }
                    }
                }
                stack.push(rhs);
                stack.push(lhs);
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                visit_positive_guard_sigs(cond, &mut |sig| {
                    let fs = flat.signal(sig);
                    if fs.kind == SignalKind::Reg && (1..=64).contains(&fs.width) {
                        out.insert(sig);
                    }
                });
                stack.push(else_val);
                stack.push(then_val);
                stack.push(cond);
            }
            Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(operand),
            Expr::Concat { parts, .. } => stack.extend(parts.iter().rev()),
            Expr::Select {
                index, elements, ..
            } => {
                stack.extend(elements.iter().rev());
                stack.push(index);
            }
            Expr::Const(_) | Expr::Signal { .. } => {}
        }
    }
}

fn collect_stmt_reg_guard_cands(stmts: &[Stmt], flat: &FlatDesign, out: &mut HashSet<FlatSigId>) {
    let mut stack = vec![stmts];
    while let Some(cur) = stack.pop() {
        for stmt in cur {
            match stmt {
                Stmt::Assign { rhs, .. } => collect_reg_guard_cands(rhs, flat, out),
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    collect_reg_guard_cands(cond, flat, out);
                    stack.push(else_stmts);
                    stack.push(then_stmts);
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    collect_reg_guard_cands(scrutinee, flat, out);
                    stack.push(default);
                    for it in items.iter().rev() {
                        stack.push(&it.stmts);
                    }
                }
            }
        }
    }
}

fn collect_expr_guarded_reads(
    expr: &Expr,
    gs: &FastSet<FlatSigId>,
    ug: &mut GuardUseTable,
) {
    let mut cur = expr;
    loop {
        match cur {
            Expr::Const(_) => return,
            Expr::Signal { id, .. } => {
                ug.push_raw(FlatSigId(id.0), gs);
                return;
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                collect_expr_guarded_reads(cond, gs, ug);
                let mut then_g = gs.clone();
                visit_positive_guard_sigs(cond, &mut |sig| {
                    then_g.insert(sig);
                });
                collect_expr_guarded_reads(then_val, &then_g, ug);
                cur = else_val;
            }
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => {
                cur = operand;
            }
            Expr::Binary { op, lhs, rhs, .. } => {
                if *op == BinaryOp::BitOr
                    && let Some(oh) = match_select_onehot(cur)
                    && oh.mask_lo == 0
                    && oh.count == oh.mask_w
                    && oh.mask_w <= 64
                {
                    ug.push_raw(oh.mask_sig, gs);
                    let mut base_g = gs.clone();
                    base_g.insert(oh.mask_sig);
                    ug.push_raw(oh.base_sig, &base_g);
                    return;
                }
                collect_expr_guarded_reads(lhs, gs, ug);
                cur = rhs;
            }
            Expr::Concat { parts, .. } => {
                for p in parts {
                    collect_expr_guarded_reads(p, gs, ug);
                }
                return;
            }
            Expr::Select {
                index, elements, ..
            } => {
                collect_expr_guarded_reads(index, gs, ug);
                for el in elements {
                    collect_expr_guarded_reads(el, gs, ug);
                }
                return;
            }
        }
    }
}

fn collect_expr_guarded_reads_walk(
    expr: &Expr,
    gs: &FastSet<FlatSigId>,
    already_enriched: bool,
    ug: &mut GuardUseTable,
    enrich: &impl Fn(&mut FastSet<FlatSigId>),
) {
    let mut cur = expr;
    loop {
        match cur {
            Expr::Const(_) => return,
            Expr::Signal { id, .. } => {
                ug.push_collapsed(FlatSigId(id.0), gs, already_enriched, enrich);
                return;
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                collect_expr_guarded_reads_walk(cond, gs, already_enriched, ug, enrich);
                let mut then_g = gs.clone();
                let mut changed = false;
                visit_positive_guard_sigs(cond, &mut |sig| {
                    if then_g.insert(sig) {
                        changed = true;
                    }
                });
                collect_expr_guarded_reads_walk(
                    then_val,
                    &then_g,
                    already_enriched && !changed,
                    ug,
                    enrich,
                );
                cur = else_val;
            }
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => {
                cur = operand;
            }
            Expr::Binary { op, lhs, rhs, .. } => {
                if *op == BinaryOp::BitOr
                    && let Some(oh) = match_select_onehot(cur)
                    && oh.mask_lo == 0
                    && oh.count == oh.mask_w
                    && oh.mask_w <= 64
                {
                    ug.push_collapsed(oh.mask_sig, gs, already_enriched, enrich);
                    let mut base_g = gs.clone();
                    let added = base_g.insert(oh.mask_sig);
                    ug.push_collapsed(oh.base_sig, &base_g, already_enriched && !added, enrich);
                    return;
                }
                collect_expr_guarded_reads_walk(lhs, gs, already_enriched, ug, enrich);
                cur = rhs;
            }
            Expr::Concat { parts, .. } => {
                for p in parts {
                    collect_expr_guarded_reads_walk(p, gs, already_enriched, ug, enrich);
                }
                return;
            }
            Expr::Select {
                index, elements, ..
            } => {
                collect_expr_guarded_reads_walk(index, gs, already_enriched, ug, enrich);
                for el in elements {
                    collect_expr_guarded_reads_walk(el, gs, already_enriched, ug, enrich);
                }
                return;
            }
        }
    }
}

fn record_concat_bit_sources(
    dst: FlatSigId,
    base_lo: u32,
    expr: &Expr,
    out: &mut FastMap<(FlatSigId, u32), FlatSigId>,
) {
    let w = expr.width();
    if w == 0 {
        return;
    }
    match expr {
        Expr::Signal { id, .. } if w == 1 => {
            out.insert((dst, base_lo), FlatSigId(id.0));
        }
        Expr::Slice { operand, hi, lo } if hi == lo => {
            if let Expr::Signal { id, .. } = operand.as_ref() {
                out.insert((dst, base_lo), FlatSigId(id.0));
            }
        }
        Expr::Concat { parts, .. } => {
            // Parts are MSB-first.
            let mut offset = base_lo + w;
            for p in parts {
                let pw = p.width();
                offset -= pw;
                record_concat_bit_sources(dst, offset, p, out);
            }
        }
        _ => {}
    }
}

fn resolve_bit_source(
    mut sig: FlatSigId,
    bit: u32,
    wire_alias_src: &FastMap<FlatSigId, FlatSigId>,
    bit_source_map: &FastMap<(FlatSigId, u32), FlatSigId>,
) -> Option<FlatSigId> {
    for _ in 0..8 {
        if let Some(&src) = bit_source_map.get(&(sig, bit)) {
            return Some(src);
        }
        let Some(&next) = wire_alias_src.get(&sig) else {
            break;
        };
        sig = next;
    }
    None
}

fn collect_expr_bit_sources(
    expr: &Expr,
    wire_alias_src: &FastMap<FlatSigId, FlatSigId>,
    bit_source_map: &FastMap<(FlatSigId, u32), FlatSigId>,
    out: &mut FastSet<FlatSigId>,
) {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) | Expr::Signal { .. } => {}
            Expr::Slice { operand, hi, lo } => {
                if hi == lo
                    && let Expr::Signal { id, .. } = operand.as_ref()
                    && let Some(src) =
                        resolve_bit_source(FlatSigId(id.0), *lo, wire_alias_src, bit_source_map)
                {
                    out.insert(src);
                }
                stack.push(operand);
            }
            Expr::Unary { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(operand),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(lhs);
                stack.push(rhs);
            }
            Expr::Concat { parts, .. } => stack.extend(parts.iter()),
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
                stack.extend(elements.iter());
            }
        }
    }
}

fn collect_stmt_bit_sources(
    stmts: &[Stmt],
    wire_alias_src: &FastMap<FlatSigId, FlatSigId>,
    bit_source_map: &FastMap<(FlatSigId, u32), FlatSigId>,
    out: &mut FastSet<FlatSigId>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { rhs, .. } => {
                collect_expr_bit_sources(rhs, wire_alias_src, bit_source_map, out);
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_expr_bit_sources(cond, wire_alias_src, bit_source_map, out);
                collect_stmt_bit_sources(then_stmts, wire_alias_src, bit_source_map, out);
                collect_stmt_bit_sources(else_stmts, wire_alias_src, bit_source_map, out);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                collect_expr_bit_sources(scrutinee, wire_alias_src, bit_source_map, out);
                for it in items {
                    collect_stmt_bit_sources(&it.stmts, wire_alias_src, bit_source_map, out);
                }
                collect_stmt_bit_sources(default, wire_alias_src, bit_source_map, out);
            }
        }
    }
}

fn collect_stmts_nonzero_writes(
    stmts: &[Stmt],
    zeros: &FastSet<FlatSigId>,
    wire_alias_src: &FastMap<FlatSigId, FlatSigId>,
    bit_source_map: &FastMap<(FlatSigId, u32), FlatSigId>,
    nonzero: &mut FastSet<FlatSigId>,
) {
    let mut stack: Vec<&[Stmt]> = vec![stmts];
    while let Some(cur) = stack.pop() {
        for stmt in cur {
            match stmt {
                Stmt::Assign { lhs, rhs } => {
                    let dst = FlatSigId(lhs.signal().0);
                    if !nonzero.contains(&dst)
                        && !expr_is_zero_when(rhs, zeros, wire_alias_src, bit_source_map)
                    {
                        nonzero.insert(dst);
                    }
                }
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    if expr_is_zero_when(cond, zeros, wire_alias_src, bit_source_map) {
                        if !else_stmts.is_empty() {
                            stack.push(else_stmts);
                        }
                    } else {
                        if !then_stmts.is_empty() {
                            stack.push(then_stmts);
                        }
                        if !else_stmts.is_empty() {
                            stack.push(else_stmts);
                        }
                    }
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    if expr_is_zero_when(scrutinee, zeros, wire_alias_src, bit_source_map) {
                        if let Some(zero_item) = items
                            .iter()
                            .find(|it| it.patterns.iter().any(|p| p.as_u128() == Some(0)))
                        {
                            if !zero_item.stmts.is_empty() {
                                stack.push(&zero_item.stmts);
                            }
                        } else if !default.is_empty() {
                            stack.push(default);
                        }
                    } else {
                        for it in items {
                            if !it.stmts.is_empty() {
                                stack.push(&it.stmts);
                            }
                        }
                        if !default.is_empty() {
                            stack.push(default);
                        }
                    }
                }
            }
        }
    }
}

fn expr_is_zero_when(
    expr: &Expr,
    zeros: &FastSet<FlatSigId>,
    wire_alias_src: &FastMap<FlatSigId, FlatSigId>,
    bit_source_map: &FastMap<(FlatSigId, u32), FlatSigId>,
) -> bool {
    let mut cur = expr;
    loop {
        match cur {
            Expr::Const(c) => return !c.bits.bytes().any(|b| b != b'0'),
            Expr::Signal { id, .. } => return zeros.contains(&FlatSigId(id.0)),
            Expr::Slice { operand, hi, lo } => {
                if hi == lo
                    && let Expr::Signal { id, .. } = operand.as_ref()
                    && let Some(src) =
                        resolve_bit_source(FlatSigId(id.0), *lo, wire_alias_src, bit_source_map)
                    && zeros.contains(&src)
                {
                    return true;
                }
                cur = operand;
            }
            Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. }
            | Expr::Repeat { operand, .. } => {
                cur = operand;
            }
            Expr::Unary { op, operand, .. } => match op {
                UnaryOp::RedOr | UnaryOp::RedAnd | UnaryOp::RedXor => {
                    cur = operand;
                }
                UnaryOp::BitNot | UnaryOp::LogNot => return false,
            },
            Expr::Concat { parts, .. } => {
                return parts
                    .iter()
                    .all(|p| expr_is_zero_when(p, zeros, wire_alias_src, bit_source_map));
            }
            Expr::Binary { op, lhs, rhs, .. } => match op {
                BinaryOp::BitAnd | BinaryOp::Mul => {
                    return expr_is_zero_when(lhs, zeros, wire_alias_src, bit_source_map)
                        || expr_is_zero_when(rhs, zeros, wire_alias_src, bit_source_map);
                }
                BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Add | BinaryOp::Sub => {
                    if !expr_is_zero_when(lhs, zeros, wire_alias_src, bit_source_map) {
                        return false;
                    }
                    cur = rhs;
                }
                BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => {
                    cur = lhs;
                }
                _ => return false,
            },
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                if let Some(pe) = match_priority_encode(cur) {
                    cur = pe.operand;
                    continue;
                }
                if expr_is_zero_when(cond, zeros, wire_alias_src, bit_source_map) {
                    cur = else_val;
                } else {
                    if !expr_is_zero_when(then_val, zeros, wire_alias_src, bit_source_map) {
                        return false;
                    }
                    cur = else_val;
                }
            }
            Expr::Select {
                index, elements, ..
            } => {
                let _ = index;
                return elements
                    .iter()
                    .all(|e| expr_is_zero_when(e, zeros, wire_alias_src, bit_source_map));
            }
        }
    }
}

/// Walks `stmts` mirroring `emit_stmts_with_seq_opt` so every read is attributed to its actual
/// runtime guard conjunction (including guards created by `IndexedAction` compression!).
fn collect_seq_guarded_reads(
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    in_scope_wires: &HashSet<FlatSigId>,
    cur_guards: &FastSet<FlatSigId>,
    tracker: &mut SeqMutTracker<'_>,
    use_guards: &mut GuardUseTable,
) {
    let record_expr = |e: &Expr, gs: &FastSet<FlatSigId>, ug: &mut GuardUseTable| {
        visit_expr_sigs(e, |s| ug.push_raw(s, gs));
    };

    let mut idx = 0usize;
    while idx < stmts.len() {
        if let Some((consumed, sig, _, _, _, _, idx_expr, rhs_expr)) =
            crate::patterns::match_decoded_slice_writes(&stmts[idx..])
        {
            collect_expr_guarded_reads(idx_expr, cur_guards, use_guards);
            collect_expr_guarded_reads(rhs_expr, cur_guards, use_guards);
            tracker.record_sig(sig);
            idx += consumed;
            continue;
        }
        if let Some((consumed, action)) = crate::seq_opt::match_indexed_seq_run(
            &stmts[idx..],
            wire_defs,
            guaranteed_onehot,
            flat,
            in_scope_wires,
        ) && action_safe_at_pos(&stmts[idx..idx + consumed], &action, tracker, flat)
        {
            collect_action_guarded_reads(&action, cur_guards, use_guards);
            tracker.record_action(&action);
            idx += consumed;
            continue;
        }
        let stmt = &stmts[idx];
        idx += 1;
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                collect_expr_guarded_reads(rhs, cur_guards, use_guards);
                tracker.record_sig(FlatSigId(lhs.signal().0));
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                // `emit_cond_bool` emits 1-bit `BitAnd` conjuncts with C++ short-circuit `&&`,
                // so earlier positive guard signals in `cond` guard later conjuncts as well as `then_stmts`!
                let mut conjuncts = Vec::new();
                flatten_bitand_ref(cond, &mut conjuncts);
                let mut then_g = cur_guards.clone();
                for c in conjuncts {
                    collect_expr_guarded_reads(c, &then_g, use_guards);
                    visit_positive_guard_sigs(c, &mut |sig| {
                        then_g.insert(sig);
                    });
                }
                if else_stmts.is_empty() {
                    collect_seq_guarded_reads(
                        then_stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        &then_g,
                        tracker,
                        use_guards,
                    );
                } else {
                    let cp = tracker.checkpoint();
                    collect_seq_guarded_reads(
                        then_stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        &then_g,
                        tracker,
                        use_guards,
                    );
                    let then_delta = tracker.rollback_delta(cp);
                    collect_seq_guarded_reads(
                        else_stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        cur_guards,
                        tracker,
                        use_guards,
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
                record_expr(scrutinee, cur_guards, use_guards);
                let mut arm_added = Vec::new();
                for item in items {
                    let acp = tracker.checkpoint();
                    collect_seq_guarded_reads(
                        &item.stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        cur_guards,
                        tracker,
                        use_guards,
                    );
                    arm_added.extend(tracker.rollback_delta(acp));
                }
                if !default.is_empty() {
                    collect_seq_guarded_reads(
                        default,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        in_scope_wires,
                        cur_guards,
                        tracker,
                        use_guards,
                    );
                }
                tracker.reapply(&arm_added);
            }
        }
    }
}

fn flatten_bitand_ref<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        op: BinaryOp::BitAnd,
        lhs,
        rhs,
        width: 1,
    } = expr
    {
        flatten_bitand_ref(lhs, out);
        flatten_bitand_ref(rhs, out);
    } else {
        out.push(expr);
    }
}

fn visit_positive_guard_sigs(expr: &Expr, f: &mut impl FnMut(FlatSigId)) {
    match expr {
        Expr::Signal { id, .. } => f(FlatSigId(id.0)),
        Expr::Slice { operand, .. }
        | Expr::Unary {
            op: UnaryOp::RedOr,
            operand,
            ..
        } => visit_positive_guard_sigs(operand, f),
        Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs,
            rhs,
            ..
        } => {
            visit_positive_guard_sigs(lhs, f);
            visit_positive_guard_sigs(rhs, f);
        }
        _ => {}
    }
}

pub(crate) fn collect_positive_guard_sigs(expr: &Expr, out: &mut HashSet<FlatSigId>) {
    visit_positive_guard_sigs(expr, &mut |sig| {
        out.insert(sig);
    });
}

fn collect_indexed_expr_reads(
    ie: &IndexedExpr,
    gs: &FastSet<FlatSigId>,
    ug: &mut GuardUseTable,
) {
    match ie {
        IndexedExpr::Invariant(e) => {
            visit_expr_sigs(e, |s| ug.push_raw(s, gs));
        }
        IndexedExpr::StridedSlice { sig, .. } => {
            ug.push_raw(*sig, gs);
        }
        IndexedExpr::Unary { operand, .. } => {
            collect_indexed_expr_reads(operand, gs, ug);
        }
        IndexedExpr::Binary { lhs, rhs, .. } => {
            collect_indexed_expr_reads(lhs, gs, ug);
            collect_indexed_expr_reads(rhs, gs, ug);
        }
    }
}

fn collect_indexed_stmts_reads(
    stmts: &[IndexedStmt],
    gs: &FastSet<FlatSigId>,
    ug: &mut GuardUseTable,
) {
    for s in stmts {
        match s {
            IndexedStmt::Write(w) => {
                collect_indexed_expr_reads(&w.rhs, gs, ug);
            }
            IndexedStmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_indexed_expr_reads(cond, gs, ug);
                let mut then_g = gs.clone();
                if let IndexedExpr::Invariant(e) = cond {
                    visit_positive_guard_sigs(e, &mut |sig| {
                        then_g.insert(sig);
                    });
                }
                collect_indexed_stmts_reads(then_stmts, &then_g, ug);
                collect_indexed_stmts_reads(else_stmts, gs, ug);
            }
        }
    }
}

fn collect_or_term_reads(
    term: &OrMaskTerm,
    cur_guards: &FastSet<FlatSigId>,
    ug: &mut GuardUseTable,
) {
    let record_expr = |e: &Expr, gs: &FastSet<FlatSigId>, ug: &mut GuardUseTable| {
        visit_expr_sigs(e, |s| ug.push_raw(s, gs));
    };
    let mut term_g = cur_guards.clone();
    match term {
        OrMaskTerm::MaskSlice {
            sig, inv_guards, ..
        } => {
            for g in inv_guards {
                record_expr(g, &term_g, ug);
                visit_positive_guard_sigs(g, &mut |s| {
                    term_g.insert(s);
                });
            }
            ug.push_raw(*sig, &term_g);
        }
        OrMaskTerm::SingleIndexEq {
            idx_expr,
            inv_guards,
        } => {
            for g in inv_guards {
                record_expr(g, &term_g, ug);
                visit_positive_guard_sigs(g, &mut |s| {
                    term_g.insert(s);
                });
            }
            record_expr(idx_expr, &term_g, ug);
        }
    }
}

fn collect_action_guarded_reads(
    action: &IndexedAction,
    cur_guards: &FastSet<FlatSigId>,
    ug: &mut GuardUseTable,
) {
    let record_expr = |e: &Expr, gs: &FastSet<FlatSigId>, ug: &mut GuardUseTable| {
        visit_expr_sigs(e, |s| ug.push_raw(s, gs));
    };
    match action {
        IndexedAction::BitmaskConstUpdate { or_terms, .. } => {
            for term in or_terms {
                collect_or_term_reads(term, cur_guards, ug);
            }
        }
        IndexedAction::OneHotBitAssign {
            inv_guards,
            idx_expr,
            ..
        } => {
            for g in inv_guards {
                record_expr(g, cur_guards, ug);
            }
            record_expr(idx_expr, cur_guards, ug);
        }
        IndexedAction::MaskedWrite { write, .. } => {
            collect_indexed_expr_reads(&write.rhs, cur_guards, ug);
        }
        IndexedAction::MultiPortOneHotWrite { matrix, select, .. } => {
            for p in &matrix.ports {
                record_expr(&p.en, cur_guards, ug);
                let mut port_g = cur_guards.clone();
                visit_positive_guard_sigs(&p.en, &mut |s| {
                    port_g.insert(s);
                });
                record_expr(&p.dst, &port_g, ug);
                ug.push_raw(select.base_sig, &port_g);
            }
        }
        IndexedAction::Guarded {
            guard,
            then_stmts,
            then_actions,
            else_actions,
            ..
        } => {
            let mut body_g = cur_guards.clone();
            match guard {
                IndexedGuard::SingleIndex {
                    idx_expr,
                    inv_guards,
                    slot_guards,
                } => {
                    // C++ short-circuit `&&` evaluates `inv_guards` left-to-right, so earlier
                    // positive guard signals (like `fetch_valid && c_room`) guard later ones
                    // (like `w_dest != 0`) as well as `idx_expr`, `slot_guards`, and `then_writes`.
                    for g in inv_guards {
                        record_expr(g, &body_g, ug);
                        visit_positive_guard_sigs(g, &mut |s| {
                            body_g.insert(s);
                        });
                    }
                    record_expr(idx_expr, &body_g, ug);
                    for sg in slot_guards {
                        collect_indexed_expr_reads(sg, &body_g, ug);
                    }
                }
                IndexedGuard::OneHotMask {
                    mask_sig,
                    inv_guards,
                    slot_guards,
                    ..
                } => {
                    ug.push_raw(*mask_sig, cur_guards);
                    body_g.insert(*mask_sig);
                    for g in inv_guards {
                        record_expr(g, cur_guards, ug);
                        visit_positive_guard_sigs(g, &mut |s| {
                            body_g.insert(s);
                        });
                    }
                    for sg in slot_guards {
                        collect_indexed_expr_reads(sg, &body_g, ug);
                    }
                }
                IndexedGuard::BitmaskScan {
                    mask_sig,
                    inv_guards,
                    slot_guards,
                    ..
                } => {
                    for g in inv_guards {
                        record_expr(g, &body_g, ug);
                        visit_positive_guard_sigs(g, &mut |s| {
                            body_g.insert(s);
                        });
                    }
                    ug.push_raw(*mask_sig, &body_g);
                    body_g.insert(*mask_sig);
                    for sg in slot_guards {
                        collect_indexed_expr_reads(sg, &body_g, ug);
                    }
                }
                IndexedGuard::OrMask {
                    or_terms,
                    inv_guards,
                    slot_guards,
                } => {
                    for g in inv_guards {
                        record_expr(g, &body_g, ug);
                        visit_positive_guard_sigs(g, &mut |s| {
                            body_g.insert(s);
                        });
                    }
                    for term in or_terms {
                        collect_or_term_reads(term, &body_g, ug);
                    }
                    for sg in slot_guards {
                        collect_indexed_expr_reads(sg, &body_g, ug);
                    }
                }
            }
            collect_indexed_stmts_reads(then_stmts, &body_g, ug);
            for ta in then_actions {
                collect_action_guarded_reads(ta, &body_g, ug);
            }
            for ea in else_actions {
                collect_action_guarded_reads(ea, cur_guards, ug);
            }
        }
    }
}

// ============================================================================
// 5C: Single-Consumer Case-Arm Sinking (nested switches & per-opcode expressions)
// ============================================================================

/// Plan for sinking single-consumer local `CombNode`s directly into the specific `Stmt::Case`
/// arm(s) that read them (e.g. decoder sub-switches and immediate unpackers inside `case opcode`).
#[derive(Debug, Default)]
pub struct CaseSinkPlan {
    /// Nodes absorbed into an enclosing `Stmt::Case` arm (skip at top level).
    pub sunk_nodes: HashSet<CombNode>,
    /// `(case_comb_node, arm_idx) -> ordered prefix nodes` to emit at the start of that arm
    /// (`arm_idx == items.len()` denotes the `default` arm).
    pub arm_prefix_nodes: HashMap<(CombNode, usize), Vec<CombNode>>,
}

/// Identifies local single-writer `CombNode`s whose sole consumer is one (or up to 3 for simple
/// `Assign`s) arm(s) of a `Stmt::Case` `CombBlock`, sinking them lazily into those arms.
pub fn find_case_sinks(
    nodes: &[CombNode],
    external_uses: &HashSet<FlatSigId>,
    skip_nodes: &HashSet<CombNode>,
    flat: &FlatDesign,
) -> CaseSinkPlan {
    let mut plan = CaseSinkPlan::default();
    let mut node_pos: HashMap<CombNode, usize> = HashMap::new();
    let mut writer_count: HashMap<FlatSigId, usize> = HashMap::new();
    let mut max_write_pos: HashMap<FlatSigId, usize> = HashMap::new();
    let mut consumers: HashMap<FlatSigId, Vec<CombNode>> = HashMap::new();

    for (pos, &node) in nodes.iter().enumerate() {
        if skip_nodes.contains(&node) {
            continue;
        }
        node_pos.insert(node, pos);
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        ws.sort();
        ws.dedup();
        for &w in &ws {
            *writer_count.entry(w).or_insert(0) += 1;
            max_write_pos
                .entry(w)
                .and_modify(|p| *p = (*p).max(pos))
                .or_insert(pos);
        }
        let mut rs = HashSet::new();
        collect_comb_node_read_sigs(node, flat, &mut rs);
        for r in rs {
            consumers.entry(r).or_default().push(node);
        }
    }

    let mut case_arm_readers: HashMap<CombNode, HashMap<FlatSigId, Vec<usize>>> = HashMap::new();
    let mut case_scrut_reads: HashMap<CombNode, HashSet<FlatSigId>> = HashMap::new();

    for (pos, &node) in nodes.iter().enumerate() {
        if skip_nodes.contains(&node)
            || matches!(node, CombNode::MemoryRead { .. })
            || matches!(node, CombNode::CombBlock(bi) if flat.submodule_eval_blocks.contains_key(&bi))
        {
            continue;
        }
        if let CombNode::Assign(ai) = node
            && !matches!(flat.assigns[ai].lhs, LValue::Whole { .. })
        {
            continue;
        }
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        ws.sort();
        ws.dedup();
        if ws.len() != 1 {
            continue;
        }
        let w = ws[0];
        if writer_count.get(&w) != Some(&1)
            || external_uses.contains(&w)
            || flat.signal(w).kind != SignalKind::Wire
        {
            continue;
        }
        let Some(cons) = consumers.get(&w) else {
            continue;
        };
        if cons.len() != 1 {
            continue;
        }
        let target = cons[0];
        let Some(&target_pos) = node_pos.get(&target) else {
            continue;
        };
        if pos >= target_pos {
            continue;
        }
        let CombNode::CombBlock(bi) = target else {
            continue;
        };
        if flat.submodule_eval_blocks.contains_key(&bi) {
            continue;
        }
        let cb = &flat.comb_blocks[bi];
        if cb.stmts.len() != 1 {
            continue;
        }
        let Stmt::Case {
            scrutinee,
            items,
            default,
            ..
        } = &cb.stmts[0]
        else {
            continue;
        };
        if scrutinee.width() > 64 {
            continue;
        }
        // Keep 1-bit 2-arm branchless ternary fast path untouched.
        if scrutinee.width() == 1 && items.len() == 2 && default.is_empty() {
            continue;
        }
        if !case_scrut_reads.contains_key(&target) {
            let mut scrut_reads = HashSet::new();
            collect_expr_sigs(scrutinee, &mut scrut_reads);
            case_scrut_reads.insert(target, scrut_reads);
            let mut arm_map: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
            let mut aw = HashSet::new();
            let mut ar = HashSet::new();
            for (arm_idx, item) in items.iter().enumerate() {
                aw.clear();
                ar.clear();
                collect_stmt_sig_io(&item.stmts, &mut aw, &mut ar);
                for &sig in &ar {
                    arm_map.entry(sig).or_default().push(arm_idx);
                }
            }
            if !default.is_empty() {
                aw.clear();
                ar.clear();
                collect_stmt_sig_io(default, &mut aw, &mut ar);
                for &sig in &ar {
                    arm_map.entry(sig).or_default().push(items.len());
                }
            }
            case_arm_readers.insert(target, arm_map);
        }
        if case_scrut_reads[&target].contains(&w) {
            continue;
        }

        // Look up pre-indexed case arms reading `w`.
        let Some(arms_reading_w) = case_arm_readers[&target].get(&w) else {
            continue;
        };
        // Zero duplication for CombBlocks (sub-switches); allow up to 3 arms for simple Assigns.
        let max_arms = match node {
            CombNode::Assign(_) => 3,
            CombNode::CombBlock(_) => 1,
            CombNode::MemoryRead { .. } => 0,
        };
        if arms_reading_w.len() > max_arms {
            continue;
        }

        // Soundness: ensure every signal read by `node` has no writer at or after `pos`.
        let mut node_reads = HashSet::new();
        collect_comb_node_read_sigs(node, flat, &mut node_reads);
        let reads_stable = node_reads
            .iter()
            .all(|r| max_write_pos.get(r).is_none_or(|&wp| wp < pos));
        if !reads_stable {
            continue;
        }

        plan.sunk_nodes.insert(node);
        for &arm_idx in arms_reading_w {
            plan.arm_prefix_nodes
                .entry((target, arm_idx))
                .or_default()
                .push(node);
        }
    }

    for prefix in plan.arm_prefix_nodes.values_mut() {
        prefix.sort_by_key(|n| node_pos.get(n).copied().unwrap_or(0));
    }
    plan
}

pub struct SchedItem<'a> {
    pub reads: HashSet<FlatSigId>,
    pub writes: Vec<FlatSigId>,
    pub guards: &'a [FlatSigId],
}

/// Topologically reorders arbitrary dependency items to cluster contiguous items sharing identical
/// guard prefixes while preserving all RAW, WAW, WAR, and guard-def orderings.
pub fn schedule_items_by_guard(items: &[SchedItem<'_>]) -> Vec<usize> {
    let k = items.len();
    if k <= 1 {
        return (0..k).collect();
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); k];
    let mut last_writer: HashMap<FlatSigId, usize> = HashMap::new();
    let mut readers_since_write: HashMap<FlatSigId, Vec<usize>> = HashMap::new();

    for (i, item) in items.iter().enumerate() {
        let mut rs = item.reads.clone();
        rs.extend(item.guards.iter().copied());
        let mut ws = item.writes.clone();
        ws.sort();
        ws.dedup();

        // RAW: latest earlier writer of a read signal (or guard) must precede `i`.
        for &r in &rs {
            if let Some(&w) = last_writer.get(&r)
                && w != i
            {
                adj[w].push(i);
            }
            readers_since_write.entry(r).or_default().push(i);
        }
        // WAW + WAR: `i` must follow the latest earlier writer of `w` AND any earlier reader since last write.
        for &w in &ws {
            if let Some(&prev_w) = last_writer.get(&w)
                && prev_w != i
            {
                adj[prev_w].push(i);
            }
            if let Some(rlist) = readers_since_write.remove(&w) {
                for prev_r in rlist {
                    if prev_r != i {
                        adj[prev_r].push(i);
                    }
                }
            }
            last_writer.insert(w, i);
        }
    }

    let mut indeg = vec![0usize; k];
    for edges in &mut adj {
        if edges.len() > 1 {
            edges.sort_unstable();
            edges.dedup();
        }
        for &v in edges.iter() {
            indeg[v] += 1;
        }
    }

    let mut guard_to_id: HashMap<&[FlatSigId], usize> = HashMap::new();
    let mut guard_slices: Vec<&[FlatSigId]> = Vec::new();
    let mut item_gid: Vec<usize> = Vec::with_capacity(k);
    for item in items {
        let gid = *guard_to_id.entry(item.guards).or_insert_with(|| {
            let id = guard_slices.len();
            guard_slices.push(item.guards);
            id
        });
        item_gid.push(gid);
    }
    let empty_gid = guard_to_id.get(&[][..]).copied();
    let mut buckets: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); guard_slices.len()];
    let mut active_by_first: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut ready_count = 0usize;
    for (i, &d) in indeg.iter().enumerate() {
        if d == 0 {
            let gid = item_gid[i];
            let was_empty = buckets[gid].is_empty();
            buckets[gid].insert(i);
            ready_count += 1;
            if was_empty && let Some(first) = guard_slices[gid].first() {
                active_by_first.entry(first.0).or_default().push(gid);
            }
        }
    }

    let pick_fallback = |buckets: &[BTreeSet<usize>],
                         active_by_first: &BTreeMap<u32, Vec<usize>>|
     -> (usize, usize) {
        if let Some(eg) = empty_gid
            && let Some(&u) = buckets[eg].first()
        {
            return (eg, u);
        }
        let (_, gids) = active_by_first
            .first_key_value()
            .expect("ready_count > 0 implies non-empty active bucket");
        let mut best: Option<(usize, usize, usize)> = None;
        for &gid in gids {
            let u = *buckets[gid].first().expect("active bucket is non-empty");
            let key = (guard_slices[gid].len(), u, gid);
            if best.is_none_or(|b| key < b) {
                best = Some(key);
            }
        }
        let (_, u, gid) = best.expect("active_by_first vec is non-empty");
        (gid, u)
    };

    let mut order = Vec::with_capacity(k);
    let mut cur_gid: Option<usize> = None;

    while ready_count > 0 {
        let (chosen_gid, chosen) = if let Some(cg) = cur_gid {
            if let Some(&u) = buckets[cg].first() {
                (cg, u)
            } else {
                let cur_guard = guard_slices[cg];
                let mut best: Option<(usize, usize, usize, usize, usize)> = None;
                if let Some(gids) = active_by_first.get(&cur_guard[0].0) {
                    for &gid in gids {
                        let gs = guard_slices[gid];
                        let lcp = cur_guard
                            .iter()
                            .zip(gs.iter())
                            .take_while(|(a, b)| a == b)
                            .count();
                        let u = *buckets[gid].first().expect("active bucket is non-empty");
                        let key = if lcp == cur_guard.len() {
                            (1, gs.len() - cur_guard.len(), gs.len(), u, gid)
                        } else {
                            (2, cur_guard.len() - lcp, gs.len(), u, gid)
                        };
                        if best.is_none_or(|b| key < b) {
                            best = Some(key);
                        }
                    }
                }
                if let Some((_, _, _, u, gid)) = best {
                    (gid, u)
                } else {
                    pick_fallback(&buckets, &active_by_first)
                }
            }
        } else {
            pick_fallback(&buckets, &active_by_first)
        };

        let popped = buckets[chosen_gid].pop_first();
        debug_assert_eq!(popped, Some(chosen));
        ready_count -= 1;
        if buckets[chosen_gid].is_empty()
            && let Some(first) = guard_slices[chosen_gid].first()
            && let std::collections::btree_map::Entry::Occupied(mut occ) =
                active_by_first.entry(first.0)
        {
            let vec = occ.get_mut();
            if let Some(pos) = vec.iter().position(|&g| g == chosen_gid) {
                vec.swap_remove(pos);
            }
            if vec.is_empty() {
                occ.remove();
            }
        }

        cur_gid = (!guard_slices[chosen_gid].is_empty()).then_some(chosen_gid);
        order.push(chosen);
        for &v in &adj[chosen] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                let vgid = item_gid[v];
                let was_empty = buckets[vgid].is_empty();
                buckets[vgid].insert(v);
                ready_count += 1;
                if was_empty && let Some(first) = guard_slices[vgid].first() {
                    active_by_first.entry(first.0).or_default().push(vgid);
                }
            }
        }
    }

    debug_assert_eq!(order.len(), k);
    order
}

/// Topologically reorders non-skipped combinational nodes to cluster contiguous nodes sharing
/// identical guard prefixes together while preserving all RAW, WAW, WAR, and guard-def orderings.
pub fn schedule_comb_nodes_by_guard(
    nodes: &[CombNode],
    node_guards: &HashMap<CombNode, Vec<FlatSigId>>,
    skip_nodes: &HashSet<CombNode>,
    flat: &FlatDesign,
) -> Vec<CombNode> {
    let active: Vec<CombNode> = nodes
        .iter()
        .copied()
        .filter(|n| !skip_nodes.contains(n))
        .collect();
    if active.len() <= 1 {
        return active;
    }
    let items: Vec<SchedItem<'_>> = active
        .iter()
        .map(|&node| {
            let mut reads = HashSet::new();
            collect_comb_node_read_sigs(node, flat, &mut reads);
            let mut writes = Vec::new();
            collect_comb_node_written(node, flat, &mut writes);
            let guards = node_guards.get(&node).map(Vec::as_slice).unwrap_or(&[]);
            SchedItem {
                reads,
                writes,
                guards,
            }
        })
        .collect();
    schedule_items_by_guard(&items)
        .into_iter()
        .map(|idx| active[idx])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flatten::{FlatScope, FlatSignal};
    use crate::seq_opt::IndexedWrite;
    use neo_ir::{BitConst, HwType, IrAssign, IrCombBlock, SignalId};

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

    fn make_flat(
        signals: Vec<FlatSignal>,
        assigns: Vec<IrAssign>,
        comb_blocks: Vec<IrCombBlock>,
    ) -> FlatDesign {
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
            assigns,
            comb_blocks,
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

    fn bitand(lhs: Expr, rhs: Expr, width: u32) -> Expr {
        Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            width,
        }
    }

    #[test]
    fn plan_pre_seq_guards_ignores_multi_writer_red_or() {
        let x = FlatSigId(0);
        let mask = FlatSigId(1);
        let g = FlatSigId(2);
        let y = FlatSigId(3);
        let signals = vec![
            make_sig(0, "x", SignalKind::Reg, 4),
            make_sig(1, "mask", SignalKind::Reg, 4),
            make_sig(2, "g", SignalKind::Wire, 1),
            make_sig(3, "y", SignalKind::Wire, 4),
        ];
        let assigns = vec![
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(g.0),
                },
                rhs: Expr::Unary {
                    op: UnaryOp::RedOr,
                    operand: Box::new(sig_expr(x.0, 4)),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(y.0),
                },
                rhs: bitand(sig_expr(x.0, 4), sig_expr(mask.0, 4), 4),
            },
        ];
        let comb_blocks = vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: bit_slice(mask.0, 4, 0),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(g.0),
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![],
            }],
        }];
        let flat = make_flat(signals, assigns, comb_blocks);
        let pre_nodes = vec![
            CombNode::Assign(0),
            CombNode::CombBlock(0),
            CombNode::Assign(1),
        ];
        let unconditional_reads = HashSet::from([y]);
        let plan = plan_pre_seq_guards(
            &pre_nodes,
            &[],
            &WireDefs::default(),
            &HashSet::new(),
            &unconditional_reads,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &flat,
        );
        assert!(
            !plan
                .zero_when_guard_false
                .get(&g)
                .is_some_and(|zs| zs.contains(&x))
        );
        assert!(
            plan.node_guards
                .get(&CombNode::Assign(1))
                .is_none_or(|gs| !gs.contains(&g))
        );

        // Also ensure `flat.memories` writers disqualify `RedOr` single-writer status on `ram.rdata`.
        let flat_mem = FlatDesign {
            memories: vec![crate::flatten::FlatMemory {
                clock: crate::flatten::ClockId(0),
                depth: 4,
                width: 1,
                reads: 1,
                writes: 0,
                synchronous: false,
                initial: None,
                raddr: x,
                rdata: g,
                waddr: x,
                wdata: g,
                wmask: g,
                enable: None,
                read_clock: crate::flatten::ClockId(0),
                read_enable: None,
            }],
            comb_blocks: vec![],
            ..flat
        };
        let pre_mem = vec![
            CombNode::Assign(0),
            CombNode::MemoryRead { memory: 0, port: 0 },
            CombNode::Assign(1),
        ];
        let plan_mem = plan_pre_seq_guards(
            &pre_mem,
            &[],
            &WireDefs::default(),
            &HashSet::new(),
            &unconditional_reads,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &flat_mem,
        );
        assert!(
            !plan_mem
                .zero_when_guard_false
                .get(&g)
                .is_some_and(|zs| zs.contains(&x))
        );
    }

    #[test]
    fn plan_pre_seq_guards_ignores_multi_writer_bitand() {
        let a = FlatSigId(0);
        let b = FlatSigId(1);
        let g = FlatSigId(2);
        let w = FlatSigId(3);
        let dst = FlatSigId(4);
        let signals = vec![
            make_sig(0, "a", SignalKind::Reg, 1),
            make_sig(1, "b", SignalKind::Reg, 1),
            make_sig(2, "g", SignalKind::Wire, 1),
            make_sig(3, "w", SignalKind::Wire, 1),
            make_sig(4, "dst", SignalKind::Reg, 1),
        ];
        let assigns = vec![
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(g.0),
                },
                rhs: bitand(sig_expr(a.0, 1), sig_expr(b.0, 1), 1),
            },
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(w.0),
                },
                rhs: Expr::Unary {
                    op: UnaryOp::BitNot,
                    operand: Box::new(sig_expr(a.0, 1)),
                    width: 1,
                },
            },
        ];
        let comb_blocks = vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: sig_expr(a.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(g.0),
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![],
            }],
        }];
        let flat = make_flat(signals, assigns, comb_blocks);
        let pre_nodes = vec![
            CombNode::Assign(0),
            CombNode::CombBlock(0),
            CombNode::Assign(1),
        ];
        let seq_stmts = vec![Stmt::If {
            cond: bitand(sig_expr(a.0, 1), sig_expr(b.0, 1), 1),
            then_stmts: vec![Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(dst.0),
                },
                rhs: sig_expr(w.0, 1),
            }],
            else_stmts: vec![],
        }];
        let plan = plan_pre_seq_guards(
            &pre_nodes,
            &seq_stmts,
            &WireDefs::default(),
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &flat,
        );
        let guards = plan
            .node_guards
            .get(&CombNode::Assign(1))
            .expect("w should be guarded by a and b");
        assert!(!guards.contains(&g));
        assert!(guards.contains(&a));
        assert!(guards.contains(&b));
    }

    #[test]
    fn plan_pre_seq_guards_rejects_zero_width_guard() {
        let z = FlatSigId(0);
        let w = FlatSigId(1);
        let dst = FlatSigId(2);
        let signals = vec![
            make_sig(0, "z", SignalKind::Reg, 0),
            make_sig(1, "w", SignalKind::Wire, 1),
            make_sig(2, "dst", SignalKind::Reg, 1),
        ];
        let assigns = vec![IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(w.0),
            },
            rhs: Expr::Const(BitConst::from_u64(1, 1)),
        }];
        let flat = make_flat(signals, assigns, vec![]);
        let pre_nodes = vec![CombNode::Assign(0)];
        let seq_stmts = vec![Stmt::If {
            cond: Expr::Unary {
                op: UnaryOp::RedOr,
                operand: Box::new(sig_expr(z.0, 0)),
                width: 1,
            },
            then_stmts: vec![Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(dst.0),
                },
                rhs: sig_expr(w.0, 1),
            }],
            else_stmts: vec![],
        }];
        let plan = plan_pre_seq_guards(
            &pre_nodes,
            &seq_stmts,
            &WireDefs::default(),
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &flat,
        );
        assert!(
            plan.node_guards
                .get(&CombNode::Assign(0))
                .is_none_or(|gs| !gs.contains(&z))
        );
    }

    #[test]
    fn find_sparse_comb_loops_skips_target_with_comb_block_writer() {
        let mask = FlatSigId(0);
        let cond = FlatSigId(1);
        let dst = FlatSigId(2);
        let en = FlatSigId(3);
        let signals = vec![
            make_sig(0, "mask", SignalKind::Reg, 4),
            make_sig(1, "cond", SignalKind::Reg, 4),
            make_sig(2, "dst", SignalKind::Wire, 4),
            make_sig(3, "en", SignalKind::Reg, 1),
        ];
        let mut assigns = Vec::new();
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), bit_slice(cond.0, 4, i), 1),
            });
        }
        let comb_blocks = vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: sig_expr(en.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(dst.0),
                        lo: 0,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                }],
                else_stmts: vec![],
            }],
        }];
        let flat = make_flat(signals, assigns, comb_blocks);
        let nodes = vec![
            CombNode::Assign(0),
            CombNode::Assign(1),
            CombNode::Assign(2),
            CombNode::Assign(3),
            CombNode::CombBlock(0),
        ];
        let loops = find_sparse_comb_loops(&nodes, &HashSet::from([dst]), &flat);
        assert!(loops.is_empty());
    }

    #[test]
    fn find_sparse_comb_loops_does_not_inline_multi_writer_whole_or_bit_defs() {
        let mask = FlatSigId(0);
        let en = FlatSigId(1);
        let tmp = FlatSigId(2);
        let dst = FlatSigId(3);
        let signals = vec![
            make_sig(0, "mask", SignalKind::Reg, 4),
            make_sig(1, "en", SignalKind::Reg, 1),
            make_sig(2, "tmp", SignalKind::Wire, 4),
            make_sig(3, "dst", SignalKind::Wire, 4),
        ];

        // Case (a1): local 4-bit wire `tmp` written by 4 bit-assigns + CombBlock override.
        let mut assigns = Vec::new();
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(tmp.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), sig_expr(en.0, 1), 1),
            });
        }
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bit_slice(tmp.0, 4, i),
            });
        }
        let comb_blocks = vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: sig_expr(en.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(tmp.0),
                        lo: 0,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                }],
                else_stmts: vec![],
            }],
        }];
        let flat = make_flat(signals.clone(), assigns.clone(), comb_blocks);
        let nodes = vec![
            CombNode::Assign(0),
            CombNode::Assign(1),
            CombNode::Assign(2),
            CombNode::Assign(3),
            CombNode::CombBlock(0),
            CombNode::Assign(4),
            CombNode::Assign(5),
            CombNode::Assign(6),
            CombNode::Assign(7),
        ];
        let loops_a1 = find_sparse_comb_loops(&nodes, &HashSet::from([dst]), &flat);
        assert!(
            loops_a1.iter().all(|l| l.mask_sig != mask
                && !l.absorbed_nodes.contains(&CombNode::CombBlock(0))
                && !l.absorbed_nodes.contains(&CombNode::Assign(0))),
            "multi-writer bit_def `tmp` must not be inlined into `mask` loop or absorbed"
        );

        // Variant with reversed index (`dst[i] = tmp[3 - i]` where `tmp[3 - i] = mask[i] & en`):
        // without the fix `tmp` would be inlined to `mask[i] & en`; with the fix no loop forms.
        let mut assigns_rev = Vec::new();
        for i in 0..4 {
            assigns_rev.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(tmp.0),
                    lo: 3 - i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), sig_expr(en.0, 1), 1),
            });
        }
        for i in 0..4 {
            assigns_rev.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bit_slice(tmp.0, 4, 3 - i),
            });
        }
        let flat_rev = make_flat(
            signals.clone(),
            assigns_rev,
            vec![IrCombBlock {
                name: None,
                stmts: vec![Stmt::If {
                    cond: sig_expr(en.0, 1),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(tmp.0),
                            lo: 0,
                            width: 1,
                        },
                        rhs: Expr::Const(BitConst::from_u64(1, 1)),
                    }],
                    else_stmts: vec![],
                }],
            }],
        );
        assert!(find_sparse_comb_loops(&nodes, &HashSet::from([dst]), &flat_rev).is_empty());

        // Case (a2): overlapping 2-bit multi-bit slice over `tmp[0..2]`.
        let mut assigns_overlap = assigns;
        assigns_overlap.push(IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(tmp.0),
                lo: 0,
                width: 2,
            },
            rhs: Expr::Const(BitConst::from_u64(0b11, 2)),
        });
        let flat_overlap = make_flat(signals, assigns_overlap, vec![]);
        let nodes_overlap = vec![
            CombNode::Assign(0),
            CombNode::Assign(1),
            CombNode::Assign(2),
            CombNode::Assign(3),
            CombNode::Assign(8),
            CombNode::Assign(4),
            CombNode::Assign(5),
            CombNode::Assign(6),
            CombNode::Assign(7),
        ];
        let loops_a2 = find_sparse_comb_loops(&nodes_overlap, &HashSet::from([dst]), &flat_overlap);
        assert!(
            loops_a2.iter().all(|l| l.mask_sig != mask
                && !l.absorbed_nodes.contains(&CombNode::Assign(8))
                && !l.absorbed_nodes.contains(&CombNode::Assign(0))),
            "overlapping multi-bit slice must disqualify `bit_defs` inlining of `tmp`"
        );

        // Case (b): local 1-bit wire `w` with Whole Assign + CombBlock write feeding `dst[0]`.
        let w = FlatSigId(2);
        let signals_b = vec![
            make_sig(0, "mask", SignalKind::Reg, 4),
            make_sig(1, "en", SignalKind::Reg, 1),
            make_sig(2, "w", SignalKind::Wire, 1),
            make_sig(3, "dst", SignalKind::Wire, 4),
        ];
        let mut assigns_b = vec![IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(w.0),
            },
            rhs: bit_slice(mask.0, 4, 0),
        }];
        assigns_b.push(IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(dst.0),
                lo: 0,
                width: 1,
            },
            rhs: sig_expr(w.0, 1),
        });
        for i in 1..4 {
            assigns_b.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bit_slice(mask.0, 4, i),
            });
        }
        let comb_b = vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: sig_expr(en.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(w.0),
                    },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                }],
                else_stmts: vec![],
            }],
        }];
        let flat_b = make_flat(signals_b, assigns_b, comb_b);
        let nodes_b = vec![
            CombNode::Assign(0),
            CombNode::CombBlock(0),
            CombNode::Assign(1),
            CombNode::Assign(2),
            CombNode::Assign(3),
            CombNode::Assign(4),
        ];
        assert!(find_sparse_comb_loops(&nodes_b, &HashSet::from([dst]), &flat_b).is_empty());
    }

    #[test]
    fn find_sparse_comb_loops_absorbs_multistage_dead_chain() {
        let mask = FlatSigId(0);
        let cond = FlatSigId(1);
        let s1 = FlatSigId(2);
        let s2 = FlatSigId(3);
        let s3 = FlatSigId(4);
        let dst = FlatSigId(5);
        let live_out = FlatSigId(6);
        let signals = vec![
            make_sig(0, "mask", SignalKind::Reg, 4),
            make_sig(1, "cond", SignalKind::Reg, 4),
            make_sig(2, "s1", SignalKind::Wire, 4),
            make_sig(3, "s2", SignalKind::Wire, 4),
            make_sig(4, "s3", SignalKind::Wire, 1),
            make_sig(5, "dst", SignalKind::Wire, 4),
            make_sig(6, "live_out", SignalKind::Wire, 4),
        ];
        let mut assigns = Vec::new();
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(s1.0),
                    lo: i,
                    width: 1,
                },
                rhs: bit_slice(mask.0, 4, i),
            });
        }
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(s2.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(s1.0, 4, i), bit_slice(cond.0, 4, i), 1),
            });
        }
        assigns.push(IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(s3.0),
            },
            rhs: bit_slice(cond.0, 4, 0),
        });
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(s2.0, 4, i), sig_expr(s3.0, 1), 1),
            });
        }
        assigns.push(IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(live_out.0),
            },
            rhs: bitand(sig_expr(mask.0, 4), sig_expr(cond.0, 4), 4),
        });
        let flat = make_flat(signals, assigns, vec![]);
        let nodes: Vec<CombNode> = (0..14).map(CombNode::Assign).collect();
        let loops = find_sparse_comb_loops(&nodes, &HashSet::from([dst, live_out]), &flat);
        assert_eq!(loops.len(), 1);
        for ai in 0..13 {
            assert!(
                loops[0].absorbed_nodes.contains(&CombNode::Assign(ai)),
                "dead intermediate/target node Assign({ai}) should be absorbed"
            );
        }
        assert!(
            !loops[0].absorbed_nodes.contains(&CombNode::Assign(13)),
            "externally live node Assign(13) must remain"
        );
    }

    #[test]
    fn find_sparse_comb_loops_preserves_bit_interleaved_node() {
        let in0 = FlatSigId(0);
        let in1 = FlatSigId(1);
        let s = FlatSigId(2);
        let live_out = FlatSigId(3);
        let mask = FlatSigId(4);
        let cond = FlatSigId(5);
        let dst = FlatSigId(6);
        let signals = vec![
            make_sig(0, "in0", SignalKind::Reg, 1),
            make_sig(1, "in1", SignalKind::Reg, 1),
            make_sig(2, "s", SignalKind::Wire, 2),
            make_sig(3, "live_out", SignalKind::Wire, 1),
            make_sig(4, "mask", SignalKind::Reg, 4),
            make_sig(5, "cond", SignalKind::Reg, 4),
            make_sig(6, "dst", SignalKind::Wire, 4),
        ];
        let mut assigns = vec![
            // Node 0: S[0] = in0
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(s.0),
                    lo: 0,
                    width: 1,
                },
                rhs: sig_expr(in0.0, 1),
            },
            // Node 1: live_out = S[0]
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(live_out.0),
                },
                rhs: bit_slice(s.0, 2, 0),
            },
            // Node 2: S[1] = in1 (valid bit-accurate topological order after Node 1)
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(s.0),
                    lo: 1,
                    width: 1,
                },
                rhs: sig_expr(in1.0, 1),
            },
        ];
        for i in 0..4 {
            assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), bit_slice(cond.0, 4, i), 1),
            });
        }
        let flat = make_flat(signals, assigns, vec![]);
        let nodes: Vec<CombNode> = (0..7).map(CombNode::Assign).collect();
        let loops = find_sparse_comb_loops(&nodes, &HashSet::from([live_out, dst]), &flat);
        assert_eq!(loops.len(), 1);
        assert!(
            !loops[0].absorbed_nodes.contains(&CombNode::Assign(2)),
            "Node 2 writing S[1] shares signal S with live reader Node 1 and must not be absorbed"
        );
    }

    #[test]
    fn find_sparse_comb_loops_respects_all_reads_ready_bounds() {
        let mask = FlatSigId(0);
        let cond_in = FlatSigId(1);
        let cond = FlatSigId(2);
        let dst = FlatSigId(3);
        let live_out = FlatSigId(4);
        let signals = vec![
            make_sig(0, "mask", SignalKind::Reg, 4),
            make_sig(1, "cond_in", SignalKind::Reg, 4),
            make_sig(2, "cond", SignalKind::Wire, 4),
            make_sig(3, "dst", SignalKind::Wire, 4),
            make_sig(4, "live_out", SignalKind::Wire, 4),
        ];

        // Case (a): loop_reads (`cond`) has a writer at pos >= emit_at_index.
        let mut assigns_a = Vec::new();
        for i in 0..4 {
            assigns_a.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), bit_slice(cond.0, 4, i), 1),
            });
        }
        assigns_a.push(IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(cond.0),
            },
            rhs: sig_expr(cond_in.0, 4),
        });
        assigns_a.push(IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(live_out.0),
            },
            rhs: sig_expr(cond.0, 4),
        });
        let flat_a = make_flat(signals.clone(), assigns_a, vec![]);
        let nodes_a: Vec<CombNode> = (0..6).map(CombNode::Assign).collect();
        assert!(
            find_sparse_comb_loops(&nodes_a, &HashSet::from([dst, cond, live_out]), &flat_a)
                .is_empty()
        );

        // Case (b): target (`dst`) has a non-absorbed reader at pos <= emit_at_index.
        let mut assigns_b = Vec::new();
        for i in 0..2 {
            assigns_b.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), bit_slice(cond_in.0, 4, i), 1),
            });
        }
        assigns_b.push(IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(live_out.0),
            },
            rhs: sig_expr(dst.0, 4),
        });
        for i in 2..4 {
            assigns_b.push(IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(dst.0),
                    lo: i,
                    width: 1,
                },
                rhs: bitand(bit_slice(mask.0, 4, i), bit_slice(cond_in.0, 4, i), 1),
            });
        }
        let flat_b = make_flat(signals, assigns_b, vec![]);
        let nodes_b: Vec<CombNode> = (0..5).map(CombNode::Assign).collect();
        assert!(find_sparse_comb_loops(&nodes_b, &HashSet::from([dst, live_out]), &flat_b).is_empty());
    }

    #[test]
    fn collect_action_guarded_reads_bitmask_scan_guards_then_stmts() {
        let mask_sig = FlatSigId(0);
        let sg_wire = FlatSigId(1);
        let body_wire = FlatSigId(2);
        let else_wire = FlatSigId(3);
        let dst = FlatSigId(4);
        let else_dst = FlatSigId(5);

        let action = IndexedAction::Guarded {
            count: 4,
            guard: IndexedGuard::BitmaskScan {
                mask_sig,
                mask_w: 4,
                mask_lo: 0,
                inv_guards: vec![],
                slot_guards: vec![IndexedExpr::Invariant(sig_expr(sg_wire.0, 1))],
            },
            then_stmts: vec![IndexedStmt::Write(IndexedWrite {
                sig: dst,
                base_lo: 0,
                stride: 1,
                elem_w: 1,
                rhs: IndexedExpr::Invariant(sig_expr(body_wire.0, 1)),
            })],
            then_actions: vec![],
            else_actions: vec![IndexedAction::MaskedWrite {
                count: 4,
                write: IndexedWrite {
                    sig: else_dst,
                    base_lo: 0,
                    stride: 1,
                    elem_w: 1,
                    rhs: IndexedExpr::Invariant(sig_expr(else_wire.0, 1)),
                },
            }],
        };

        let mut ug = GuardUseTable::default();
        collect_action_guarded_reads(&action, &FastSet::default(), &mut ug);

        assert!(ug.raw_sites(mask_sig).iter().all(|gs| !gs.contains(&mask_sig)));
        assert!(ug.raw_sites(sg_wire).iter().all(|gs| gs.contains(&mask_sig)));
        assert!(ug.raw_sites(body_wire).iter().all(|gs| gs.contains(&mask_sig)));
        assert!(ug.raw_sites(else_wire).iter().all(|gs| !gs.contains(&mask_sig)));

        // Verify propagation through `plan_pre_seq_guards` for `body_wire` (non-zero when mask==0).
        let signals = vec![
            make_sig(0, "mask", SignalKind::Reg, 4),
            make_sig(1, "sg_wire", SignalKind::Reg, 1),
            make_sig(2, "body_wire", SignalKind::Wire, 1),
            make_sig(3, "else_wire", SignalKind::Reg, 1),
            make_sig(4, "dst", SignalKind::Reg, 4),
            make_sig(5, "else_dst", SignalKind::Reg, 4),
        ];
        let assigns = vec![IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(body_wire.0),
            },
            rhs: Expr::Const(BitConst::from_u64(1, 1)),
        }];
        let flat = make_flat(signals, assigns, vec![]);
        let seq_stmts: Vec<Stmt> = (0..4)
            .map(|i| Stmt::If {
                cond: bit_slice(mask_sig.0, 4, i),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(dst.0),
                        lo: i,
                        width: 1,
                    },
                    rhs: sig_expr(body_wire.0, 1),
                }],
                else_stmts: vec![],
            })
            .collect();
        let plan = plan_pre_seq_guards(
            &[CombNode::Assign(0)],
            &seq_stmts,
            &WireDefs::default(),
            &HashSet::new(),
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &flat,
        );
        assert_eq!(
            plan.node_guards.get(&CombNode::Assign(0)),
            Some(&vec![mask_sig])
        );
    }

    #[test]
    fn collect_reg_guard_cands_filters_mux_cond_without_dropping_existing() {
        let r1 = FlatSigId(0);
        let r32 = FlatSigId(1);
        let r128 = FlatSigId(2);
        let r0 = FlatSigId(3);
        let w1 = FlatSigId(4);
        let p1 = FlatSigId(5);
        let existing_reg = FlatSigId(6);
        let signals = vec![
            make_sig(0, "r1", SignalKind::Reg, 1),
            make_sig(1, "r32", SignalKind::Reg, 32),
            make_sig(2, "r128", SignalKind::Reg, 128),
            make_sig(3, "r0", SignalKind::Reg, 0),
            make_sig(4, "w1", SignalKind::Wire, 1),
            make_sig(5, "p1", SignalKind::PortInput, 1),
            make_sig(6, "existing", SignalKind::Reg, 8),
        ];
        let flat = make_flat(signals, vec![], vec![]);

        let red_r32 = Expr::Unary {
            op: UnaryOp::RedOr,
            operand: Box::new(sig_expr(r32.0, 32)),
            width: 1,
        };
        let red_r128 = Expr::Unary {
            op: UnaryOp::RedOr,
            operand: Box::new(sig_expr(r128.0, 128)),
            width: 1,
        };
        let red_r0 = Expr::Unary {
            op: UnaryOp::RedOr,
            operand: Box::new(sig_expr(r0.0, 0)),
            width: 1,
        };
        let slice_r32 = bit_slice(r32.0, 32, 3);
        let cond_inner = bitand(
            bitand(sig_expr(r1.0, 1), red_r32, 1),
            bitand(sig_expr(w1.0, 1), sig_expr(p1.0, 1), 1),
            1,
        );
        let cond_outer = bitand(
            bitand(cond_inner, red_r128, 1),
            bitand(red_r0, slice_r32, 1),
            1,
        );
        let expr = Expr::Mux {
            cond: Box::new(cond_outer),
            then_val: Box::new(Expr::Mux {
                cond: Box::new(sig_expr(r1.0, 1)),
                then_val: Box::new(Expr::Const(BitConst::from_u64(1, 1))),
                else_val: Box::new(Expr::Const(BitConst::zero(1))),
                width: 1,
            }),
            else_val: Box::new(Expr::Const(BitConst::zero(1))),
            width: 1,
        };

        let mut out = HashSet::from([existing_reg]);
        collect_reg_guard_cands(&expr, &flat, &mut out);
        assert_eq!(out, HashSet::from([existing_reg, r1, r32]));
    }

    fn reference_schedule_items_by_guard(items: &[SchedItem<'_>]) -> Vec<usize> {
        let k = items.len();
        if k <= 1 {
            return (0..k).collect();
        }
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); k];
        let mut writers_of: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut readers_since_write: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            let mut rs = item.reads.clone();
            rs.extend(item.guards.iter().copied());
            let mut ws = item.writes.clone();
            ws.sort();
            ws.dedup();
            for &r in &rs {
                if let Some(wlist) = writers_of.get(&r) {
                    for &w in wlist {
                        if w != i {
                            adj[w].push(i);
                        }
                    }
                }
                readers_since_write.entry(r).or_default().push(i);
            }
            for &w in &ws {
                if let Some(wlist) = writers_of.get(&w) {
                    for &prev_w in wlist {
                        if prev_w != i {
                            adj[prev_w].push(i);
                        }
                    }
                }
                if let Some(rlist) = readers_since_write.remove(&w) {
                    for prev_r in rlist {
                        if prev_r != i {
                            adj[prev_r].push(i);
                        }
                    }
                }
                writers_of.entry(w).or_default().push(i);
            }
        }
        let mut indeg = vec![0usize; k];
        for edges in &mut adj {
            if edges.len() > 1 {
                edges.sort_unstable();
                edges.dedup();
            }
            for &v in edges.iter() {
                indeg[v] += 1;
            }
        }
        let mut ready: BTreeSet<usize> = (0..k).filter(|&i| indeg[i] == 0).collect();
        let mut order = Vec::with_capacity(k);
        let mut cur_guard: &[FlatSigId] = &[];
        while !ready.is_empty() {
            let mut best: Option<(usize, usize, usize, usize)> = None;
            if !cur_guard.is_empty() {
                for &u in &ready {
                    let gs = items[u].guards;
                    let lcp = cur_guard
                        .iter()
                        .zip(gs.iter())
                        .take_while(|(a, b)| a == b)
                        .count();
                    if lcp > 0 {
                        let key = if lcp == cur_guard.len() && gs.len() == cur_guard.len() {
                            (0, 0, gs.len(), u)
                        } else if lcp == cur_guard.len() {
                            (1, gs.len() - cur_guard.len(), gs.len(), u)
                        } else {
                            (2, cur_guard.len() - lcp, gs.len(), u)
                        };
                        if best.is_none_or(|b| key < b) {
                            best = Some(key);
                        }
                    }
                }
            }
            let chosen = if let Some((_, _, _, u)) = best {
                u
            } else {
                let mut fallback: Option<(u8, u32, usize, usize)> = None;
                for &u in &ready {
                    let gs = items[u].guards;
                    let key = if gs.is_empty() {
                        (0u8, 0u32, 0usize, u)
                    } else {
                        (1u8, gs[0].0, gs.len(), u)
                    };
                    if fallback.is_none_or(|b| key < b) {
                        fallback = Some(key);
                    }
                }
                fallback.unwrap().3
            };
            ready.remove(&chosen);
            cur_guard = items[chosen].guards;
            order.push(chosen);
            for &v in &adj[chosen] {
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    ready.insert(v);
                }
            }
        }
        order
    }

    #[test]
    fn schedule_items_by_guard_matches_reference_order() {
        let g1 = FlatSigId(10);
        let g2 = FlatSigId(20);
        let g3 = FlatSigId(30);
        let g4 = FlatSigId(40);
        let g5 = FlatSigId(50);
        let g_alt = FlatSigId(15);

        let guard_bank: Vec<Vec<FlatSigId>> = vec![
            vec![],
            vec![g1],
            vec![g1, g2],
            vec![g1, g2, g3],
            vec![g1, g2, g3, g4],
            vec![g1, g2, g3, g4, g5],
            vec![g1, g4],
            vec![g_alt],
            vec![g_alt, g2],
            vec![g2],
        ];

        // 1. Wide independent fanout + mixed empty and multi-level guards + shared prefixes.
        let wide_items: Vec<SchedItem<'_>> = (0..40)
            .map(|i| SchedItem {
                reads: HashSet::new(),
                writes: vec![FlatSigId(100 + i as u32)],
                guards: &guard_bank[(i * 7 + 3) % guard_bank.len()],
            })
            .collect();
        assert_eq!(
            schedule_items_by_guard(&wide_items),
            reference_schedule_items_by_guard(&wide_items)
        );

        // 2. Chains + RAW/WAW/WAR hazards across guard boundaries.
        let dag_items = vec![
            SchedItem {
                reads: HashSet::new(),
                writes: vec![g1],
                guards: &guard_bank[0],
            },
            SchedItem {
                reads: HashSet::from([FlatSigId(200)]),
                writes: vec![FlatSigId(201)],
                guards: &guard_bank[2],
            },
            SchedItem {
                reads: HashSet::from([FlatSigId(201)]),
                writes: vec![FlatSigId(202)],
                guards: &guard_bank[1],
            },
            SchedItem {
                reads: HashSet::new(),
                writes: vec![FlatSigId(200)], // WAR after item 1
                guards: &guard_bank[3],
            },
            SchedItem {
                reads: HashSet::from([FlatSigId(202)]),
                writes: vec![FlatSigId(201)], // WAW + RAW
                guards: &guard_bank[7],
            },
            SchedItem {
                reads: HashSet::new(),
                writes: vec![FlatSigId(203)],
                guards: &guard_bank[0],
            },
            SchedItem {
                reads: HashSet::from([FlatSigId(203)]),
                writes: vec![FlatSigId(204)],
                guards: &guard_bank[8],
            },
        ];
        assert_eq!(
            schedule_items_by_guard(&dag_items),
            reference_schedule_items_by_guard(&dag_items)
        );

        // 3. Stress case: 2,000 items across 32 guard prefixes with chain + cross dependencies.
        let stress_guards: Vec<Vec<FlatSigId>> = (0..32u32)
            .map(|i| {
                let root = FlatSigId(1000 + (i % 8));
                let mid = FlatSigId(2000 + (i % 4));
                match i % 4 {
                    0 => vec![],
                    1 => vec![root],
                    2 => vec![root, mid],
                    _ => vec![root, mid, FlatSigId(3000 + i)],
                }
            })
            .collect();
        let stress_items: Vec<SchedItem<'_>> = (0..2000u32)
            .map(|i| {
                let mut reads = HashSet::new();
                if i >= 5 && i % 3 == 0 {
                    reads.insert(FlatSigId(5000 + (i - 5)));
                }
                if i >= 17 && i % 5 == 0 {
                    reads.insert(FlatSigId(5000 + (i % 13)));
                }
                SchedItem {
                    reads,
                    writes: vec![FlatSigId(5000 + i)],
                    guards: &stress_guards[(i as usize * 11 + 5) % stress_guards.len()],
                }
            })
            .collect();
        assert_eq!(
            schedule_items_by_guard(&stress_items),
            reference_schedule_items_by_guard(&stress_items)
        );

        // 4. Distinct 1-element guard per item (G == k).
        let distinct_guards: Vec<Vec<FlatSigId>> =
            (0..500u32).map(|i| vec![FlatSigId(8000 + (500 - i))]).collect();
        let distinct_items: Vec<SchedItem<'_>> = (0..500usize)
            .map(|i| SchedItem {
                reads: if i > 0 && i % 7 == 0 {
                    HashSet::from([FlatSigId(9000 + i as u32 - 1)])
                } else {
                    HashSet::new()
                },
                writes: vec![FlatSigId(9000 + i as u32)],
                guards: &distinct_guards[i],
            })
            .collect();
        assert_eq!(
            schedule_items_by_guard(&distinct_items),
            reference_schedule_items_by_guard(&distinct_items)
        );
    }
}
