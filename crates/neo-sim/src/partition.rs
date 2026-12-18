//! RepCut-style replication-aided intra-cycle partitioning for single-clock domains.
//!
//! Splits one clock domain across `K` worker partitions such that:
//! - Each stateful register, synchronous/asynchronous RAM, and fused `PipelineIsland`
//!   has a single owning partition `k in 0..K`.
//! - Any state read by a partition other than its owner is double-buffered in
//!   `boundary_[2]` (`_cur` read-only, `_nxt` write-only by owner).
//! - Backward combinational cones are replicated per partition so every worker runs
//!   independently from pre-edge state (`_cur`) to next-edge state (`_nxt`) and
//!   single-partition outputs with only ONE fork-join barrier per clock cycle.

use std::collections::{BTreeMap, HashMap, HashSet};

use neo_ir::{Expr, PortDir, SignalKind, Stmt};

use crate::analysis::{
    self, AnalyzedDesign, BatchStrategy, ClockDomainAnalysis, CombNode, collect_expr_sigs,
    collect_stmt_sig_io,
};
use crate::array_opt::UnpackedArrayInfo;
use crate::emit::SimOptions;
use crate::flatten::{ClockId, FlatDesign, FlatScope, FlatSigId};

/// Fixed per-cycle cost of running partitioned, in the same work units as `stmt_cost` and the
/// `CombGraph` node costs: the fork-join barrier plus single-thread optimizations that do not
/// apply across partitions.
///
/// This and `SYNC_WORK_PER_BOUNDARY_BYTE` are fitted to measured BOOM throughput on one host,
/// where a unit is about 0.05 ns (see "Gate calibration" in `design/multicore-sim.md`).
const SYNC_WORK_PER_CYCLE: f64 = 20_000.0;

/// Additional per-cycle cost of each boundary register byte, which moves between cores.
const SYNC_WORK_PER_BOUNDARY_BYTE: f64 = 1.4;

/// Minimum predicted wall-clock speedup before a domain is partitioned automatically.
const MIN_PREDICTED_SPEEDUP: f64 = 1.15;

/// Predicted wall-clock speedup over the single-threaded simulator, including per-cycle sync cost.
fn predict_speedup(total_unique_work: f64, max_partition_work: f64, boundary_bytes: usize) -> f64 {
    let sync_work = SYNC_WORK_PER_CYCLE + SYNC_WORK_PER_BOUNDARY_BYTE * boundary_bytes as f64;
    total_unique_work / (max_partition_work + sync_work)
}

/// Summary of intra-cycle RepCut partitioning for one clock domain.
#[derive(Debug, Clone)]
pub struct PartitionReport {
    pub requested_threads: usize,
    pub num_partitions: usize,
    pub applied: bool,
    pub skip_reason: Option<String>,
    pub total_unique_work: f64,
    pub max_partition_work: f64,
    /// Predicted wall-clock speedup over single-threaded execution, including per-cycle sync cost.
    /// `total_unique_work / max_partition_work` gives the ideal speedup without it.
    pub predicted_speedup: f64,
    pub comb_replication_ratio: f64,
    pub boundary_regs: usize,
    pub boundary_bytes: usize,
    pub boundary_sync_rams: usize,
    pub boundary_islands: usize,
    pub parallel_outputs: usize,
    pub post_barrier_outputs: usize,
}

impl PartitionReport {
    pub(crate) fn skipped(requested_threads: usize, reason: impl Into<String>) -> Self {
        Self {
            requested_threads,
            num_partitions: 1,
            applied: false,
            skip_reason: Some(reason.into()),
            total_unique_work: 0.0,
            max_partition_work: 0.0,
            predicted_speedup: 1.0,
            comb_replication_ratio: 1.0,
            boundary_regs: 0,
            boundary_bytes: 0,
            boundary_sync_rams: 0,
            boundary_islands: 0,
            parallel_outputs: 0,
            post_barrier_outputs: 0,
        }
    }
}

/// Partitioning specification for one worker slot in a single-clock domain.
#[derive(Debug, Clone)]
pub(crate) struct PartitionSpec {
    pub id: usize,
    pub private_regs: Vec<FlatSigId>,
    pub boundary_regs: Vec<FlatSigId>,
    pub seq_stmts: Vec<Stmt>,
    pub private_shadows: Vec<FlatSigId>,
    pub memories: Vec<usize>,
    pub islands: Vec<usize>,
    pub assertions: Vec<usize>,
    pub comb_nodes: Vec<CombNode>,
    pub owned_outputs: Vec<FlatSigId>,
    pub owned_output_comb_nodes: Vec<CombNode>,
}

/// Full double-buffered intra-cycle partition plan for one clock domain.
#[derive(Debug, Clone)]
pub(crate) struct DomainPartitionPlan {
    pub clock: ClockId,
    pub partitions: Vec<PartitionSpec>,
    pub reg_owner: HashMap<FlatSigId, usize>,
    pub boundary_regs: HashSet<FlatSigId>,
    pub boundary_reg_uncond: HashMap<FlatSigId, bool>,
    pub mem_owner: HashMap<usize, usize>,
    pub boundary_sync_rams: HashSet<usize>,
    pub island_owner: HashMap<usize, usize>,
    pub boundary_islands: HashSet<usize>,
    pub post_barrier_output_comb_nodes: Vec<CombNode>,
    pub report: PartitionReport,
}

#[derive(Clone)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn new(nbits: usize) -> Self {
        Self {
            words: vec![0u64; nbits.div_ceil(64)],
        }
    }

    #[inline]
    fn set(&mut self, bit: usize) {
        self.words[bit / 64] |= 1u64 << (bit % 64);
    }

    #[inline]
    fn test(&self, bit: usize) -> bool {
        (self.words[bit / 64] >> (bit % 64)) & 1u64 != 0
    }

    fn union_with(&mut self, other: &Self) {
        for (a, &b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= b;
        }
    }

    fn total_cost(&self, costs: &[f64]) -> f64 {
        let mut sum = 0.0;
        for (wi, &w) in self.words.iter().enumerate() {
            let mut v = w;
            let base = wi * 64;
            while v != 0 {
                let tz = v.trailing_zeros() as usize;
                sum += costs[base + tz];
                v &= v - 1;
            }
        }
        sum
    }

    fn union_cost_delta(&self, other: &Self, costs: &[f64]) -> f64 {
        let mut sum = 0.0;
        for (wi, (&a, &b)) in self.words.iter().zip(other.words.iter()).enumerate() {
            let mut v = b & !a;
            let base = wi * 64;
            while v != 0 {
                let tz = v.trailing_zeros() as usize;
                sum += costs[base + tz];
                v &= v - 1;
            }
        }
        sum
    }

    fn intersection_cost(&self, other: &Self, costs: &[f64]) -> f64 {
        let mut sum = 0.0;
        for (wi, (&a, &b)) in self.words.iter().zip(other.words.iter()).enumerate() {
            let mut v = a & b;
            let base = wi * 64;
            while v != 0 {
                let tz = v.trailing_zeros() as usize;
                sum += costs[base + tz];
                v &= v - 1;
            }
        }
        sum
    }

    fn to_sorted_indices(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for (wi, &w) in self.words.iter().enumerate() {
            let mut v = w;
            let base = wi * 64;
            while v != 0 {
                let tz = v.trailing_zeros() as usize;
                out.push(base + tz);
                v &= v - 1;
            }
        }
        out
    }
}

fn expr_ops(expr: &Expr) -> usize {
    match expr {
        Expr::Const(_) | Expr::Signal { .. } => 0,
        Expr::Unary { operand, .. }
        | Expr::Slice { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => 1 + expr_ops(operand),
        Expr::Binary { lhs, rhs, .. } => 1 + expr_ops(lhs) + expr_ops(rhs),
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => 1 + expr_ops(cond) + expr_ops(then_val) + expr_ops(else_val),
        Expr::Concat { parts, .. } => parts.len() + parts.iter().map(expr_ops).sum::<usize>(),
        Expr::Select {
            index, elements, ..
        } => 1 + expr_ops(index) + elements.len() + elements.iter().map(expr_ops).sum::<usize>(),
    }
}

fn width_factor(w: u32) -> f64 {
    if w <= 64 {
        1.0
    } else if w <= 128 {
        2.0
    } else {
        w.div_ceil(64) as f64
    }
}

fn stmt_cost(stmts: &[Stmt], depth: i32, flat: &FlatDesign) -> f64 {
    let scale = 0.5_f64.powi(depth);
    let mut c = 0.0;
    for st in stmts {
        match st {
            Stmt::Assign { lhs, rhs } => {
                let w = flat.signal(FlatSigId(lhs.signal().0)).width;
                c += scale * (width_factor(w) + 0.25 * (expr_ops(rhs) as f64));
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                c += scale * (1.0 + 0.25 * (expr_ops(cond) as f64));
                c += stmt_cost(then_stmts, depth + 1, flat);
                c += stmt_cost(else_stmts, depth + 1, flat);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                c += scale * (1.5 + 0.25 * (expr_ops(scrutinee) as f64));
                for it in items {
                    c += stmt_cost(&it.stmts, depth + 1, flat);
                }
                c += stmt_cost(default, depth + 1, flat);
            }
        }
    }
    c
}

#[derive(Clone)]
enum RawItemKind {
    Seq {
        orig_order: usize,
        stmt: Stmt,
        writes: Vec<FlatSigId>,
    },
    Memory(usize),
    Island(usize),
    Assertion(usize),
    UnwrittenReg(FlatSigId),
}

struct RawItem {
    kind: RawItemKind,
    writes_regs: Vec<FlatSigId>,
    seed_reads: HashSet<FlatSigId>,
    seq_cost: f64,
    cone: BitSet,
}

#[derive(Clone)]
struct StateUnit {
    seq_stmts: Vec<(usize, Stmt)>,
    writes_regs: Vec<FlatSigId>,
    memories: Vec<usize>,
    islands: Vec<usize>,
    assertions: Vec<usize>,
    cone: BitSet,
    reg_reads: HashSet<FlatSigId>,
    sync_ram_reads: HashSet<usize>,
    island_reads: HashSet<usize>,
    seq_cost: f64,
    comb_cost: f64,
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

#[derive(Clone, Copy)]
struct ScopeNode {
    parent: usize,
    depth: usize,
}

struct HierarchyInfo {
    nodes: Vec<ScopeNode>,
    unit_scopes: Vec<usize>,
}

fn scope_lca(mut a: usize, mut b: usize, nodes: &[ScopeNode]) -> usize {
    while nodes[a].depth > nodes[b].depth {
        a = nodes[a].parent;
    }
    while nodes[b].depth > nodes[a].depth {
        b = nodes[b].parent;
    }
    while a != b {
        a = nodes[a].parent;
        b = nodes[b].parent;
    }
    a
}

fn collect_flat_scopes(
    scope: &FlatScope,
    scope_id: usize,
    cur_path: &mut Vec<String>,
    nodes: &mut Vec<ScopeNode>,
    path_to_scope: &mut HashMap<Vec<String>, usize>,
) {
    let child_depth = nodes[scope_id].depth + 1;
    for child in &scope.children {
        cur_path.push(child.name.clone());
        let cid = nodes.len();
        nodes.push(ScopeNode {
            parent: scope_id,
            depth: child_depth,
        });
        path_to_scope.entry(cur_path.clone()).or_insert(cid);
        collect_flat_scopes(child, cid, cur_path, nodes, path_to_scope);
        cur_path.pop();
    }
}

fn build_hierarchy_info(
    flat: &FlatDesign,
    dom: &ClockDomainAnalysis,
    units: &[StateUnit],
) -> HierarchyInfo {
    let mut nodes = vec![ScopeNode {
        parent: 0,
        depth: 0,
    }];
    let mut path_to_scope = HashMap::new();
    path_to_scope.insert(Vec::new(), 0usize);
    let mut cur_path = Vec::new();
    collect_flat_scopes(&flat.hierarchy, 0, &mut cur_path, &mut nodes, &mut path_to_scope);

    let sig_scope: Vec<usize> = flat
        .signals
        .iter()
        .map(|sig| {
            let mut prefix_len = sig.path.len().saturating_sub(1);
            while prefix_len > 0 {
                if let Some(&sid) = path_to_scope.get(&sig.path[..prefix_len]) {
                    return sid;
                }
                prefix_len -= 1;
            }
            0usize
        })
        .collect();

    let lca_sigs = |sigs: &[FlatSigId]| -> Option<usize> {
        let mut acc: Option<usize> = None;
        for &s in sigs {
            let sc = sig_scope[s.0 as usize];
            acc = Some(match acc {
                None => sc,
                Some(prev) => scope_lca(prev, sc, &nodes),
            });
        }
        acc
    };

    let unit_scopes = units
        .iter()
        .map(|u| {
            if let Some(sc) = lca_sigs(&u.writes_regs) {
                return sc;
            }
            if !u.memories.is_empty() {
                let mut msigs = Vec::with_capacity(u.memories.len());
                for &mi in &u.memories {
                    let ram = &flat.memories[mi];
                    let s = if sig_scope[ram.rdata.0 as usize] > 0 {
                        ram.rdata
                    } else {
                        ram.waddr
                    };
                    msigs.push(s);
                }
                if let Some(sc) = lca_sigs(&msigs) {
                    return sc;
                }
            }
            if !u.islands.is_empty() {
                let mut isigs = Vec::new();
                for &ii in &u.islands {
                    isigs.extend(dom.fused_islands[ii].output_regs.iter().copied());
                }
                if let Some(sc) = lca_sigs(&isigs) {
                    return sc;
                }
            }
            0usize
        })
        .collect();

    HierarchyInfo { nodes, unit_scopes }
}

struct CoarsenCluster {
    unit_indices: Vec<usize>,
    cone: BitSet,
    writes_regs: HashSet<FlatSigId>,
    reg_reads: HashSet<FlatSigId>,
    seq_cost: f64,
    comb_cost: f64,
    scope_id: usize,
}

impl CoarsenCluster {
    fn total_work(&self) -> f64 {
        self.seq_cost + self.comb_cost
    }

    fn merge_from(&mut self, other: CoarsenCluster, node_costs: &[f64]) {
        self.unit_indices.extend(other.unit_indices);
        self.cone.union_with(&other.cone);
        self.writes_regs.extend(other.writes_regs);
        self.reg_reads.extend(other.reg_reads);
        self.seq_cost += other.seq_cost;
        self.comb_cost = self.cone.total_cost(node_costs);
    }

    fn take_fields(&mut self) -> CoarsenCluster {
        CoarsenCluster {
            unit_indices: std::mem::take(&mut self.unit_indices),
            cone: std::mem::replace(&mut self.cone, BitSet::new(0)),
            writes_regs: std::mem::take(&mut self.writes_regs),
            reg_reads: std::mem::take(&mut self.reg_reads),
            seq_cost: self.seq_cost,
            comb_cost: 0.0,
            scope_id: 0,
        }
    }
}

fn compact_clusters(clusters: &mut Vec<CoarsenCluster>, dropped: &[bool]) {
    let mut write_idx = 0usize;
    for (read_idx, &is_dropped) in dropped.iter().enumerate() {
        if !is_dropped {
            if write_idx != read_idx {
                clusters.swap(write_idx, read_idx);
            }
            write_idx += 1;
        }
    }
    clusters.truncate(write_idx);
}

fn cluster_pair_score(
    a: &CoarsenCluster,
    b: &CoarsenCluster,
    ti: f64,
    tj: f64,
    cap: f64,
    graph: &CombGraph,
    flat: &FlatDesign,
) -> Option<f64> {
    if ti + tj > cap * 1.6 {
        return None;
    }
    let shared = a.cone.intersection_cost(&b.cone, &graph.node_costs);
    let new_tot = ti + tj - shared;
    if new_tot > cap {
        return None;
    }
    let mut cross_bytes = 0usize;
    for &r in &a.writes_regs {
        if b.reg_reads.contains(&r) {
            cross_bytes += flat.signal(r).width.div_ceil(8) as usize;
        }
    }
    for &r in &b.writes_regs {
        if a.reg_reads.contains(&r) {
            cross_bytes += flat.signal(r).width.div_ceil(8) as usize;
        }
    }
    let score = shared + 0.05 * (cross_bytes as f64);
    (score > 0.0).then_some(score)
}

struct CombGraph {
    num_nodes: usize,
    node_costs: Vec<f64>,
    node_reads_sigs: Vec<Vec<FlatSigId>>,
    node_writes_sigs: Vec<Vec<FlatSigId>>,
    node_preds: Vec<Vec<usize>>,
    writers_by_sig: HashMap<FlatSigId, Vec<(usize, u32, u32)>>,
}

impl CombGraph {
    fn build(flat: &FlatDesign, analyzed: &AnalyzedDesign, owned_comb: &HashSet<CombNode>) -> Self {
        let num_nodes = analyzed.comb_topo.len();
        let mut node_costs = vec![0.0; num_nodes];
        let mut node_writes_iv: Vec<Vec<(FlatSigId, u32, u32)>> = vec![Vec::new(); num_nodes];
        let mut node_reads_iv: Vec<Vec<(FlatSigId, u32, u32)>> = vec![Vec::new(); num_nodes];
        let mut node_reads_sigs: Vec<Vec<FlatSigId>> = vec![Vec::new(); num_nodes];
        let mut node_writes_sigs: Vec<Vec<FlatSigId>> = vec![Vec::new(); num_nodes];

        for (idx, &cnode) in analyzed.comb_topo.iter().enumerate() {
            if owned_comb.contains(&cnode) {
                continue;
            }
            match cnode {
                CombNode::Assign(ai) => {
                    let a = &flat.assigns[ai];
                    if let Some(iv) = analysis::lvalue_interval(&a.lhs, flat) {
                        node_writes_iv[idx].push(iv);
                    }
                    analysis::collect_expr_intervals(&a.rhs, flat, &mut node_reads_iv[idx]);
                    let w = flat.signal(FlatSigId(a.lhs.signal().0)).width;
                    node_costs[idx] = width_factor(w) + 0.25 * (expr_ops(&a.rhs) as f64);
                }
                CombNode::CombBlock(bi) => {
                    let cb = &flat.comb_blocks[bi];
                    analysis::collect_stmt_comb_io(
                        &cb.stmts,
                        flat,
                        &mut node_writes_iv[idx],
                        &mut node_reads_iv[idx],
                    );
                    node_costs[idx] = stmt_cost(&cb.stmts, 0, flat);
                }
                CombNode::MemoryRead { memory, port } => {
                    let ram = &flat.memories[memory];
                    let aw = ram.address_width();
                    node_writes_iv[idx].push((
                        ram.rdata,
                        port * ram.width,
                        (port + 1) * ram.width,
                    ));
                    if !ram.synchronous && aw > 0 {
                        node_reads_iv[idx].push((ram.raddr, port * aw, (port + 1) * aw));
                    }
                    node_costs[idx] = if ram.synchronous { 1.0 } else { 4.0 };
                }
            }
            let mut rs: Vec<FlatSigId> = node_reads_iv[idx].iter().map(|&(s, _, _)| s).collect();
            rs.sort();
            rs.dedup();
            node_reads_sigs[idx] = rs;
            let mut ws: Vec<FlatSigId> = node_writes_iv[idx].iter().map(|&(s, _, _)| s).collect();
            ws.sort();
            ws.dedup();
            node_writes_sigs[idx] = ws;
        }

        let mut writers_by_sig: HashMap<FlatSigId, Vec<(usize, u32, u32)>> = HashMap::new();
        for (idx, writes) in node_writes_iv.iter().enumerate() {
            for &(sig, lo, hi) in writes {
                if flat.signal(sig).kind != SignalKind::Reg {
                    writers_by_sig.entry(sig).or_default().push((idx, lo, hi));
                }
            }
        }

        let mut node_preds: Vec<Vec<usize>> = vec![Vec::new(); num_nodes];
        let mut seen = HashSet::new();
        for (idx, reads) in node_reads_iv.iter().enumerate() {
            if owned_comb.contains(&analyzed.comb_topo[idx]) {
                continue;
            }
            seen.clear();
            for &(sig, rlo, rhi) in reads {
                if flat.signal(sig).kind == SignalKind::Reg {
                    continue;
                }
                if let Some(ws) = writers_by_sig.get(&sig) {
                    for &(w_idx, wlo, whi) in ws {
                        if w_idx < idx && rlo < whi && wlo < rhi && seen.insert(w_idx) {
                            node_preds[idx].push(w_idx);
                        }
                    }
                }
            }
        }

        Self {
            num_nodes,
            node_costs,
            node_reads_sigs,
            node_writes_sigs,
            node_preds,
            writers_by_sig,
        }
    }

    fn backward_cone_for_seeds(&self, seeds: &HashSet<FlatSigId>, flat: &FlatDesign) -> BitSet {
        let mut cone = BitSet::new(self.num_nodes);
        let mut stack = Vec::new();
        for &sig in seeds {
            if flat.signal(sig).kind == SignalKind::Reg {
                continue;
            }
            if let Some(ws) = self.writers_by_sig.get(&sig) {
                for &(w_idx, _, _) in ws {
                    if !cone.test(w_idx) {
                        cone.set(w_idx);
                        stack.push(w_idx);
                    }
                }
            }
        }
        while let Some(u) = stack.pop() {
            for &p in &self.node_preds[u] {
                if !cone.test(p) {
                    cone.set(p);
                    stack.push(p);
                }
            }
        }
        cone
    }
}

/// Computes intra-cycle RepCut partition plans aligned with `analyzed.domains`.
pub(crate) fn plan_domain_partitions(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
    options: &SimOptions,
) -> Vec<(Option<DomainPartitionPlan>, PartitionReport)> {
    analyzed
        .domains
        .iter()
        .map(|dom| plan_single_domain_partition(flat, analyzed, dom, unpacked_arrays, options))
        .collect()
}

pub(crate) fn build_partition_reports(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    results: &[(Option<DomainPartitionPlan>, PartitionReport)],
) -> Vec<(String, PartitionReport)> {
    analyzed
        .domains
        .iter()
        .zip(results.iter())
        .map(|(dom, (_, rep))| {
            let cname = flat.clocks[dom.clock.0 as usize].name.clone();
            (cname, rep.clone())
        })
        .collect()
}

fn plan_single_domain_partition(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    dom: &ClockDomainAnalysis,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
    options: &SimOptions,
) -> (Option<DomainPartitionPlan>, PartitionReport) {
    let req_t = options.threads.max(1);
    if req_t < 2 {
        return (None, PartitionReport::skipped(req_t, "threads <= 1"));
    }
    if options.enable_trace {
        return (None, PartitionReport::skipped(req_t, "tracing enabled"));
    }
    if flat.clocks.len() != 1 || analyzed.domains.len() != 1 {
        return (
            None,
            PartitionReport::skipped(req_t, "multi-clock design uses clock-domain parallelism"),
        );
    }
    if matches!(dom.batch_strategy, BatchStrategy::OpenLoopVectorized { .. }) {
        return (
            None,
            PartitionReport::skipped(
                req_t,
                "open-loop vectorized pipeline uses time-parallel batching",
            ),
        );
    }

    let active_mems: Vec<usize> = flat
        .memories
        .iter()
        .enumerate()
        .filter_map(|(mi, ram)| ram.active_on_clock(dom.clock).then_some(mi))
        .collect();
    if dom.stateful_regs.len() + active_mems.len() + dom.fused_islands.len() < 2 {
        return (
            None,
            PartitionReport::skipped(req_t, "fewer than 2 state elements"),
        );
    }

    let mut owned_comb = HashSet::new();
    for isl in &dom.fused_islands {
        owned_comb.extend(isl.owned_comb_nodes.iter().copied());
    }
    let graph = CombGraph::build(flat, analyzed, &owned_comb);

    let stateful_set: HashSet<FlatSigId> = dom.stateful_regs.iter().copied().collect();
    let mut all_seq: Vec<Stmt> = Vec::with_capacity(
        dom.stateful_reset_seq_stmts.len() + dom.stateful_unreset_seq_stmts.len(),
    );
    all_seq.extend(dom.stateful_reset_seq_stmts.iter().cloned());
    all_seq.extend(dom.stateful_unreset_seq_stmts.iter().cloned());

    let raw_costs: Vec<f64> = all_seq
        .iter()
        .map(|s| stmt_cost(std::slice::from_ref(s), 0, flat))
        .collect();
    let total_seq_cost: f64 = raw_costs.iter().sum();
    let split_thresh = (0.25 * total_seq_cost / (req_t as f64)).max(12.0);

    let mut raw_items: Vec<RawItem> = Vec::new();
    let mut written_stateful_regs: HashSet<FlatSigId> = HashSet::new();

    for (orig_order, stmt) in all_seq.into_iter().enumerate() {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        collect_stmt_sig_io(std::slice::from_ref(&stmt), &mut ws, &mut rs);
        ws.retain(|s| stateful_set.contains(s));
        let cost = raw_costs[orig_order];
        if ws.len() > 1 && cost > split_thresh {
            let mut sorted_ws: Vec<FlatSigId> = ws.iter().copied().collect();
            sorted_ws.sort();
            for r in sorted_ws {
                let filtered = analysis::filter_stmts_for_regs(
                    std::slice::from_ref(&stmt),
                    &HashSet::from([r]),
                );
                for f_stmt in filtered {
                    let mut f_ws = HashSet::new();
                    let mut f_rs = HashSet::new();
                    collect_stmt_sig_io(std::slice::from_ref(&f_stmt), &mut f_ws, &mut f_rs);
                    f_ws.retain(|s| stateful_set.contains(s));
                    let mut w_vec: Vec<FlatSigId> = f_ws.iter().copied().collect();
                    w_vec.sort();
                    written_stateful_regs.extend(w_vec.iter().copied());
                    let f_cost = stmt_cost(std::slice::from_ref(&f_stmt), 0, flat);
                    let cone = graph.backward_cone_for_seeds(&f_rs, flat);
                    raw_items.push(RawItem {
                        kind: RawItemKind::Seq {
                            orig_order,
                            stmt: f_stmt,
                            writes: w_vec.clone(),
                        },
                        writes_regs: w_vec,
                        seed_reads: f_rs,
                        seq_cost: f_cost,
                        cone,
                    });
                }
            }
        } else {
            let mut w_vec: Vec<FlatSigId> = ws.iter().copied().collect();
            w_vec.sort();
            written_stateful_regs.extend(w_vec.iter().copied());
            let cone = graph.backward_cone_for_seeds(&rs, flat);
            raw_items.push(RawItem {
                kind: RawItemKind::Seq {
                    orig_order,
                    stmt,
                    writes: w_vec.clone(),
                },
                writes_regs: w_vec,
                seed_reads: rs,
                seq_cost: cost,
                cone,
            });
        }
    }

    let mut mem_item_idx: HashMap<usize, usize> = HashMap::new();
    for &mi in &active_mems {
        let ram = &flat.memories[mi];
        let mut seeds = HashSet::new();
        if ram.clock == dom.clock {
            seeds.extend([ram.waddr, ram.wdata, ram.wmask]);
            seeds.extend(ram.enable);
        }
        if ram.synchronous && ram.read_clock == dom.clock {
            seeds.insert(ram.raddr);
            seeds.extend(ram.read_enable);
        }
        let cone = graph.backward_cone_for_seeds(&seeds, flat);
        let idx = raw_items.len();
        mem_item_idx.insert(mi, idx);
        raw_items.push(RawItem {
            kind: RawItemKind::Memory(mi),
            writes_regs: Vec::new(),
            seed_reads: seeds,
            seq_cost: 8.0,
            cone,
        });
    }

    for (ii, isl) in dom.fused_islands.iter().enumerate() {
        let mut seeds: HashSet<FlatSigId> = isl.input_signals.iter().copied().collect();
        if let Some(ref gate) = isl.gate {
            collect_expr_sigs(gate, &mut seeds);
        }
        let cone = graph.backward_cone_for_seeds(&seeds, flat);
        raw_items.push(RawItem {
            kind: RawItemKind::Island(ii),
            writes_regs: Vec::new(),
            seed_reads: seeds,
            seq_cost: 6.0 * (isl.depth as f64),
            cone,
        });
    }

    for (ai, check) in flat.assertions.iter().enumerate() {
        if check.clock == dom.clock {
            let seeds = HashSet::from([check.predicate]);
            let cone = graph.backward_cone_for_seeds(&seeds, flat);
            raw_items.push(RawItem {
                kind: RawItemKind::Assertion(ai),
                writes_regs: Vec::new(),
                seed_reads: seeds,
                seq_cost: 1.5,
                cone,
            });
        }
    }

    for &r in &dom.stateful_regs {
        if !written_stateful_regs.contains(&r) {
            raw_items.push(RawItem {
                kind: RawItemKind::UnwrittenReg(r),
                writes_regs: vec![r],
                seed_reads: HashSet::new(),
                seq_cost: 0.1,
                cone: BitSet::new(graph.num_nodes),
            });
        }
    }

    // Union-Find merges for soundness:
    // 1) Overlapping register writers.
    // 2) Asynchronous RAM readers merged with their RAM's owner.
    let mut uf = UnionFind::new(raw_items.len());
    let mut reg_first_writer: HashMap<FlatSigId, usize> = HashMap::new();
    for (idx, item) in raw_items.iter().enumerate() {
        for &r in &item.writes_regs {
            if let Some(&first) = reg_first_writer.get(&r) {
                uf.union(first, idx);
            } else {
                reg_first_writer.insert(r, idx);
            }
        }
    }

    let async_mem_set: HashSet<usize> = active_mems
        .iter()
        .copied()
        .filter(|&mi| !flat.memories[mi].synchronous)
        .collect();
    if !async_mem_set.is_empty() {
        for (idx, item) in raw_items.iter().enumerate() {
            for node_idx in item.cone.to_sorted_indices() {
                if let CombNode::MemoryRead { memory, .. } = analyzed.comb_topo[node_idx]
                    && async_mem_set.contains(&memory)
                    && let Some(&m_idx) = mem_item_idx.get(&memory)
                {
                    uf.union(m_idx, idx);
                }
            }
        }
    }

    // Collapse Union-Find groups into atomic `StateUnit`s.
    let mut group_map: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..raw_items.len() {
        group_map.entry(uf.find(i)).or_default().push(i);
    }
    let mut group_roots: Vec<usize> = group_map.keys().copied().collect();
    group_roots.sort();

    let mut units: Vec<StateUnit> = Vec::with_capacity(group_roots.len());
    for root in group_roots {
        let member_indices = &group_map[&root];
        let mut seq_stmts = Vec::new();
        let mut writes_set = HashSet::new();
        let mut memories = Vec::new();
        let mut islands = Vec::new();
        let mut assertions = Vec::new();
        let mut cone = BitSet::new(graph.num_nodes);
        let mut seed_reads = HashSet::new();
        let mut seq_cost = 0.0;

        for &mi in member_indices {
            let it = &raw_items[mi];
            seq_cost += it.seq_cost;
            cone.union_with(&it.cone);
            seed_reads.extend(it.seed_reads.iter().copied());
            match &it.kind {
                RawItemKind::Seq {
                    orig_order,
                    stmt,
                    writes,
                } => {
                    seq_stmts.push((*orig_order, stmt.clone()));
                    writes_set.extend(writes.iter().copied());
                }
                RawItemKind::Memory(mem_idx) => memories.push(*mem_idx),
                RawItemKind::Island(isl_idx) => islands.push(*isl_idx),
                RawItemKind::Assertion(a_idx) => assertions.push(*a_idx),
                RawItemKind::UnwrittenReg(r) => {
                    writes_set.insert(*r);
                }
            }
        }
        seq_stmts.sort_by_key(|(ord, _)| *ord);
        let mut writes_regs: Vec<FlatSigId> = writes_set.into_iter().collect();
        writes_regs.sort();
        memories.sort();
        islands.sort();
        assertions.sort();

        let mut reg_reads = HashSet::new();
        let mut sync_ram_reads = HashSet::new();
        let mut island_reads = HashSet::new();
        let mut record_sig = |sig: FlatSigId| {
            if stateful_set.contains(&sig) {
                reg_reads.insert(sig);
            } else if let Some(&(isl_id, _)) = analyzed.ring_output_regs.get(&sig) {
                island_reads.insert(isl_id);
            }
        };
        for &sig in &seed_reads {
            record_sig(sig);
        }
        let cone_indices = cone.to_sorted_indices();
        for &node_idx in &cone_indices {
            if let CombNode::MemoryRead { memory, .. } = analyzed.comb_topo[node_idx]
                && flat.memories[memory].synchronous
            {
                sync_ram_reads.insert(memory);
            }
            for &rsig in &graph.node_reads_sigs[node_idx] {
                record_sig(rsig);
            }
        }
        let comb_cost = cone.total_cost(&graph.node_costs);
        units.push(StateUnit {
            seq_stmts,
            writes_regs,
            memories,
            islands,
            assertions,
            cone,
            reg_reads,
            sync_ram_reads,
            island_reads,
            seq_cost,
            comb_cost,
        });
    }

    if units.len() < 2 {
        return (
            None,
            PartitionReport::skipped(req_t, "fewer than 2 atomic state units after merging"),
        );
    }

    let mut all_union_comb = BitSet::new(graph.num_nodes);
    let mut total_seq_cost = 0.0;
    for u in &units {
        all_union_comb.union_with(&u.cone);
        total_seq_cost += u.seq_cost;
    }
    let total_unique_comb_cost = all_union_comb.total_cost(&graph.node_costs);
    let total_unique_work = total_seq_cost + total_unique_comb_cost;
    let hier = build_hierarchy_info(flat, dom, &units);

    let max_k = req_t.min(units.len());
    let candidate_ks: Vec<usize> = if options.force_partition {
        vec![max_k]
    } else {
        let mut ks = Vec::new();
        let mut cur = max_k;
        while cur >= 2 {
            ks.push(cur);
            if cur == 2 {
                break;
            }
            cur = (cur / 2).max(2);
        }
        ks.dedup();
        ks
    };

    let mut best_plan: Option<DomainPartitionPlan> = None;
    let mut last_decline_report: Option<PartitionReport> = None;

    for &k in &candidate_ks {
        let (plan_opt, rep) = run_repcut_for_k(
            k,
            req_t,
            total_unique_work,
            total_unique_comb_cost,
            &units,
            &hier,
            &graph,
            flat,
            analyzed,
            dom,
            unpacked_arrays,
            options,
        );
        if let Some(plan) = plan_opt {
            let take = match &best_plan {
                None => true,
                Some(prev) => plan.report.predicted_speedup > prev.report.predicted_speedup,
            };
            if take {
                best_plan = Some(plan);
            }
        } else {
            last_decline_report = Some(rep);
        }
    }

    if let Some(plan) = best_plan {
        let rep = plan.report.clone();
        (Some(plan), rep)
    } else {
        let rep = last_decline_report
            .unwrap_or_else(|| PartitionReport::skipped(req_t, "partitioning declined"));
        (None, rep)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_repcut_for_k(
    k: usize,
    requested_threads: usize,
    total_unique_work: f64,
    total_unique_comb_cost: f64,
    units: &[StateUnit],
    hier: &HierarchyInfo,
    graph: &CombGraph,
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    dom: &ClockDomainAnalysis,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
    options: &SimOptions,
) -> (Option<DomainPartitionPlan>, PartitionReport) {
    let mut clusters: Vec<CoarsenCluster> = units
        .iter()
        .enumerate()
        .map(|(ui, u)| CoarsenCluster {
            unit_indices: vec![ui],
            cone: u.cone.clone(),
            writes_regs: u.writes_regs.iter().copied().collect(),
            reg_reads: u.reg_reads.clone(),
            seq_cost: u.seq_cost,
            comb_cost: u.comb_cost,
            scope_id: hier.unit_scopes[ui],
        })
        .collect();

    // Phase A0: O(U) hierarchy-aware bottom-up coarsening along RTL module scopes.
    let max_depth = hier.nodes.iter().map(|n| n.depth).max().unwrap_or(0);
    if clusters.len() > (k * 8).max(32) && max_depth >= 1 {
        let hier_cap = (total_unique_work / (k as f64)) * 0.92;
        for depth in (1..=max_depth).rev() {
            let mut by_scope: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
            for (ci, c) in clusters.iter().enumerate() {
                if hier.nodes[c.scope_id].depth == depth {
                    by_scope.entry(c.scope_id).or_default().push(ci);
                }
            }
            if by_scope.is_empty() {
                continue;
            }
            let mut retired = vec![false; clusters.len()];
            for (scope_id, mut members) in by_scope {
                if members.len() == 1 {
                    clusters[members[0]].scope_id = hier.nodes[scope_id].parent;
                    continue;
                }
                members.sort_by(|&a, &b| {
                    clusters[b]
                        .total_work()
                        .total_cmp(&clusters[a].total_work())
                        .then(a.cmp(&b))
                });
                let mut reps: Vec<usize> = Vec::new();
                for ci in members {
                    let ci_w = clusters[ci].total_work();
                    let mut best_rep: Option<usize> = None;
                    let mut best_shared = -1.0_f64;
                    for &rep in reps.iter().take(16) {
                        let rw = clusters[rep].total_work();
                        if rw + ci_w > hier_cap * 1.6 {
                            continue;
                        }
                        let shared = clusters[rep]
                            .cone
                            .intersection_cost(&clusters[ci].cone, &graph.node_costs);
                        if rw + ci_w - shared <= hier_cap && shared > best_shared {
                            best_shared = shared;
                            best_rep = Some(rep);
                        }
                    }
                    if let Some(rep) = best_rep {
                        let moved = clusters[ci].take_fields();
                        clusters[rep].merge_from(moved, &graph.node_costs);
                        retired[ci] = true;
                    } else {
                        reps.push(ci);
                    }
                }
                if reps.len() == 1 {
                    clusters[reps[0]].scope_id = hier.nodes[scope_id].parent;
                }
            }
            compact_clusters(&mut clusters, &retired);
        }
    }

    // Phase A1: Bottom-up agglomerative coarsening.
    // Use O(n_c) batched heavy-edge matching when cluster count exceeds 160.
    let cap = (total_unique_work / (k as f64)) * 0.55;
    while clusters.len() > (k * 4).max(160) {
        let n_c = clusters.len();
        let weights: Vec<f64> = clusters.iter().map(|c| c.total_work()).collect();
        let mut order_small: Vec<usize> = (0..n_c).collect();
        order_small.sort_by(|&a, &b| weights[a].total_cmp(&weights[b]).then(a.cmp(&b)));

        let mut reg_readers: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut reg_writers: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut node_deg = vec![0u16; graph.num_nodes];
        let mut node_clusters: Vec<Vec<usize>> = vec![Vec::new(); graph.num_nodes];
        for (ci, c) in clusters.iter().enumerate() {
            for &r in &c.writes_regs {
                reg_writers.entry(r).or_default().push(ci);
            }
            for &r in &c.reg_reads {
                reg_readers.entry(r).or_default().push(ci);
            }
            for node_idx in c.cone.to_sorted_indices() {
                let d = &mut node_deg[node_idx];
                if *d <= 24 {
                    *d += 1;
                    if *d <= 24 {
                        node_clusters[node_idx].push(ci);
                    } else {
                        node_clusters[node_idx].clear();
                        node_clusters[node_idx].shrink_to_fit();
                    }
                }
            }
        }

        let mut matched = vec![false; n_c];
        let mut seen_stamp = vec![0u32; n_c];
        let mut stamp = 0u32;
        let max_merges = n_c - (k * 4);
        let mut merges: Vec<(usize, usize)> = Vec::new();
        let mut cands = Vec::with_capacity(64);

        for &i in &order_small {
            if merges.len() >= max_merges {
                break;
            }
            if matched[i] || weights[i] >= cap {
                continue;
            }
            stamp = stamp.wrapping_add(1);
            if stamp == 0 {
                seen_stamp.fill(0);
                stamp = 1;
            }
            seen_stamp[i] = stamp;
            cands.clear();
            'gather: for &r in &clusters[i].writes_regs {
                if let Some(js) = reg_readers.get(&r) {
                    for &j in js {
                        if !matched[j] && seen_stamp[j] != stamp {
                            seen_stamp[j] = stamp;
                            cands.push(j);
                            if cands.len() >= 48 {
                                break 'gather;
                            }
                        }
                    }
                }
            }
            if cands.len() < 48 {
                'gather_rd: for &r in &clusters[i].reg_reads {
                    if let Some(js) = reg_writers.get(&r) {
                        for &j in js {
                            if !matched[j] && seen_stamp[j] != stamp {
                                seen_stamp[j] = stamp;
                                cands.push(j);
                                if cands.len() >= 48 {
                                    break 'gather_rd;
                                }
                            }
                        }
                    }
                }
            }
            if cands.len() < 48 {
                'gather_nd: for node_idx in clusters[i].cone.to_sorted_indices() {
                    if node_deg[node_idx] > 24 {
                        continue;
                    }
                    for &j in &node_clusters[node_idx] {
                        if !matched[j] && seen_stamp[j] != stamp {
                            seen_stamp[j] = stamp;
                            cands.push(j);
                            if cands.len() >= 48 {
                                break 'gather_nd;
                            }
                        }
                    }
                }
            }
            for &j in &order_small {
                if cands.len() >= 64 {
                    break;
                }
                if !matched[j] && seen_stamp[j] != stamp {
                    seen_stamp[j] = stamp;
                    cands.push(j);
                }
            }

            let ti = weights[i];
            let mut best_score = 0.0_f64;
            let mut best_j: Option<usize> = None;
            for &j in &cands {
                if let Some(score) =
                    cluster_pair_score(&clusters[i], &clusters[j], ti, weights[j], cap, graph, flat)
                    && score > best_score
                {
                    best_score = score;
                    best_j = Some(j);
                }
            }
            if let Some(j) = best_j {
                matched[i] = true;
                matched[j] = true;
                merges.push((i, j));
            }
        }
        if merges.is_empty() {
            break;
        }
        let mut removed = vec![false; n_c];
        for (i, j) in merges {
            let moved = clusters[j].take_fields();
            clusters[i].merge_from(moved, &graph.node_costs);
            removed[j] = true;
        }
        compact_clusters(&mut clusters, &removed);
    }

    while clusters.len() > k * 4 {
        let mut best_score = 0.0_f64;
        let mut best_pair: Option<(usize, usize)> = None;
        let n_c = clusters.len();
        for i in 0..n_c {
            let ti = clusters[i].total_work();
            if ti >= cap {
                continue;
            }
            for j in (i + 1)..n_c {
                let tj = clusters[j].total_work();
                if let Some(score) =
                    cluster_pair_score(&clusters[i], &clusters[j], ti, tj, cap, graph, flat)
                    && score > best_score
                {
                    best_score = score;
                    best_pair = Some((i, j));
                }
            }
        }
        let Some((i, j)) = best_pair else {
            break;
        };
        let cj = clusters.swap_remove(j);
        clusters[i].merge_from(cj, &graph.node_costs);
    }

    // Phase B: Balanced K-way greedy packing.
    let mut cluster_order: Vec<usize> = (0..clusters.len()).collect();
    cluster_order.sort_by(|&a, &b| {
        let wa = clusters[a].seq_cost + clusters[a].comb_cost;
        let wb = clusters[b].seq_cost + clusters[b].comb_cost;
        wb.total_cmp(&wa).then(a.cmp(&b))
    });

    struct PartBucket {
        clusters: Vec<usize>,
        cone: BitSet,
        seq_cost: f64,
        comb_cost: f64,
    }
    let mut buckets: Vec<PartBucket> = (0..k)
        .map(|_| PartBucket {
            clusters: Vec::new(),
            cone: BitSet::new(graph.num_nodes),
            seq_cost: 0.0,
            comb_cost: 0.0,
        })
        .collect();

    for ci in cluster_order {
        let c = &clusters[ci];
        let mut best_p = 0usize;
        let mut best_key = (f64::INFINITY, f64::INFINITY);
        for (pi, b) in buckets.iter().enumerate() {
            let added_comb = b.cone.union_cost_delta(&c.cone, &graph.node_costs);
            let added_tot = c.seq_cost + added_comb;
            let new_tot = b.seq_cost + b.comb_cost + added_tot;
            let key = (new_tot, added_tot);
            if key.0 < best_key.0 || (key.0 == best_key.0 && key.1 < best_key.1) {
                best_key = key;
                best_p = pi;
            }
        }
        let b = &mut buckets[best_p];
        b.clusters.push(ci);
        b.cone.union_with(&c.cone);
        b.seq_cost += c.seq_cost;
        b.comb_cost = b.cone.total_cost(&graph.node_costs);
    }

    buckets.retain(|b| !b.clusters.is_empty());
    let actual_k = buckets.len();
    if actual_k < 2 {
        return (
            None,
            PartitionReport::skipped(requested_threads, "clusters collapsed into 1 partition"),
        );
    }

    // Phase C: Local move refinement (up to 8 passes).
    let recompute_bucket = |b: &mut PartBucket| {
        b.cone = BitSet::new(graph.num_nodes);
        b.seq_cost = 0.0;
        for &ci in &b.clusters {
            b.cone.union_with(&clusters[ci].cone);
            b.seq_cost += clusters[ci].seq_cost;
        }
        b.comb_cost = b.cone.total_cost(&graph.node_costs);
    };

    for _pass in 0..8 {
        let (p_max, max_cost) = buckets
            .iter()
            .enumerate()
            .map(|(i, b)| (i, b.seq_cost + b.comb_cost))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        if buckets[p_max].clusters.len() <= 1 {
            break;
        }
        let mut best_move: Option<(usize /*cluster_pos*/, usize /*dst*/, f64 /*new_max*/)> = None;
        let cand_positions: Vec<usize> = if clusters.len() > 256 && buckets[p_max].clusters.len() > 64
        {
            let mut pos_list: Vec<usize> = (0..buckets[p_max].clusters.len()).collect();
            pos_list.sort_by(|&a, &b| {
                let ca = clusters[buckets[p_max].clusters[a]].total_work();
                let cb = clusters[buckets[p_max].clusters[b]].total_work();
                cb.total_cmp(&ca).then(a.cmp(&b))
            });
            pos_list.truncate(64);
            pos_list
        } else {
            (0..buckets[p_max].clusters.len()).collect()
        };
        for pos in cand_positions {
            let ci = buckets[p_max].clusters[pos];
            // Compute p_max cost without cluster `ci`.
            let mut src_cone = BitSet::new(graph.num_nodes);
            let mut src_seq = 0.0;
            for (other_pos, &other_ci) in buckets[p_max].clusters.iter().enumerate() {
                if other_pos != pos {
                    src_cone.union_with(&clusters[other_ci].cone);
                    src_seq += clusters[other_ci].seq_cost;
                }
            }
            let src_new_cost = src_seq + src_cone.total_cost(&graph.node_costs);
            for dst in 0..actual_k {
                if dst == p_max {
                    continue;
                }
                let added_comb = buckets[dst]
                    .cone
                    .union_cost_delta(&clusters[ci].cone, &graph.node_costs);
                let dst_new_cost =
                    buckets[dst].seq_cost + buckets[dst].comb_cost + clusters[ci].seq_cost + added_comb;
                let mut overall_max = src_new_cost.max(dst_new_cost);
                for (oi, ob) in buckets.iter().enumerate() {
                    if oi != p_max && oi != dst {
                        overall_max = overall_max.max(ob.seq_cost + ob.comb_cost);
                    }
                }
                if overall_max + 1e-6 < max_cost
                    && best_move.is_none_or(|(_, _, bm)| overall_max < bm)
                {
                    best_move = Some((pos, dst, overall_max));
                }
            }
        }
        let Some((pos, dst, _)) = best_move else {
            break;
        };
        let ci = buckets[p_max].clusters.swap_remove(pos);
        buckets[dst].clusters.push(ci);
        recompute_bucket(&mut buckets[p_max]);
        recompute_bucket(&mut buckets[dst]);
    }

    // Phase D: Assign state owners and classify boundary state.
    let mut part_unit_indices: Vec<Vec<usize>> = vec![Vec::new(); actual_k];
    let mut part_reg_reads: Vec<HashSet<FlatSigId>> = vec![HashSet::new(); actual_k];
    let mut part_sync_ram_reads: Vec<HashSet<usize>> = vec![HashSet::new(); actual_k];
    let mut part_island_reads: Vec<HashSet<usize>> = vec![HashSet::new(); actual_k];

    let mut reg_owner: HashMap<FlatSigId, usize> = HashMap::new();
    let mut mem_owner: HashMap<usize, usize> = HashMap::new();
    let mut island_owner: HashMap<usize, usize> = HashMap::new();

    for (pid, b) in buckets.iter().enumerate() {
        for &ci in &b.clusters {
            for &ui in &clusters[ci].unit_indices {
                part_unit_indices[pid].push(ui);
                let u = &units[ui];
                part_reg_reads[pid].extend(u.reg_reads.iter().copied());
                part_sync_ram_reads[pid].extend(u.sync_ram_reads.iter().copied());
                part_island_reads[pid].extend(u.island_reads.iter().copied());
                for &r in &u.writes_regs {
                    reg_owner.insert(r, pid);
                }
                for &mi in &u.memories {
                    mem_owner.insert(mi, pid);
                }
                for &ii in &u.islands {
                    island_owner.insert(dom.fused_islands[ii].id, pid);
                }
            }
        }
    }

    // Boundary classification across partitions.
    let mut boundary_regs: HashSet<FlatSigId> = HashSet::new();
    for (&r, &owner) in &reg_owner {
        if (0..actual_k).any(|pid| pid != owner && part_reg_reads[pid].contains(&r)) {
            boundary_regs.insert(r);
        }
    }
    let boundary_bytes: usize = boundary_regs
        .iter()
        .map(|&r| flat.signal(r).width.div_ceil(8) as usize)
        .sum();

    let mut boundary_sync_rams: HashSet<usize> = HashSet::new();
    for (&mi, &owner) in &mem_owner {
        if flat.memories[mi].synchronous
            && (0..actual_k).any(|pid| pid != owner && part_sync_ram_reads[pid].contains(&mi))
        {
            boundary_sync_rams.insert(mi);
        }
    }

    let mut boundary_islands: HashSet<usize> = HashSet::new();
    for (&isl_id, &owner) in &island_owner {
        if (0..actual_k).any(|pid| pid != owner && part_island_reads[pid].contains(&isl_id)) {
            boundary_islands.insert(isl_id);
        }
    }

    // Phase E: Profitability gate.
    let max_partition_work = buckets
        .iter()
        .map(|b| b.seq_cost + b.comb_cost)
        .fold(0.0_f64, f64::max);
    let sum_part_comb: f64 = buckets.iter().map(|b| b.comb_cost).sum();
    let predicted_speedup = predict_speedup(total_unique_work, max_partition_work, boundary_bytes);
    let comb_replication_ratio = if total_unique_comb_cost > 0.0 {
        sum_part_comb / total_unique_comb_cost
    } else {
        1.0
    };

    let make_report =
        |skip_reason: Option<String>, par_outs: usize, post_outs: usize| PartitionReport {
            requested_threads,
            num_partitions: if skip_reason.is_none() { actual_k } else { 1 },
            applied: skip_reason.is_none(),
            skip_reason,
            total_unique_work,
            max_partition_work,
            predicted_speedup,
            comb_replication_ratio,
            boundary_regs: boundary_regs.len(),
            boundary_bytes,
            boundary_sync_rams: boundary_sync_rams.len(),
            boundary_islands: boundary_islands.len(),
            parallel_outputs: par_outs,
            post_barrier_outputs: post_outs,
        };

    if !options.force_partition {
        let skip_reason = if predicted_speedup < MIN_PREDICTED_SPEEDUP {
            Some(format!(
                "predicted speedup {predicted_speedup:.2}x (including per-cycle sync cost) below {MIN_PREDICTED_SPEEDUP}x threshold"
            ))
        } else if comb_replication_ratio > 2.2 {
            Some(format!(
                "combinational replication {comb_replication_ratio:.2}x exceeds 2.2x threshold"
            ))
        } else {
            None
        };
        if skip_reason.is_some() {
            return (None, make_report(skip_reason, 0, 0));
        }
    }

    // Phase F: Finalize partition statements, private shadows, and outputs.
    let mut part_specs: Vec<PartitionSpec> = Vec::with_capacity(actual_k);
    let mut boundary_reg_uncond: HashMap<FlatSigId, bool> = HashMap::new();

    for pid in 0..actual_k {
        let mut raw_seq: Vec<(usize, Stmt)> = Vec::new();
        let mut all_regs = Vec::new();
        let mut memories = Vec::new();
        let mut islands = Vec::new();
        let mut assertions = Vec::new();
        for &ui in &part_unit_indices[pid] {
            let u = &units[ui];
            raw_seq.extend(u.seq_stmts.iter().cloned());
            all_regs.extend(u.writes_regs.iter().copied());
            memories.extend(u.memories.iter().copied());
            islands.extend(u.islands.iter().copied());
            assertions.extend(u.assertions.iter().copied());
        }
        raw_seq.sort_by_key(|(ord, _)| *ord);
        let mut seq_stmts: Vec<Stmt> = raw_seq.into_iter().map(|(_, s)| s).collect();
        all_regs.sort();
        all_regs.dedup();
        memories.sort();
        memories.dedup();
        islands.sort();
        islands.dedup();
        assertions.sort();
        assertions.dedup();

        let mut private_regs = Vec::new();
        let mut part_boundary_regs = Vec::new();
        for r in all_regs {
            if boundary_regs.contains(&r) {
                let uncond = !unpacked_arrays.contains_key(&r)
                    && analysis::is_unconditionally_assigned(&seq_stmts, r, flat.signal(r).width);
                boundary_reg_uncond.insert(r, uncond);
                part_boundary_regs.push(r);
            } else {
                private_regs.push(r);
            }
        }

        let private_set: HashSet<FlatSigId> = private_regs.iter().copied().collect();
        analysis::reorder_seq_stmts_to_reduce_shadows(&mut seq_stmts, flat, &private_set);
        let mut shadow_set: HashSet<FlatSigId> = HashSet::new();
        let mut written: HashMap<FlatSigId, Vec<(u32, u32)>> = HashMap::new();
        analysis::collect_seq_shadow_needs(
            &seq_stmts,
            &mut written,
            &mut shadow_set,
            flat,
            &private_set,
        );
        let mut private_shadows: Vec<FlatSigId> = private_regs
            .iter()
            .copied()
            .filter(|r| shadow_set.contains(r))
            .collect();
        private_shadows.sort();

        let comb_nodes: Vec<CombNode> = buckets[pid]
            .cone
            .to_sorted_indices()
            .into_iter()
            .map(|idx| analyzed.comb_topo[idx])
            .collect();

        part_specs.push(PartitionSpec {
            id: pid,
            private_regs,
            boundary_regs: part_boundary_regs,
            seq_stmts,
            private_shadows,
            memories,
            islands,
            assertions,
            comb_nodes,
            owned_outputs: Vec::new(),
            owned_output_comb_nodes: Vec::new(),
        });
    }

    // Classify top-level outputs into per-partition post-edge parallel outputs vs post-barrier outputs.
    struct OutCand {
        sig: FlatSigId,
        cone: BitSet,
        cand_owner: Option<usize>,
    }
    let mut out_cands: Vec<OutCand> = Vec::new();
    let mut port_cand_owner: HashMap<FlatSigId, usize> = HashMap::new();

    for p in &flat.ports {
        if p.dir != PortDir::Output || p.width == 0 {
            continue;
        }
        let cone = graph.backward_cone_for_seeds(&HashSet::from([p.signal]), flat);
        let mut leaf_owners: HashSet<usize> = HashSet::new();
        let mut reads_input = false;
        let check_sig = |sig: FlatSigId, owners: &mut HashSet<usize>, r_in: &mut bool| {
            let kind = flat.signal(sig).kind;
            if kind == SignalKind::PortInput {
                *r_in = true;
            } else if let Some(&o) = reg_owner.get(&sig) {
                owners.insert(o);
            } else if let Some(&(isl_id, _)) = analyzed.ring_output_regs.get(&sig)
                && let Some(&o) = island_owner.get(&isl_id)
            {
                owners.insert(o);
            }
        };
        check_sig(p.signal, &mut leaf_owners, &mut reads_input);
        for node_idx in cone.to_sorted_indices() {
            if let CombNode::MemoryRead { memory, .. } = analyzed.comb_topo[node_idx]
                && let Some(&o) = mem_owner.get(&memory)
            {
                leaf_owners.insert(o);
            }
            for &rsig in &graph.node_reads_sigs[node_idx] {
                check_sig(rsig, &mut leaf_owners, &mut reads_input);
            }
        }
        let cand_owner = if !reads_input && leaf_owners.len() == 1 {
            let o = *leaf_owners.iter().next().unwrap();
            port_cand_owner.insert(p.signal, o);
            Some(o)
        } else {
            None
        };
        out_cands.push(OutCand {
            sig: p.signal,
            cone,
            cand_owner,
        });
    }

    // Demote any candidate output whose cone contains a node writing a non-owned PortOutput.
    loop {
        let mut demoted = false;
        for oc in &mut out_cands {
            let Some(owner) = oc.cand_owner else {
                continue;
            };
            let conflict = oc.cone.to_sorted_indices().into_iter().any(|nidx| {
                graph.node_writes_sigs[nidx].iter().any(|&wsig| {
                    flat.signal(wsig).kind == SignalKind::PortOutput
                        && port_cand_owner.get(&wsig) != Some(&owner)
                })
            });
            if conflict {
                oc.cand_owner = None;
                port_cand_owner.remove(&oc.sig);
                demoted = true;
            }
        }
        if !demoted {
            break;
        }
    }

    let mut part_out_cones: Vec<BitSet> = (0..actual_k)
        .map(|_| BitSet::new(graph.num_nodes))
        .collect();
    let mut post_barrier_outputs: Vec<FlatSigId> = Vec::new();
    let mut post_barrier_cone = BitSet::new(graph.num_nodes);

    for oc in out_cands {
        if let Some(owner) = oc.cand_owner {
            part_specs[owner].owned_outputs.push(oc.sig);
            part_out_cones[owner].union_with(&oc.cone);
        } else {
            post_barrier_outputs.push(oc.sig);
            post_barrier_cone.union_with(&oc.cone);
        }
    }

    let mut parallel_outputs = 0usize;
    for (pid, ps) in part_specs.iter_mut().enumerate() {
        parallel_outputs += ps.owned_outputs.len();
        ps.owned_output_comb_nodes = part_out_cones[pid]
            .to_sorted_indices()
            .into_iter()
            .map(|idx| analyzed.comb_topo[idx])
            .collect();
    }
    let post_barrier_output_comb_nodes: Vec<CombNode> = post_barrier_cone
        .to_sorted_indices()
        .into_iter()
        .map(|idx| analyzed.comb_topo[idx])
        .collect();

    let report = make_report(None, parallel_outputs, post_barrier_outputs.len());

    let plan = DomainPartitionPlan {
        clock: dom.clock,
        partitions: part_specs,
        reg_owner,
        boundary_regs,
        boundary_reg_uncond,
        mem_owner,
        boundary_sync_rams,
        island_owner,
        boundary_islands,
        post_barrier_output_comb_nodes,
        report: report.clone(),
    };
    (Some(plan), report)
}

#[cfg(test)]
mod tests {
    use super::{MIN_PREDICTED_SPEEDUP, predict_speedup};

    /// Work metrics of real designs with their measured partitioned speedup (i9-13900).
    #[test]
    fn speedup_prediction_agrees_with_measured_designs() {
        let predict = |(_, total, max_part, bytes, _): &(&str, f64, f64, usize, f64)| {
            predict_speedup(*total, *max_part, *bytes)
        };
        let dual = [
            ("DualBoomChip K=2", 59_612.0, 30_142.0, 692, 1.44),
            ("DualBoomChip K=4", 59_654.0, 15_931.0, 9_449, 1.59),
        ];
        let triple = [
            ("TripleBoomChip K=2", 89_389.0, 57_944.0, 12_045, 1.00),
            ("TripleBoomChip K=3", 89_389.0, 30_409.0, 2_688, 1.81),
            ("TripleBoomChip K=4", 89_389.0, 29_710.0, 7_331, 1.83),
            ("TripleBoomChip K=8", 89_452.0, 15_950.0, 14_811, 1.84),
        ];
        let quad = [
            ("QuadBoomChip K=2", 119_166.0, 60_147.0, 1_377, 1.52),
            ("QuadBoomChip K=4", 119_166.0, 30_737.0, 4_044, 2.42),
            ("QuadBoomChip K=8", 119_250.0, 17_822.0, 22_852, 1.93),
        ];
        let single = [
            ("4CoreCluster K=2", 1_824.0, 912.0, 160, 0.37),
            ("4CoreCluster K=4", 1_824.0, 456.0, 160, 0.36),
            ("BoomCached K=2", 27_510.0, 14_739.0, 3_224, 0.66),
            ("BoomCached K=4", 27_510.0, 13_175.0, 6_276, 0.61),
            ("BoomSoc K=2", 29_777.0, 15_921.0, 3_055, 0.71),
            ("BoomSoc K=4", 29_777.0, 11_065.0, 4_203, 0.74),
        ];
        for case in single.iter().chain(&dual).chain(&triple).chain(&quad) {
            let (design, .., measured) = *case;
            let predicted = predict(case);
            assert_eq!(
                predicted >= MIN_PREDICTED_SPEEDUP,
                measured >= MIN_PREDICTED_SPEEDUP,
                "{design}: predicted {predicted:.2}x, measured {measured:.2}x"
            );
        }
        // More partitions is not always faster: splitting inside a tile adds boundary state.
        let fastest = quad
            .iter()
            .max_by(|a, b| predict(a).total_cmp(&predict(b)))
            .unwrap();
        assert_eq!(fastest.0, "QuadBoomChip K=4");
    }
}
