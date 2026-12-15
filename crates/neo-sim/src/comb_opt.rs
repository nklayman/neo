//! Sound combinational optimizations for `neo-sim`:
//! 1. **Sparse bitmask combinational loop re-rolling (5A):** Recognizes unrolled `0..N` bit
//!    assignments to output bitmasks (`dst[base+i] = mask[i] && inv && rest(i)`) and fuses
//!    all targets sharing the same `(mask, inv)` into a single `while (m) { i = ctz(m); ... }`
//!    sparse bit-scan loop, eliminating dead intermediate per-slot wires (`w_ready`, `w_available_*`).
//! 2. **Demand-driven guard sinking & dead-wire pruning (5B):** Sinks `pre_seq_comb_nodes`
//!    under 1-bit guards `G` whenever every consumer is guarded by `G` or the expression is
//!    provably `0` when `G == 0` (e.g. `w_dispatch`, `c_alu_valid`, `c_mul_valid`).

use std::collections::{HashMap, HashSet};

use neo_ir::{BinaryOp, Expr, LValue, Stmt, UnaryOp};

use crate::analysis::{CombNode, collect_expr_sigs, collect_stmt_sig_io};
use crate::flatten::{FlatDesign, FlatSigId};
use crate::patterns::{match_priority_encode, match_strided_select};
use crate::seq_opt::{IndexedAction, IndexedExpr, IndexedGuard, WireDefs};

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
    pub inv_guards: Vec<Expr>,
    /// Per-slot conjuncts shared by ALL targets in this loop (evaluated once per active bit!).
    pub common_slot_guards: Vec<CombIdxExpr>,
    pub targets: Vec<SparseCombTarget>,
    /// All `CombNode`s absorbed into this loop (the target bit-assigns + any dead local wires).
    pub absorbed_nodes: HashSet<CombNode>,
    /// Position in `nodes` where the loop should be emitted.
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
    let mut bit_assign_nodes: HashMap<FlatSigId, Vec<(u32, usize, CombNode, &Expr)>> =
        HashMap::new();

    for (pos, &node) in nodes.iter().enumerate() {
        let CombNode::Assign(ai) = node else {
            continue;
        };
        let a = &flat.assigns[ai];
        let sig = FlatSigId(a.lhs.signal().0);
        *writer_counts.entry(sig).or_insert(0) += 1;
        match a.lhs {
            LValue::Whole { .. } => {
                whole_defs.insert(sig, (pos, &a.rhs));
            }
            LValue::Slice { lo, width: 1, .. } => {
                bit_defs.insert((sig, lo), (pos, &a.rhs));
                bit_assign_nodes
                    .entry(sig)
                    .or_default()
                    .push((lo, pos, node, &a.rhs));
            }
            _ => {}
        }
    }
    // Only keep single-writer whole definitions for inlining.
    whole_defs.retain(|sig, _| writer_counts.get(sig) == Some(&1));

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
        if n < 4 || n > 64 || writer_counts.get(&dst_sig) != Some(&n) {
            continue;
        }
        // Only target signals that are externally needed (e.g. `c_alu_request`, `c_mul_request`),
        // not intermediate wires like `w_ready` which will be inlined into their consumers!
        if !external_live.contains(&dst_sig) {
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

        // Partition the `m` conjunct columns into: `mask_sig[mask_lo + i]`, `inv_guards`, `slot_conds`.
        let mut inv_guards: Vec<Expr> = Vec::new();
        let mut slot_conds: Vec<CombIdxExpr> = Vec::new();
        let mut mask_opt: Option<(FlatSigId, u32, u32)> = None;
        let mut parse_ok = true;

        for col_idx in 0..m {
            let col: Vec<&Expr> = term_lists.iter().map(|ts| &ts[col_idx]).collect();
            if col.iter().all(|e| *e == col[0]) {
                inv_guards.push(col[0].clone());
                continue;
            }
            if mask_opt.is_none()
                && let Some((msig, mw, mlo)) = extract_reg_or_wire_bit_slice(col[0])
                && mlo + (n as u32) <= mw
                && (1..n).all(|i| {
                    matches!(extract_reg_or_wire_bit_slice(col[i]), Some((s, w, lo)) if s == msig && w == mw && lo == mlo + i as u32)
                })
            {
                mask_opt = Some((msig, mw, mlo));
                continue;
            }
            if let Some(cie) = parse_comb_idx_expr(&col) {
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
        let last_pos = sorted_entries.iter().map(|e| e.1).max().unwrap_or(0);
        let target_nodes = sorted_entries.iter().map(|e| e.2).collect();
        cands.push(CandTarget {
            dst_sig,
            base_lo,
            count: n as u32,
            mask_sig,
            mask_w,
            mask_lo,
            inv_guards,
            slot_conds,
            target_nodes,
            last_pos,
        });
    }

    if cands.is_empty() {
        return Vec::new();
    }

    // 3. Group candidates that share the exact same `(count, mask_sig, mask_w, mask_lo, inv_guards)`.
    let mut groups: Vec<Vec<CandTarget>> = Vec::new();
    for c in cands {
        if let Some(g) = groups.iter_mut().find(|g| {
            g[0].count == c.count
                && g[0].mask_sig == c.mask_sig
                && g[0].mask_w == c.mask_w
                && g[0].mask_lo == c.mask_lo
                && g[0].inv_guards == c.inv_guards
        }) {
            g.push(c);
        } else {
            groups.push(vec![c]);
        }
    }

    // 4. For each group, hoist common `slot_conds` shared by ALL targets, and compute absorbed nodes
    //    (target nodes + any non-external-live local wire nodes that become dead after absorbing targets!).
    let mut loops = Vec::new();
    for g in groups {
        let count = g[0].count;
        let mask_sig = g[0].mask_sig;
        let mask_w = g[0].mask_w;
        let mask_lo = g[0].mask_lo;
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
        let mut targets = Vec::with_capacity(g.len());
        for c in g {
            absorbed_nodes.extend(c.target_nodes);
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
        loop {
            let mut live_reads = loop_reads.clone();
            live_reads.extend(external_live.iter().copied());
            for &node in nodes {
                if absorbed_nodes.contains(&node) {
                    continue;
                }
                collect_comb_node_read_sigs(node, flat, &mut live_reads);
            }
            let mut newly_absorbed = false;
            for &node in nodes {
                if absorbed_nodes.contains(&node) {
                    continue;
                }
                let mut ws = Vec::new();
                collect_comb_node_written(node, flat, &mut ws);
                if !ws.is_empty() && ws.iter().all(|s| !live_reads.contains(s)) {
                    absorbed_nodes.insert(node);
                    newly_absorbed = true;
                }
            }
            if !newly_absorbed {
                break;
            }
        }

        // Ensure `emit_at_index` is valid and all signals read by this loop are written BEFORE `emit_at_index`.
        let all_reads_ready = nodes.iter().enumerate().all(|(pos, &node)| {
            if absorbed_nodes.contains(&node) || pos < emit_at_index {
                return true;
            }
            let mut ws = Vec::new();
            collect_comb_node_written(node, flat, &mut ws);
            ws.iter().all(|s| !loop_reads.contains(s))
        });
        if all_reads_ready {
            loops.push(SparseCombLoop {
                count,
                mask_sig,
                mask_w,
                mask_lo,
                inv_guards,
                common_slot_guards,
                targets,
                absorbed_nodes,
                emit_at_index,
            });
        }
    }
    loops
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

fn parse_comb_idx_expr(col: &[&Expr]) -> Option<CombIdxExpr> {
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
        if all_same_table && let Some(parsed_idx) = parse_comb_idx_expr(&idx_col) {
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
            operand: Box::new(parse_comb_idx_expr(&op_col)?),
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
            lhs: Box::new(parse_comb_idx_expr(&l_col)?),
            rhs: Box::new(parse_comb_idx_expr(&r_col)?),
            width: *w0,
        });
    }
    None
}

fn collect_comb_idx_expr_sigs(e: &CombIdxExpr, out: &mut HashSet<FlatSigId>) {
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

fn collect_comb_node_written(node: CombNode, flat: &FlatDesign, out: &mut Vec<FlatSigId>) {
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

fn collect_comb_node_read_sigs(node: CombNode, flat: &FlatDesign, out: &mut HashSet<FlatSigId>) {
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
    /// Optional 1-bit guard signal `g` for each `CombNode` in `pre_seq_comb_nodes`.
    /// When `g == 0`, either the node's outputs are never read, or they are provably `0`
    /// (matching their zero-initialization).
    pub node_guard: HashMap<CombNode, FlatSigId>,
}

/// Computes dead local wires and sound 1-bit execution guards for `pre_seq_comb_nodes`.
pub fn plan_pre_seq_guards(
    pre_nodes: &[CombNode],
    optimized_seq_stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    guaranteed_onehot: &HashSet<FlatSigId>,
    unconditional_reads: &HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> PreSeqGuardPlan {
    // 1. Collect guarded reads from `optimized_seq_stmts` (matching what `emit_stmts_with_seq_opt`
    //    actually emits, including `IndexedAction`!).
    //    For each signal `s`, `sig_guard_sets[s]` = list of guard-conjunct sets at every use site.
    //    The effective guard for `s` is the INTERSECTION of all use-site guard sets!
    let mut use_guards: HashMap<FlatSigId, Vec<HashSet<FlatSigId>>> = HashMap::new();
    for &s in unconditional_reads {
        use_guards.entry(s).or_default().push(HashSet::new());
    }
    collect_seq_guarded_reads(
        optimized_seq_stmts,
        wire_defs,
        guaranteed_onehot,
        flat,
        &HashSet::new(),
        &mut use_guards,
    );

    // Build reverse map for `red_or`: if `g = red_or(x)`, then `g == 0` implies `x == 0`!
    let mut red_or_of: HashMap<FlatSigId, FlatSigId> = HashMap::new();
    for a in &flat.assigns {
        if let LValue::Whole { signal } = a.lhs
            && flat.signal(FlatSigId(signal.0)).width == 1
            && let Expr::Unary {
                op: UnaryOp::RedOr,
                operand,
                width: 1,
            } = &a.rhs
            && let Expr::Signal { id, .. } = operand.as_ref()
        {
            red_or_of.insert(FlatSigId(id.0), FlatSigId(signal.0));
        }
    }

    // Build map of signals defined as `g = a & b` so guard `{a, b}` also implies guard `g`!
    let mut bitand_aliases: Vec<(FlatSigId, FlatSigId, FlatSigId)> = Vec::new();
    for a in &flat.assigns {
        if let LValue::Whole { signal } = a.lhs
            && flat.signal(FlatSigId(signal.0)).width == 1
            && let Expr::Binary {
                op: BinaryOp::BitAnd,
                lhs,
                rhs,
                width: 1,
            } = &a.rhs
            && let (Expr::Signal { id: l, .. }, Expr::Signal { id: r, .. }) =
                (lhs.as_ref(), rhs.as_ref())
        {
            bitand_aliases.push((FlatSigId(signal.0), FlatSigId(l.0), FlatSigId(r.0)));
        }
    }

    // Also detect signals proven 0 when some 1-bit candidate guard `g == 0` (forward pass over `pre_nodes`!).
    let mut pre_written: HashSet<FlatSigId> = HashSet::new();
    for &node in pre_nodes {
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        pre_written.extend(ws);
    }

    // Candidate 1-bit guards: any 1-bit signal defined BEFORE its consumers (either a cached state
    // wire, a port/reg, or a single-writer 1-bit wire in `pre_nodes`).
    let mut cand_guards: Vec<FlatSigId> = Vec::new();
    for (&sig, &g) in &red_or_of {
        let _ = sig;
        if !cand_guards.contains(&g) {
            cand_guards.push(g);
        }
    }
    for &(g, _, _) in &bitand_aliases {
        if !cand_guards.contains(&g) {
            cand_guards.push(g);
        }
    }

    // Forward zero-propagation: for each candidate guard `g` with `g = red_or(x)`, find all signals
    // in `pre_nodes` provably equal to 0 whenever `g == 0`!
    let mut zero_when_guard_false: HashMap<FlatSigId, HashSet<FlatSigId>> = HashMap::new();
    for (&src_sig, &g) in &red_or_of {
        let mut zeros: HashSet<FlatSigId> = HashSet::new();
        zeros.insert(g);
        zeros.insert(src_sig);
        for &node in pre_nodes {
            match node {
                CombNode::Assign(ai) => {
                    let a = &flat.assigns[ai];
                    let dst = FlatSigId(a.lhs.signal().0);
                    if expr_is_zero_when(&a.rhs, &zeros) {
                        // Only mark `dst` zero if all writers of `dst` in `pre_nodes` are zero.
                        if matches!(a.lhs, LValue::Whole { .. }) {
                            zeros.insert(dst);
                        } else if all_pre_writers_zero(pre_nodes, dst, &zeros, flat) {
                            zeros.insert(dst);
                        }
                    }
                }
                CombNode::CombBlock(bi) => {
                    let mut ws = HashSet::new();
                    let mut rs = HashSet::new();
                    collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut ws, &mut rs);
                    for dst in ws {
                        if stmts_assigns_only_zero(&flat.comb_blocks[bi].stmts, dst, &zeros)
                            && all_pre_writers_zero(pre_nodes, dst, &zeros, flat)
                        {
                            zeros.insert(dst);
                        }
                    }
                }
                CombNode::MemoryRead { .. } => {}
            }
        }
        zero_when_guard_false.insert(g, zeros);
    }

    // Enrich guard sets in `use_guards`: if a use site has `{a, b}` and `g = a & b`, add `g`;
    // if a use site has `m` where `m` is proven 0 when `g == 0` (like `w_alu_grant != 0` -> `c_alu_valid`), add `g`!
    let enrich_guards = |gs: &mut HashSet<FlatSigId>| {
        for &(g, l, r) in &bitand_aliases {
            if gs.contains(&l) && gs.contains(&r) {
                gs.insert(g);
            }
        }
        let snapshot: Vec<FlatSigId> = gs.iter().copied().collect();
        for s in snapshot {
            for (&g, zeros) in &zero_when_guard_false {
                if zeros.contains(&s) {
                    gs.insert(g);
                }
            }
        }
    };
    for sites in use_guards.values_mut() {
        for gs in sites {
            enrich_guards(gs);
        }
    }

    // 2. Walk `pre_nodes` in REVERSE topological order to compute:
    //    - dead local signals (no uses at all!)
    //    - effective guard intersection per signal/node!
    let mut dead_sigs: HashSet<FlatSigId> = HashSet::new();
    let mut node_guard: HashMap<CombNode, FlatSigId> = HashMap::new();

    // Compute the latest definition position of every signal in `pre_nodes` so we NEVER guard a
    // node by a signal `g` that is defined at or AFTER that node!
    let mut sig_def_pos: HashMap<FlatSigId, usize> = HashMap::new();
    for (pos, &node) in pre_nodes.iter().enumerate() {
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        for s in ws {
            sig_def_pos.insert(s, pos);
        }
    }

    // Walk `pre_nodes` in reverse topological order to compute dead wires and effective guards.
    for (pos, &node) in pre_nodes.iter().enumerate().rev() {
        let mut ws = Vec::new();
        collect_comb_node_written(node, flat, &mut ws);
        ws.sort();
        ws.dedup();

        // Check if EVERY signal written by this node has ZERO uses anywhere!
        let all_unused = !ws.is_empty() && ws.iter().all(|s| !use_guards.contains_key(s));
        if all_unused {
            for s in ws {
                dead_sigs.insert(s);
            }
            continue;
        }

        // Compute intersection of guard sets across all uses of all written signals.
        let mut common: Option<HashSet<FlatSigId>> = None;
        for &s in &ws {
            if let Some(sites) = use_guards.get(&s) {
                for gs in sites {
                    common = Some(match common {
                        None => gs.clone(),
                        Some(prev) => prev.intersection(gs).copied().collect(),
                    });
                }
            }
        }
        let mut eff_guards = common.unwrap_or_default();

        // Also add any guard `g` for which ALL written signals of this node are provably 0 when `g == 0`!
        for (&g, zeros) in &zero_when_guard_false {
            if ws.iter().all(|s| zeros.contains(s)) && !ws.contains(&g) {
                eff_guards.insert(g);
            }
        }
        // Filter out any guard `g` that is NOT available strictly before `pos` (or is written by this node).
        eff_guards.retain(|g| {
            !ws.contains(g)
                && match sig_def_pos.get(g) {
                    Some(&gpos) => gpos < pos,
                    None => true, // cached state wire / port / reg: already available before pre_nodes!
                }
        });
        enrich_guards(&mut eff_guards);
        eff_guards.retain(|g| {
            !ws.contains(g)
                && match sig_def_pos.get(g) {
                    Some(&gpos) => gpos < pos,
                    None => true,
                }
        });

        // Pick one canonical guard for this node (preferring `w_dispatch` / `c_alu_valid` / `c_mul_valid`,
        // i.e. lowest `FlatSigId` among `cand_guards`, else lowest `FlatSigId`).
        if !eff_guards.is_empty() {
            let chosen = eff_guards
                .iter()
                .copied()
                .min_by_key(|g| (!cand_guards.contains(g), g.0))
                .unwrap();
            node_guard.insert(node, chosen);
        }

        // Propagate `eff_guards` back to all signals read by this node!
        let mut reads = HashSet::new();
        collect_comb_node_read_sigs(node, flat, &mut reads);
        for r in reads {
            use_guards.entry(r).or_default().push(eff_guards.clone());
        }
    }

    PreSeqGuardPlan {
        dead_sigs,
        node_guard,
    }
}

fn all_pre_writers_zero(
    pre_nodes: &[CombNode],
    dst: FlatSigId,
    zeros: &HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> bool {
    pre_nodes.iter().all(|&pn| match pn {
        CombNode::Assign(pai) if FlatSigId(flat.assigns[pai].lhs.signal().0) == dst => {
            expr_is_zero_when(&flat.assigns[pai].rhs, zeros)
        }
        CombNode::CombBlock(bi) => {
            let mut ws = HashSet::new();
            let mut rs = HashSet::new();
            collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut ws, &mut rs);
            !ws.contains(&dst) || stmts_assigns_only_zero(&flat.comb_blocks[bi].stmts, dst, zeros)
        }
        CombNode::MemoryRead { memory, .. } => flat.memories[memory].rdata != dst,
        _ => true,
    })
}

fn stmts_assigns_only_zero(stmts: &[Stmt], dst: FlatSigId, zeros: &HashSet<FlatSigId>) -> bool {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                if FlatSigId(lhs.signal().0) == dst && !expr_is_zero_when(rhs, zeros) {
                    return false;
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                if expr_is_zero_when(cond, zeros) {
                    if !stmts_assigns_only_zero(else_stmts, dst, zeros) {
                        return false;
                    }
                } else if !stmts_assigns_only_zero(then_stmts, dst, zeros)
                    || !stmts_assigns_only_zero(else_stmts, dst, zeros)
                {
                    return false;
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                if expr_is_zero_when(scrutinee, zeros) {
                    if let Some(zero_item) = items
                        .iter()
                        .find(|it| it.patterns.iter().any(|p| p.as_u128() == Some(0)))
                    {
                        if !stmts_assigns_only_zero(&zero_item.stmts, dst, zeros) {
                            return false;
                        }
                    } else if !stmts_assigns_only_zero(default, dst, zeros) {
                        return false;
                    }
                } else {
                    for it in items {
                        if !stmts_assigns_only_zero(&it.stmts, dst, zeros) {
                            return false;
                        }
                    }
                    if !stmts_assigns_only_zero(default, dst, zeros) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn expr_is_zero_when(expr: &Expr, zeros: &HashSet<FlatSigId>) -> bool {
    match expr {
        Expr::Const(c) => c.as_u128() == Some(0),
        Expr::Signal { id, .. } => zeros.contains(&FlatSigId(id.0)),
        Expr::Slice { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. }
        | Expr::Repeat { operand, .. } => expr_is_zero_when(operand, zeros),
        Expr::Unary { op, operand, .. } => match op {
            UnaryOp::RedOr | UnaryOp::RedAnd | UnaryOp::RedXor => {
                expr_is_zero_when(operand, zeros)
            }
            UnaryOp::BitNot | UnaryOp::LogNot => false,
        },
        Expr::Concat { parts, .. } => parts.iter().all(|p| expr_is_zero_when(p, zeros)),
        Expr::Binary { op, lhs, rhs, .. } => match op {
            BinaryOp::BitAnd | BinaryOp::Mul => {
                expr_is_zero_when(lhs, zeros) || expr_is_zero_when(rhs, zeros)
            }
            BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Add | BinaryOp::Sub => {
                expr_is_zero_when(lhs, zeros) && expr_is_zero_when(rhs, zeros)
            }
            BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => expr_is_zero_when(lhs, zeros),
            _ => false,
        },
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            if let Some(pe) = match_priority_encode(expr) {
                return expr_is_zero_when(pe.operand, zeros);
            }
            if expr_is_zero_when(cond, zeros) {
                expr_is_zero_when(else_val, zeros)
            } else {
                expr_is_zero_when(then_val, zeros) && expr_is_zero_when(else_val, zeros)
            }
        }
        Expr::Select {
            index, elements, ..
        } => {
            let _ = index;
            elements.iter().all(|e| expr_is_zero_when(e, zeros))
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
    cur_guards: &HashSet<FlatSigId>,
    use_guards: &mut HashMap<FlatSigId, Vec<HashSet<FlatSigId>>>,
) {
    let record_expr = |e: &Expr,
                       gs: &HashSet<FlatSigId>,
                       ug: &mut HashMap<FlatSigId, Vec<HashSet<FlatSigId>>>| {
        let mut rs = HashSet::new();
        collect_expr_sigs(e, &mut rs);
        for s in rs {
            ug.entry(s).or_default().push(gs.clone());
        }
    };

    let mut idx = 0usize;
    while idx < stmts.len() {
        if let Some((consumed, _, _, _, _, _, idx_expr, rhs_expr)) =
            crate::patterns::match_decoded_slice_writes(&stmts[idx..])
        {
            record_expr(idx_expr, cur_guards, use_guards);
            record_expr(rhs_expr, cur_guards, use_guards);
            idx += consumed;
            continue;
        }
        if let Some((consumed, action)) =
            crate::seq_opt::match_indexed_seq_run(&stmts[idx..], wire_defs, guaranteed_onehot, flat)
        {
            collect_action_guarded_reads(&action, cur_guards, use_guards);
            idx += consumed;
            continue;
        }
        let stmt = &stmts[idx];
        idx += 1;
        match stmt {
            Stmt::Assign { rhs, .. } => {
                record_expr(rhs, cur_guards, use_guards);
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
                    record_expr(c, &then_g, use_guards);
                    collect_positive_guard_sigs(c, &mut then_g);
                }
                collect_seq_guarded_reads(
                    then_stmts,
                    wire_defs,
                    guaranteed_onehot,
                    flat,
                    &then_g,
                    use_guards,
                );
                collect_seq_guarded_reads(
                    else_stmts,
                    wire_defs,
                    guaranteed_onehot,
                    flat,
                    cur_guards,
                    use_guards,
                );
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                record_expr(scrutinee, cur_guards, use_guards);
                for item in items {
                    collect_seq_guarded_reads(
                        &item.stmts,
                        wire_defs,
                        guaranteed_onehot,
                        flat,
                        cur_guards,
                        use_guards,
                    );
                }
                collect_seq_guarded_reads(
                    default,
                    wire_defs,
                    guaranteed_onehot,
                    flat,
                    cur_guards,
                    use_guards,
                );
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

fn collect_positive_guard_sigs(expr: &Expr, out: &mut HashSet<FlatSigId>) {
    match expr {
        Expr::Signal { id, .. } => {
            out.insert(FlatSigId(id.0));
        }
        Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs,
            rhs,
            width: 1,
        } => {
            collect_positive_guard_sigs(lhs, out);
            collect_positive_guard_sigs(rhs, out);
        }
        _ => {}
    }
}

fn collect_indexed_expr_reads(
    ie: &IndexedExpr,
    gs: &HashSet<FlatSigId>,
    ug: &mut HashMap<FlatSigId, Vec<HashSet<FlatSigId>>>,
) {
    match ie {
        IndexedExpr::Invariant(e) => {
            let mut rs = HashSet::new();
            collect_expr_sigs(e, &mut rs);
            for s in rs {
                ug.entry(s).or_default().push(gs.clone());
            }
        }
        IndexedExpr::StridedSlice { sig, .. } => {
            ug.entry(*sig).or_default().push(gs.clone());
        }
        IndexedExpr::Binary { lhs, rhs, .. } => {
            collect_indexed_expr_reads(lhs, gs, ug);
            collect_indexed_expr_reads(rhs, gs, ug);
        }
    }
}

fn collect_action_guarded_reads(
    action: &IndexedAction,
    cur_guards: &HashSet<FlatSigId>,
    ug: &mut HashMap<FlatSigId, Vec<HashSet<FlatSigId>>>,
) {
    let record_expr = |e: &Expr,
                       gs: &HashSet<FlatSigId>,
                       ug: &mut HashMap<FlatSigId, Vec<HashSet<FlatSigId>>>| {
        let mut rs = HashSet::new();
        collect_expr_sigs(e, &mut rs);
        for s in rs {
            ug.entry(s).or_default().push(gs.clone());
        }
    };
    match action {
        IndexedAction::BitmaskConstUpdate { or_masks, .. } => {
            for &(msig, _, _) in or_masks {
                ug.entry(msig).or_default().push(cur_guards.clone());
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
        IndexedAction::Guarded {
            guard,
            then_writes,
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
                        collect_positive_guard_sigs(g, &mut body_g);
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
                    ug.entry(*mask_sig).or_default().push(cur_guards.clone());
                    body_g.insert(*mask_sig);
                    for g in inv_guards {
                        record_expr(g, cur_guards, ug);
                        collect_positive_guard_sigs(g, &mut body_g);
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
                        record_expr(g, cur_guards, ug);
                        collect_positive_guard_sigs(g, &mut body_g);
                    }
                    ug.entry(*mask_sig).or_default().push(body_g.clone());
                    for sg in slot_guards {
                        collect_indexed_expr_reads(sg, &body_g, ug);
                    }
                }
            }
            for w in then_writes {
                collect_indexed_expr_reads(&w.rhs, &body_g, ug);
            }
            for ea in else_actions {
                collect_action_guarded_reads(ea, cur_guards, ug);
            }
        }
    }
}
