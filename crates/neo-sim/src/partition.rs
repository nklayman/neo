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

use crate::analysis::{self, AnalyzedDesign, BatchStrategy, ClockDomainAnalysis, CombNode};
use crate::array_opt::UnpackedArrayInfo;
use crate::emit::SimOptions;
use crate::fast_hash::{FastMap, FastSet};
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
    fn clear(&mut self, bit: usize) {
        self.words[bit / 64] &= !(1u64 << (bit % 64));
    }

    #[inline]
    fn test(&self, bit: usize) -> bool {
        (self.words[bit / 64] >> (bit % 64)) & 1u64 != 0
    }

    #[inline]
    fn for_each_bit(&self, mut f: impl FnMut(usize)) {
        for (wi, &w) in self.words.iter().enumerate() {
            let mut v = w;
            let base = wi * 64;
            while v != 0 {
                let tz = v.trailing_zeros() as usize;
                f(base + tz);
                v &= v - 1;
            }
        }
    }

    #[inline]
    fn any_bit(&self, mut pred: impl FnMut(usize) -> bool) -> bool {
        for (wi, &w) in self.words.iter().enumerate() {
            let mut v = w;
            let base = wi * 64;
            while v != 0 {
                let tz = v.trailing_zeros() as usize;
                if pred(base + tz) {
                    return true;
                }
                v &= v - 1;
            }
        }
        false
    }

    fn union_with(&mut self, other: &Self) {
        for (a, &b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= b;
        }
    }

    fn total_cost(&self, costs: &[f64]) -> f64 {
        let mut sum = 0.0;
        self.for_each_bit(|bit| {
            sum += costs[bit];
        });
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
}

fn expr_ops(expr: &Expr) -> usize {
    let mut total = 0usize;
    let mut stack = Vec::with_capacity(16);
    stack.push(expr);
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) | Expr::Signal { .. } => {}
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => {
                total += 1;
                stack.push(operand);
            }
            Expr::Binary { lhs, rhs, .. } => {
                total += 1;
                stack.push(lhs);
                stack.push(rhs);
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                total += 1;
                stack.push(cond);
                stack.push(then_val);
                stack.push(else_val);
            }
            Expr::Concat { parts, .. } => {
                total += parts.len();
                stack.extend(parts.iter());
            }
            Expr::Select {
                index, elements, ..
            } => {
                total += 1 + elements.len();
                stack.push(index);
                stack.extend(elements.iter());
            }
        }
    }
    total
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
    let mut total = 0.0;
    let mut stack: Vec<(&[Stmt], i32)> = Vec::with_capacity(16);
    stack.push((stmts, depth));
    while let Some((cur_stmts, d)) = stack.pop() {
        let scale = 0.5_f64.powi(d);
        for st in cur_stmts {
            match st {
                Stmt::Assign { lhs, rhs } => {
                    let w = flat.signal(FlatSigId(lhs.signal().0)).width;
                    total += scale * (width_factor(w) + 0.25 * (expr_ops(rhs) as f64));
                }
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    total += scale * (1.0 + 0.25 * (expr_ops(cond) as f64));
                    if !else_stmts.is_empty() {
                        stack.push((else_stmts, d + 1));
                    }
                    if !then_stmts.is_empty() {
                        stack.push((then_stmts, d + 1));
                    }
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    total += scale * (1.5 + 0.25 * (expr_ops(scrutinee) as f64));
                    if !default.is_empty() {
                        stack.push((default, d + 1));
                    }
                    for it in items.iter().rev() {
                        if !it.stmts.is_empty() {
                            stack.push((&it.stmts, d + 1));
                        }
                    }
                }
            }
        }
    }
    total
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
    seed_reads: FastSet<FlatSigId>,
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
    reg_reads: FastSet<FlatSigId>,
    sync_ram_reads: FastSet<usize>,
    island_reads: FastSet<usize>,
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
    path_to_scope: &mut FastMap<Vec<String>, usize>,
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
    let mut path_to_scope = FastMap::default();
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
    writes_regs: FastSet<FlatSigId>,
    reg_reads: FastSet<FlatSigId>,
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
    writers_by_sig: FastMap<FlatSigId, Vec<(usize, u32, u32)>>,
}

impl CombGraph {
    fn build(flat: &FlatDesign, analyzed: &AnalyzedDesign, owned_comb: &FastSet<CombNode>) -> Self {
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

        let mut writers_by_sig: FastMap<FlatSigId, Vec<(usize, u32, u32)>> = FastMap::default();
        for (idx, writes) in node_writes_iv.iter().enumerate() {
            for &(sig, lo, hi) in writes {
                if flat.signal(sig).kind != SignalKind::Reg {
                    writers_by_sig.entry(sig).or_default().push((idx, lo, hi));
                }
            }
        }

        let mut node_preds: Vec<Vec<usize>> = vec![Vec::new(); num_nodes];
        let mut seen = FastSet::default();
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

    fn backward_cone_for_seeds(
        &self,
        seeds: impl IntoIterator<Item = FlatSigId>,
        flat: &FlatDesign,
    ) -> BitSet {
        let mut cone = BitSet::new(self.num_nodes);
        let mut stack = Vec::new();
        for sig in seeds {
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

    let mut owned_comb = FastSet::default();
    for isl in &dom.fused_islands {
        owned_comb.extend(isl.owned_comb_nodes.iter().copied());
    }
    let graph = CombGraph::build(flat, analyzed, &owned_comb);

    let stateful_set: FastSet<FlatSigId> = dom.stateful_regs.iter().copied().collect();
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
    let mut written_stateful_regs: FastSet<FlatSigId> = FastSet::default();
    let mut ws: FastSet<FlatSigId> = FastSet::default();
    let mut rs: FastSet<FlatSigId> = FastSet::default();

    for (orig_order, stmt) in all_seq.into_iter().enumerate() {
        ws.clear();
        rs.clear();
        analysis::visit_stmt_sig_io(
            std::slice::from_ref(&stmt),
            &mut |w| {
                if stateful_set.contains(&w) {
                    ws.insert(w);
                }
            },
            &mut |r| {
                rs.insert(r);
            },
        );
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
                    let mut f_ws: FastSet<FlatSigId> = FastSet::default();
                    let mut f_rs: FastSet<FlatSigId> = FastSet::default();
                    analysis::visit_stmt_sig_io(
                        std::slice::from_ref(&f_stmt),
                        &mut |w| {
                            if stateful_set.contains(&w) {
                                f_ws.insert(w);
                            }
                        },
                        &mut |r| {
                            f_rs.insert(r);
                        },
                    );
                    let mut w_vec: Vec<FlatSigId> = f_ws.into_iter().collect();
                    w_vec.sort();
                    written_stateful_regs.extend(w_vec.iter().copied());
                    let f_cost = stmt_cost(std::slice::from_ref(&f_stmt), 0, flat);
                    let cone = graph.backward_cone_for_seeds(f_rs.iter().copied(), flat);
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
            let seed_reads = std::mem::take(&mut rs);
            let cone = graph.backward_cone_for_seeds(seed_reads.iter().copied(), flat);
            raw_items.push(RawItem {
                kind: RawItemKind::Seq {
                    orig_order,
                    stmt,
                    writes: w_vec.clone(),
                },
                writes_regs: w_vec,
                seed_reads,
                seq_cost: cost,
                cone,
            });
        }
    }

    let mut mem_item_idx: FastMap<usize, usize> = FastMap::default();
    for &mi in &active_mems {
        let ram = &flat.memories[mi];
        let mut seeds = FastSet::default();
        if ram.clock == dom.clock {
            seeds.extend([ram.waddr, ram.wdata, ram.wmask]);
            seeds.extend(ram.enable);
        }
        if ram.synchronous && ram.read_clock == dom.clock {
            seeds.insert(ram.raddr);
            seeds.extend(ram.read_enable);
        }
        let cone = graph.backward_cone_for_seeds(seeds.iter().copied(), flat);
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
        let mut seeds: FastSet<FlatSigId> = isl.input_signals.iter().copied().collect();
        if let Some(ref gate) = isl.gate {
            analysis::visit_expr_sigs(gate, |r| {
                seeds.insert(r);
            });
        }
        let cone = graph.backward_cone_for_seeds(seeds.iter().copied(), flat);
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
            let mut seeds = FastSet::default();
            seeds.insert(check.predicate);
            let cone = graph.backward_cone_for_seeds(std::iter::once(check.predicate), flat);
            raw_items.push(RawItem {
                kind: RawItemKind::Assertion(ai),
                writes_regs: Vec::new(),
                seed_reads: seeds,
                seq_cost: 1.5,
                cone,
            });
        }
    }

    let mut unwritten_regs: FastSet<FlatSigId> = FastSet::default();
    for &r in &dom.stateful_regs {
        if !written_stateful_regs.contains(&r) {
            unwritten_regs.insert(r);
            raw_items.push(RawItem {
                kind: RawItemKind::UnwrittenReg(r),
                writes_regs: vec![r],
                seed_reads: FastSet::default(),
                seq_cost: 0.1,
                cone: BitSet::new(graph.num_nodes),
            });
        }
    }

    // Union-Find merges for soundness:
    // 1) Overlapping register writers.
    // 2) Asynchronous RAM readers merged with their RAM's owner.
    let mut uf = UnionFind::new(raw_items.len());
    let mut reg_first_writer: FastMap<FlatSigId, usize> = FastMap::default();
    for (idx, item) in raw_items.iter().enumerate() {
        for &r in &item.writes_regs {
            if let Some(&first) = reg_first_writer.get(&r) {
                uf.union(first, idx);
            } else {
                reg_first_writer.insert(r, idx);
            }
        }
    }

    let async_mem_set: FastSet<usize> = active_mems
        .iter()
        .copied()
        .filter(|&mi| !flat.memories[mi].synchronous)
        .collect();
    if !async_mem_set.is_empty() {
        for (idx, item) in raw_items.iter().enumerate() {
            item.cone.for_each_bit(|node_idx| {
                if let CombNode::MemoryRead { memory, .. } = analyzed.comb_topo[node_idx]
                    && async_mem_set.contains(&memory)
                    && let Some(&m_idx) = mem_item_idx.get(&memory)
                {
                    uf.union(m_idx, idx);
                }
            });
        }
    }

    // Collapse Union-Find groups into atomic `StateUnit`s.
    let mut group_map: FastMap<usize, Vec<usize>> = FastMap::default();
    for i in 0..raw_items.len() {
        group_map.entry(uf.find(i)).or_default().push(i);
    }
    let mut group_roots: Vec<usize> = group_map.keys().copied().collect();
    group_roots.sort();

    let mut units: Vec<StateUnit> = Vec::with_capacity(group_roots.len());
    for root in group_roots {
        let member_indices = &group_map[&root];
        let mut seq_stmts = Vec::new();
        let mut writes_set = FastSet::default();
        let mut memories = Vec::new();
        let mut islands = Vec::new();
        let mut assertions = Vec::new();
        let mut cone = BitSet::new(graph.num_nodes);
        let mut seed_reads = FastSet::default();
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

        let mut reg_reads = FastSet::default();
        let mut sync_ram_reads = FastSet::default();
        let mut island_reads = FastSet::default();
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
        cone.for_each_bit(|node_idx| {
            if let CombNode::MemoryRead { memory, .. } = analyzed.comb_topo[node_idx]
                && flat.memories[memory].synchronous
            {
                sync_ram_reads.insert(memory);
            }
            for &rsig in &graph.node_reads_sigs[node_idx] {
                record_sig(rsig);
            }
        });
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

    let cg_threads = crate::emit::resolve_codegen_threads(options.codegen_threads);
    let outcomes = crate::emit::run_parallel(candidate_ks, cg_threads, |k| {
        Ok(search_repcut_for_k(
            k,
            req_t,
            total_unique_work,
            total_unique_comb_cost,
            &units,
            &hier,
            &graph,
            flat,
            dom,
            &unwritten_regs,
            options,
        ))
    })
    .expect("infallible search_repcut_for_k");

    let mut best_cand: Option<RepCutSearchResult> = None;
    let mut last_decline_report: Option<PartitionReport> = None;

    for outcome in outcomes {
        if let Some(cand) = outcome.candidate {
            let take = match &best_cand {
                None => true,
                Some(prev) => cand.report.predicted_speedup > prev.report.predicted_speedup,
            };
            if take {
                best_cand = Some(cand);
            }
        } else {
            last_decline_report = Some(outcome.report);
        }
    }

    if let Some(winner) = best_cand {
        let (plan, rep) =
            finalize_repcut_plan(winner, &units, &graph, flat, analyzed, dom, unpacked_arrays);
        (Some(plan), rep)
    } else {
        let rep = last_decline_report
            .unwrap_or_else(|| PartitionReport::skipped(req_t, "partitioning declined"));
        (None, rep)
    }
}

struct PartBucket {
    clusters: Vec<usize>,
    cone: BitSet,
    seq_cost: f64,
    comb_cost: f64,
}

fn refine_buckets_phase_c(
    buckets: &mut [PartBucket],
    clusters: &[CoarsenCluster],
    node_costs: &[f64],
    num_nodes: usize,
) {
    if buckets.is_empty() {
        return;
    }
    let actual_k = buckets.len();
    let mut p_max_refcnt: Vec<u32> = vec![0; num_nodes];
    let mut refcnt_owner: Option<usize> = None;

    for _pass in 0..8 {
        let mut bucket_costs: Vec<f64> = Vec::with_capacity(actual_k);
        let mut p_max = 0usize;
        let mut max_cost = f64::NEG_INFINITY;
        for (i, b) in buckets.iter().enumerate() {
            let c = b.seq_cost + b.comb_cost;
            bucket_costs.push(c);
            if c.total_cmp(&max_cost) != std::cmp::Ordering::Less {
                max_cost = c;
                p_max = i;
            }
        }
        if buckets[p_max].clusters.len() <= 1 {
            break;
        }
        if refcnt_owner != Some(p_max) {
            p_max_refcnt.fill(0);
            for &ci in &buckets[p_max].clusters {
                clusters[ci].cone.for_each_bit(|n| {
                    p_max_refcnt[n] += 1;
                });
            }
            refcnt_owner = Some(p_max);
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
            let mut removed_comb = 0.0;
            clusters[ci].cone.for_each_bit(|n| {
                if p_max_refcnt[n] == 1 {
                    removed_comb += node_costs[n];
                }
            });
            let src_seq = (buckets[p_max].seq_cost - clusters[ci].seq_cost).max(0.0);
            let src_comb = (buckets[p_max].comb_cost - removed_comb).max(0.0);
            let src_new_cost = src_seq + src_comb;
            for dst in 0..actual_k {
                if dst == p_max {
                    continue;
                }
                let added_comb = buckets[dst].cone.union_cost_delta(&clusters[ci].cone, node_costs);
                let dst_new_cost = bucket_costs[dst] + clusters[ci].seq_cost + added_comb;
                let mut overall_max = src_new_cost.max(dst_new_cost);
                for (oi, &oc) in bucket_costs.iter().enumerate() {
                    if oi != p_max && oi != dst {
                        overall_max = overall_max.max(oc);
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
        clusters[ci].cone.for_each_bit(|n| {
            p_max_refcnt[n] -= 1;
            if p_max_refcnt[n] == 0 {
                buckets[p_max].cone.clear(n);
            }
        });
        buckets[p_max].seq_cost = buckets[p_max]
            .clusters
            .iter()
            .map(|&c| clusters[c].seq_cost)
            .sum();
        buckets[p_max].comb_cost = buckets[p_max].cone.total_cost(node_costs);

        buckets[dst].clusters.push(ci);
        buckets[dst].cone.union_with(&clusters[ci].cone);
        buckets[dst].seq_cost += clusters[ci].seq_cost;
        buckets[dst].comb_cost = buckets[dst].cone.total_cost(node_costs);
    }
}

struct RepCutSearchResult {
    actual_k: usize,
    part_unit_indices: Vec<Vec<usize>>,
    part_cones: Vec<BitSet>,
    reg_owner: FastMap<FlatSigId, usize>,
    mem_owner: FastMap<usize, usize>,
    island_owner: FastMap<usize, usize>,
    boundary_regs: FastSet<FlatSigId>,
    boundary_sync_rams: FastSet<usize>,
    boundary_islands: FastSet<usize>,
    report: PartitionReport,
}

struct RepCutSearchOutcome {
    report: PartitionReport,
    candidate: Option<RepCutSearchResult>,
}

#[allow(clippy::too_many_arguments)]
fn search_repcut_for_k(
    k: usize,
    requested_threads: usize,
    total_unique_work: f64,
    total_unique_comb_cost: f64,
    units: &[StateUnit],
    hier: &HierarchyInfo,
    graph: &CombGraph,
    flat: &FlatDesign,
    dom: &ClockDomainAnalysis,
    unwritten_regs: &FastSet<FlatSigId>,
    options: &SimOptions,
) -> RepCutSearchOutcome {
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

        let mut reg_readers: FastMap<FlatSigId, Vec<usize>> = FastMap::default();
        let mut reg_writers: FastMap<FlatSigId, Vec<usize>> = FastMap::default();
        let mut node_deg = vec![0u16; graph.num_nodes];
        let mut node_clusters: Vec<Vec<usize>> = vec![Vec::new(); graph.num_nodes];
        for (ci, c) in clusters.iter().enumerate() {
            for &r in &c.writes_regs {
                reg_writers.entry(r).or_default().push(ci);
            }
            for &r in &c.reg_reads {
                reg_readers.entry(r).or_default().push(ci);
            }
            c.cone.for_each_bit(|node_idx| {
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
            });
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
                clusters[i].cone.any_bit(|node_idx| {
                    if node_deg[node_idx] > 24 {
                        return false;
                    }
                    for &j in &node_clusters[node_idx] {
                        if !matched[j] && seen_stamp[j] != stamp {
                            seen_stamp[j] = stamp;
                            cands.push(j);
                            if cands.len() >= 48 {
                                return true;
                            }
                        }
                    }
                    false
                });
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
        return RepCutSearchOutcome {
            report: PartitionReport::skipped(
                requested_threads,
                "clusters collapsed into 1 partition",
            ),
            candidate: None,
        };
    }

    // Phase C: Local move refinement (up to 8 passes).
    refine_buckets_phase_c(&mut buckets, &clusters, &graph.node_costs, graph.num_nodes);

    // Assign lightest partition to id = 0 so coordinator thread 0 (`step_part_0`) carries
    // the least simulation work alongside dispatch, post-barrier outputs, and host IO.
    buckets.sort_by(|a, b| {
        (a.seq_cost + a.comb_cost)
            .total_cmp(&(b.seq_cost + b.comb_cost))
            .then_with(|| a.clusters.iter().min().cmp(&b.clusters.iter().min()))
    });

    // Phase D: Assign state owners and classify boundary state.
    let mut part_unit_indices: Vec<Vec<usize>> = vec![Vec::new(); actual_k];
    let mut part_reg_reads: Vec<FastSet<FlatSigId>> = vec![FastSet::default(); actual_k];
    let mut part_sync_ram_reads: Vec<FastSet<usize>> = vec![FastSet::default(); actual_k];
    let mut part_island_reads: Vec<FastSet<usize>> = vec![FastSet::default(); actual_k];

    let mut reg_owner: FastMap<FlatSigId, usize> = FastMap::default();
    let mut mem_owner: FastMap<usize, usize> = FastMap::default();
    let mut island_owner: FastMap<usize, usize> = FastMap::default();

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

    // Boundary classification across partitions (read-only UnwrittenRegs stay private).
    let mut boundary_regs: FastSet<FlatSigId> = FastSet::default();
    for (&r, &owner) in &reg_owner {
        if !unwritten_regs.contains(&r)
            && (0..actual_k).any(|pid| pid != owner && part_reg_reads[pid].contains(&r))
        {
            boundary_regs.insert(r);
        }
    }
    let boundary_bytes: usize = boundary_regs
        .iter()
        .map(|&r| flat.signal(r).width.div_ceil(8) as usize)
        .sum();

    let mut boundary_sync_rams: FastSet<usize> = FastSet::default();
    for (&mi, &owner) in &mem_owner {
        if flat.memories[mi].synchronous
            && (0..actual_k).any(|pid| pid != owner && part_sync_ram_reads[pid].contains(&mi))
        {
            boundary_sync_rams.insert(mi);
        }
    }

    let mut boundary_islands: FastSet<usize> = FastSet::default();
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

    let make_report = |skip_reason: Option<String>| PartitionReport {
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
        parallel_outputs: 0,
        post_barrier_outputs: 0,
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
            return RepCutSearchOutcome {
                report: make_report(skip_reason),
                candidate: None,
            };
        }
    }

    let report = make_report(None);
    let part_cones = buckets.into_iter().map(|b| b.cone).collect();
    RepCutSearchOutcome {
        report: report.clone(),
        candidate: Some(RepCutSearchResult {
            actual_k,
            part_unit_indices,
            part_cones,
            reg_owner,
            mem_owner,
            island_owner,
            boundary_regs,
            boundary_sync_rams,
            boundary_islands,
            report,
        }),
    }
}

/// Phase F: Finalizes partition statements, private shadows, and outputs for the winning `K`.
fn finalize_repcut_plan(
    cand: RepCutSearchResult,
    units: &[StateUnit],
    graph: &CombGraph,
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    dom: &ClockDomainAnalysis,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
) -> (DomainPartitionPlan, PartitionReport) {
    let RepCutSearchResult {
        actual_k,
        part_unit_indices,
        part_cones,
        reg_owner,
        mem_owner,
        island_owner,
        boundary_regs,
        boundary_sync_rams,
        boundary_islands,
        mut report,
    } = cand;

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

        let target_boundary_regs: FastSet<FlatSigId> = all_regs
            .iter()
            .copied()
            .filter(|r| boundary_regs.contains(r) && !unpacked_arrays.contains_key(r))
            .collect();
        let uncond_boundary_set =
            analysis::unconditionally_assigned_regs(&seq_stmts, &target_boundary_regs, flat);

        let mut private_regs = Vec::new();
        let mut part_boundary_regs = Vec::new();
        for r in all_regs {
            if boundary_regs.contains(&r) {
                let uncond = !unpacked_arrays.contains_key(&r) && uncond_boundary_set.contains(&r);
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

        let mut comb_nodes = Vec::new();
        part_cones[pid].for_each_bit(|idx| comb_nodes.push(analyzed.comb_topo[idx]));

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
    let mut port_cand_owner: FastMap<FlatSigId, usize> = FastMap::default();
    let mut leaf_owners: FastSet<usize> = FastSet::default();

    for p in &flat.ports {
        if p.dir != PortDir::Output || p.width == 0 {
            continue;
        }
        let cone = graph.backward_cone_for_seeds(std::iter::once(p.signal), flat);
        leaf_owners.clear();
        let mut reads_input = false;
        let check_sig = |sig: FlatSigId, owners: &mut FastSet<usize>, r_in: &mut bool| {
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
        cone.for_each_bit(|node_idx| {
            if let CombNode::MemoryRead { memory, .. } = analyzed.comb_topo[node_idx]
                && let Some(&o) = mem_owner.get(&memory)
            {
                leaf_owners.insert(o);
            }
            for &rsig in &graph.node_reads_sigs[node_idx] {
                check_sig(rsig, &mut leaf_owners, &mut reads_input);
            }
        });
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
            let conflict = oc.cone.any_bit(|nidx| {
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
        part_out_cones[pid].for_each_bit(|idx| {
            ps.owned_output_comb_nodes.push(analyzed.comb_topo[idx]);
        });
    }
    let mut post_barrier_output_comb_nodes: Vec<CombNode> = Vec::new();
    post_barrier_cone.for_each_bit(|idx| {
        post_barrier_output_comb_nodes.push(analyzed.comb_topo[idx]);
    });

    report.parallel_outputs = parallel_outputs;
    report.post_barrier_outputs = post_barrier_outputs.len();

    let plan = DomainPartitionPlan {
        clock: dom.clock,
        partitions: part_specs,
        reg_owner: reg_owner.into_iter().collect(),
        boundary_regs: boundary_regs.into_iter().collect(),
        boundary_reg_uncond,
        mem_owner: mem_owner.into_iter().collect(),
        boundary_sync_rams: boundary_sync_rams.into_iter().collect(),
        island_owner: island_owner.into_iter().collect(),
        boundary_islands: boundary_islands.into_iter().collect(),
        post_barrier_output_comb_nodes,
    };
    (plan, report)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use neo_check::check_program;
    use neo_diag::DiagnosticFormatter;
    use neo_elab::elaborate;
    use neo_ir::{
        BinaryOp, BitConst, CaseItem, Expr, HwType, IrAssign, IrCombBlock, LValue, SignalId,
        SignalKind, Stmt, verify_design,
    };
    use neo_workspace::{MemorySourceProvider, Workspace};

    use super::{
        BitSet, CoarsenCluster, MIN_PREDICTED_SPEEDUP, PartBucket, expr_ops,
        plan_domain_partitions, predict_speedup, refine_buckets_phase_c, stmt_cost,
    };
    use crate::analysis;
    use crate::emit::SimOptions;
    use crate::fast_hash::FastSet;
    use crate::flatten::{FlatDesign, FlatScope, FlatSigId, FlatSignal, flatten_design};
    use crate::seq_opt::WireDefIndex;

    fn compile_test_neo(src: &str) -> (FlatDesign, crate::analysis::AnalyzedDesign) {
        let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
        let mut ws = Workspace::new();
        let prog = ws
            .load_program(
                Path::new("/proj/src/main.neo"),
                Path::new("/proj/src"),
                &provider,
            )
            .expect("load_program");
        let checked = check_program(&prog);
        if checked.has_errors() {
            let fmt = DiagnosticFormatter::new(false);
            panic!(
                "check errors:\n{}",
                fmt.format_all(&checked.diagnostics, ws.source_db())
            );
        }
        let res = elaborate(&prog, &checked);
        assert!(res.diagnostics.is_empty(), "elab diagnostics");
        let ir = res.design.expect("elaborated design");
        verify_design(&ir).expect("verify_design");
        let flat = flatten_design(&ir).expect("flatten_design");
        let analyzed = analysis::analyze_design(&flat, true).expect("analyze_design");
        (flat, analyzed)
    }

    #[test]
    fn lightest_partition_assigned_to_id_zero() {
        let src = r#"
@top
module AsymTop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(32);
  output q(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg light0(t): Int(32) = 1#32;
  reg med_a(t): Int(32) = 2#32;
  reg med_b(t): Int(32) = 3#32;
  reg heavy0(t): Int(32) = 4#32;

  logic ma1(t): Int(32) = (med_a + din) ^ (med_a << 1#5);
  logic ma2(t): Int(32) = (ma1 * 0x01000193#32) ^ (ma1 >> 3#5);

  logic mb1(t): Int(32) = (med_b + din) ^ (med_b << 2#5);
  logic mb2(t): Int(32) = (mb1 * 0x01000193#32) ^ (mb1 >> 5#5);
  logic mb3(t): Int(32) = (mb2 + mb1) ^ (mb2 << 4#5);

  logic h1(t): Int(32) = (heavy0 + din) ^ (heavy0 << 1#5);
  logic h2(t): Int(32) = (h1 * 0x9e3779b1#32) ^ (h1 >> 7#5);
  logic h3(t): Int(32) = (h2 + h1) ^ (h2 << 3#5);
  logic h4(t): Int(32) = (h3 * 0x85ebca6b#32) ^ (h3 >> 9#5);
  logic h5(t): Int(32) = (h4 + h3) ^ (h4 << 5#5);

  seq clk { light0 = light0 + din; }
  seq clk { med_a = ma2 + 1#32; }
  seq clk { med_b = mb3 + 2#32; }
  seq clk { heavy0 = h5 + 3#32; }

  assign q = light0 ^ med_a ^ med_b ^ heavy0;
}
"#;
        let (flat, analyzed) = compile_test_neo(src);
        let opts = SimOptions {
            threads: 4,
            force_partition: true,
            ..SimOptions::default()
        };
        let plans = plan_domain_partitions(&flat, &analyzed, &HashMap::new(), &opts);
        let plan = plans[0].0.as_ref().expect("expected 4 partitions");
        assert_eq!(plan.partitions.len(), 4);
        let light_sig = flat
            .signals
            .iter()
            .find(|s| s.name == "light0")
            .expect("light0")
            .id;
        assert_eq!(
            plan.reg_owner[&light_sig], 0,
            "lightest partition must be assigned id 0, got owners={:?}",
            plan.reg_owner
        );
        let comb_counts: Vec<usize> = plan.partitions.iter().map(|p| p.comb_nodes.len()).collect();
        assert_eq!(
            comb_counts[0],
            *comb_counts.iter().min().unwrap(),
            "partition 0 should hold minimum comb work: {comb_counts:?}"
        );
    }

    #[test]
    fn unwritten_reg_excluded_from_boundary_regs() {
        let src = r#"
@top
module UnwrittenRegTop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(64);
  output out_sum(Dynamic(clk)): Int(64);
} {
  let t = Dynamic(clk);
  logic never_en(t) = 0#1;
  reg cfg_ro(t): Bits(64) = 0x123456789abcdef0#64;
  reg p0(t): Int(64) = 1#64;
  reg p1(t): Int(64) = 2#64;
  reg p2(t): Int(64) = 3#64;
  reg p3(t): Int(64) = 4#64;

  seq clk {
    if never_en { cfg_ro = 0#64; }
  }
  seq clk { p0 = p0 + (p3 ^ cfg_ro.asInt()) + din; }
  seq clk { p1 = p1 + (p0 ^ cfg_ro.asInt()) + (din << 1#6); }
  seq clk { p2 = p2 + (p1 ^ cfg_ro.asInt()) + (din << 2#6); }
  seq clk { p3 = p3 + (p2 ^ cfg_ro.asInt()) + (din << 3#6); }

  assign out_sum = p0 + p1 + p2 + p3 + cfg_ro.asInt();
}
"#;
        let (flat, analyzed) = compile_test_neo(src);
        let opts = SimOptions {
            threads: 4,
            force_partition: true,
            ..SimOptions::default()
        };
        let plans = plan_domain_partitions(&flat, &analyzed, &HashMap::new(), &opts);
        let plan = plans[0].0.as_ref().expect("expected partitioned plan");

        let cfg_sig = flat
            .signals
            .iter()
            .find(|s| s.name == "cfg_ro")
            .expect("cfg_ro")
            .id;
        let dom = &analyzed.domains[0];
        assert!(dom.stateful_regs.contains(&cfg_sig));
        let mut seq_written = HashSet::new();
        let mut seq_read = HashSet::new();
        analysis::collect_stmt_sig_io(&dom.stateful_reset_seq_stmts, &mut seq_written, &mut seq_read);
        analysis::collect_stmt_sig_io(
            &dom.stateful_unreset_seq_stmts,
            &mut seq_written,
            &mut seq_read,
        );
        assert!(
            !seq_written.contains(&cfg_sig),
            "cfg_ro should be an UnwrittenReg in steady-state seq stmts"
        );
        let p0_sig = flat.signals.iter().find(|s| s.name == "p0").unwrap().id;
        let owner = plan.reg_owner[&cfg_sig];
        assert!(
            !plan.boundary_regs.contains(&cfg_sig),
            "read-only UnwrittenReg must stay out of boundary_regs"
        );
        assert!(
            plan.partitions[owner].private_regs.contains(&cfg_sig),
            "owner's private_regs must contain cfg_ro"
        );
        assert!(
            !plan.partitions[owner].boundary_regs.contains(&cfg_sig),
            "owner's boundary_regs must not contain cfg_ro"
        );
        assert!(
            plan.boundary_regs.contains(&p0_sig),
            "written cross-partition reg p0 must still be a boundary reg"
        );
    }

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

    fn make_flat(signals: Vec<FlatSignal>) -> FlatDesign {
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
            assigns: vec![],
            comb_blocks: vec![],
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

    fn refine_buckets_brute_force(
        buckets: &mut [PartBucket],
        clusters: &[CoarsenCluster],
        node_costs: &[f64],
        num_nodes: usize,
    ) {
        let actual_k = buckets.len();
        let recompute_bucket = |b: &mut PartBucket| {
            b.cone = BitSet::new(num_nodes);
            b.seq_cost = 0.0;
            for &ci in &b.clusters {
                b.cone.union_with(&clusters[ci].cone);
                b.seq_cost += clusters[ci].seq_cost;
            }
            b.comb_cost = b.cone.total_cost(node_costs);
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
            let mut best_move: Option<(usize, usize, f64)> = None;
            for pos in 0..buckets[p_max].clusters.len() {
                let ci = buckets[p_max].clusters[pos];
                let mut src_cone = BitSet::new(num_nodes);
                let mut src_seq = 0.0;
                for (other_pos, &other_ci) in buckets[p_max].clusters.iter().enumerate() {
                    if other_pos != pos {
                        src_cone.union_with(&clusters[other_ci].cone);
                        src_seq += clusters[other_ci].seq_cost;
                    }
                }
                let src_new_cost = src_seq + src_cone.total_cost(node_costs);
                for dst in 0..actual_k {
                    if dst == p_max {
                        continue;
                    }
                    let added_comb = buckets[dst]
                        .cone
                        .union_cost_delta(&clusters[ci].cone, node_costs);
                    let dst_new_cost = buckets[dst].seq_cost
                        + buckets[dst].comb_cost
                        + clusters[ci].seq_cost
                        + added_comb;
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
    }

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

    #[test]
    fn single_pass_unconditional_coverage_matches_is_unconditionally_assigned() {
        let cond = FlatSigId(0);
        let sel = FlatSigId(1);
        let val = FlatSigId(2);
        let r_whole = FlatSigId(3);
        let r_disjoint_full = FlatSigId(4);
        let r_overlap_full = FlatSigId(5);
        let r_gap = FlatSigId(6);
        let r_if_both_plus_tail = FlatSigId(7);
        let r_if_no_else = FlatSigId(8);
        let r_case_exhaustive = FlatSigId(9);
        let r_case_non_exhaustive = FlatSigId(10);
        let r_case_default_empty_arm = FlatSigId(11);
        let r_zero_width = FlatSigId(12);
        let r_ignored = FlatSigId(13);

        let flat = make_flat(vec![
            make_sig(0, "cond", SignalKind::PortInput, 1),
            make_sig(1, "sel", SignalKind::PortInput, 2),
            make_sig(2, "val", SignalKind::PortInput, 8),
            make_sig(3, "r_whole", SignalKind::Reg, 8),
            make_sig(4, "r_disjoint_full", SignalKind::Reg, 8),
            make_sig(5, "r_overlap_full", SignalKind::Reg, 8),
            make_sig(6, "r_gap", SignalKind::Reg, 8),
            make_sig(7, "r_if_both_plus_tail", SignalKind::Reg, 8),
            make_sig(8, "r_if_no_else", SignalKind::Reg, 8),
            make_sig(9, "r_case_exhaustive", SignalKind::Reg, 8),
            make_sig(10, "r_case_non_exhaustive", SignalKind::Reg, 8),
            make_sig(11, "r_case_default_empty_arm", SignalKind::Reg, 8),
            make_sig(12, "r_zero_width", SignalKind::Reg, 0),
            make_sig(13, "r_ignored", SignalKind::Reg, 8),
        ]);

        let assign_whole = |r: FlatSigId| Stmt::Assign {
            lhs: LValue::Whole {
                signal: SignalId(r.0),
            },
            rhs: sig_expr(val.0, 8),
        };
        let assign_slice = |r: FlatSigId, lo: u32, width: u32| Stmt::Assign {
            lhs: LValue::Slice {
                signal: SignalId(r.0),
                lo,
                width,
            },
            rhs: Expr::Const(BitConst::from_u64(0, width)),
        };

        let stmts = vec![
            assign_whole(r_whole),
            assign_whole(r_ignored),
            // Disjoint slices [0..3] + [3..8]
            assign_slice(r_disjoint_full, 0, 3),
            assign_slice(r_disjoint_full, 3, 5),
            // Overlapping slices [0..5] + [3..12] (clamped to width 8)
            assign_slice(r_overlap_full, 0, 5),
            assign_slice(r_overlap_full, 3, 9),
            // Gap at bit 3: [0..3] + [4..8]
            assign_slice(r_gap, 0, 3),
            assign_slice(r_gap, 4, 4),
            // If/else where both arms cover [0..4], followed by [4..8]
            Stmt::If {
                cond: sig_expr(cond.0, 1),
                then_stmts: vec![assign_whole(r_if_both_plus_tail)],
                else_stmts: vec![assign_slice(r_if_both_plus_tail, 0, 4)],
            },
            assign_slice(r_if_both_plus_tail, 4, 4),
            // If without else
            Stmt::If {
                cond: sig_expr(cond.0, 1),
                then_stmts: vec![assign_whole(r_if_no_else)],
                else_stmts: vec![],
            },
            // Exhaustive 2-bit case without default (all 4 patterns)
            Stmt::Case {
                scrutinee: sig_expr(sel.0, 2),
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2), BitConst::from_u64(1, 2)],
                        stmts: vec![assign_whole(r_case_exhaustive)],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(2, 2)],
                        stmts: vec![
                            assign_slice(r_case_exhaustive, 0, 4),
                            assign_slice(r_case_exhaustive, 4, 4),
                        ],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(3, 2)],
                        stmts: vec![assign_slice(r_case_exhaustive, 0, 6)],
                    },
                ],
                default: vec![],
                unique: false,
            },
            assign_slice(r_case_exhaustive, 6, 2),
            // Non-exhaustive 2-bit case without default (missing pattern 3)
            Stmt::Case {
                scrutinee: sig_expr(sel.0, 2),
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2), BitConst::from_u64(1, 2)],
                        stmts: vec![assign_whole(r_case_non_exhaustive)],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(2, 2)],
                        stmts: vec![assign_whole(r_case_non_exhaustive)],
                    },
                ],
                default: vec![],
                unique: false,
            },
            // Case with default but an empty item arm
            Stmt::Case {
                scrutinee: sig_expr(sel.0, 2),
                items: vec![CaseItem {
                    patterns: vec![BitConst::from_u64(0, 2)],
                    stmts: vec![],
                }],
                default: vec![assign_whole(r_case_default_empty_arm)],
                unique: false,
            },
        ];

        let target_regs = [
            r_whole,
            r_disjoint_full,
            r_overlap_full,
            r_gap,
            r_if_both_plus_tail,
            r_if_no_else,
            r_case_exhaustive,
            r_case_non_exhaustive,
            r_case_default_empty_arm,
            r_zero_width,
        ];
        let targets: FastSet<FlatSigId> = target_regs.iter().copied().collect();
        let got = analysis::unconditionally_assigned_regs(&stmts, &targets, &flat);

        assert!(!got.contains(&r_ignored));
        for &r in &target_regs {
            let expected = analysis::is_unconditionally_assigned(&stmts, r, flat.signal(r).width);
            assert_eq!(
                got.contains(&r),
                expected,
                "mismatch for signal {:?} ({})",
                r,
                flat.signal(r).name
            );
        }
        assert!(got.contains(&r_whole));
        assert!(got.contains(&r_disjoint_full));
        assert!(got.contains(&r_overlap_full));
        assert!(!got.contains(&r_gap));
        assert!(got.contains(&r_if_both_plus_tail));
        assert!(!got.contains(&r_if_no_else));
        assert!(got.contains(&r_case_exhaustive));
        assert!(!got.contains(&r_case_non_exhaustive));
        assert!(!got.contains(&r_case_default_empty_arm));
        assert!(got.contains(&r_zero_width));
    }

    #[test]
    fn phase_c_refcnt_matches_brute_force_cone_recomputation() {
        let num_nodes = 135;
        let node_costs: Vec<f64> = (0..num_nodes).map(|i| 1.0 + (i % 7) as f64 * 0.5).collect();

        let make_cluster = |bits: &[usize], seq_cost: f64| -> CoarsenCluster {
            let mut cone = BitSet::new(num_nodes);
            for &b in bits {
                cone.set(b);
            }
            let comb_cost = cone.total_cost(&node_costs);
            CoarsenCluster {
                unit_indices: vec![],
                cone,
                writes_regs: FastSet::default(),
                reg_reads: FastSet::default(),
                seq_cost,
                comb_cost,
                scope_id: 0,
            }
        };

        // Construct clusters with unique and shared nodes across multiple 64-bit words so
        // Phase C performs multiple moves and switches `p_max` across passes.
        let clusters = vec![
            make_cluster(&[0, 1, 2, 63, 64, 130], 40.0),
            make_cluster(&[1, 2, 10, 11, 64, 131], 35.0),
            make_cluster(&[2, 20, 21, 22, 65, 132], 32.0),
            make_cluster(&[30, 31, 63, 130], 28.0),
            make_cluster(&[40, 41, 42, 70], 8.0),
            make_cluster(&[50, 51, 80, 81], 6.0),
        ];

        let make_buckets = |groups: &[&[usize]]| -> Vec<PartBucket> {
            groups
                .iter()
                .map(|&cs| {
                    let mut cone = BitSet::new(num_nodes);
                    let mut seq_cost = 0.0;
                    for &ci in cs {
                        cone.union_with(&clusters[ci].cone);
                        seq_cost += clusters[ci].seq_cost;
                    }
                    let comb_cost = cone.total_cost(&node_costs);
                    PartBucket {
                        clusters: cs.to_vec(),
                        cone,
                        seq_cost,
                        comb_cost,
                    }
                })
                .collect()
        };

        let init = [&[0, 1, 2, 3][..], &[4][..], &[5][..]];
        let mut fast_buckets = make_buckets(&init);
        let mut ref_buckets = make_buckets(&init);

        refine_buckets_phase_c(&mut fast_buckets, &clusters, &node_costs, num_nodes);
        refine_buckets_brute_force(&mut ref_buckets, &clusters, &node_costs, num_nodes);

        assert!(fast_buckets[0].clusters.len() < 4);
        for (fb, rb) in fast_buckets.iter().zip(ref_buckets.iter()) {
            assert_eq!(fb.clusters, rb.clusters);
            assert_eq!(fb.cone.words, rb.cone.words);
            assert!((fb.seq_cost - rb.seq_cost).abs() < 1e-12);
            assert!((fb.comb_cost - rb.comb_cost).abs() < 1e-12);
        }
    }

    #[test]
    fn wire_def_index_filter_safe_for_available_matches_filter_safe() {
        let mut flat = make_flat(vec![
            make_sig(0, "in_a", SignalKind::PortInput, 8),
            make_sig(1, "reg_safe", SignalKind::Reg, 8),
            make_sig(2, "reg_mut", SignalKind::Reg, 8),
            make_sig(3, "w_avail_ok", SignalKind::Wire, 8),
            make_sig(4, "w_avail_chain", SignalKind::Wire, 8),
            make_sig(5, "w_avail_bad_reg", SignalKind::Wire, 8),
            make_sig(6, "w_avail_bad_dep", SignalKind::Wire, 8),
            make_sig(7, "w_outside", SignalKind::Wire, 8),
            make_sig(8, "w_multi", SignalKind::Wire, 8),
            make_sig(9, "w_cb", SignalKind::Wire, 8),
            make_sig(10, "out_avail", SignalKind::PortOutput, 8),
            make_sig(11, "out_unavail", SignalKind::PortOutput, 8),
            make_sig(12, "w_reads_out_avail", SignalKind::Wire, 8),
            make_sig(13, "w_reads_out_unavail", SignalKind::Wire, 8),
        ]);
        let add_expr = |a: u32, b: u32| Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(sig_expr(a, 8)),
            rhs: Box::new(sig_expr(b, 8)),
            width: 8,
        };
        flat.assigns = vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: add_expr(0, 1),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: sig_expr(3, 8),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: sig_expr(2, 8),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: sig_expr(7, 8),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: sig_expr(1, 8),
            },
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(8),
                    lo: 0,
                    width: 4,
                },
                rhs: Expr::Const(BitConst::from_u64(0, 4)),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(10) },
                rhs: sig_expr(1, 8),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(12) },
                rhs: sig_expr(10, 8),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(13) },
                rhs: sig_expr(11, 8),
            },
        ];
        flat.comb_blocks = vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(9) },
                rhs: sig_expr(1, 8),
            }],
        }];

        let index = WireDefIndex::build(&flat);
        let unshadowed = HashSet::from([FlatSigId(2)]);
        let avail_out = HashSet::from([FlatSigId(10)]);

        // 1. When `avail_w` covers all wires, `filter_safe_for_available` matches `filter_safe` identically.
        let all_wires = HashSet::from([
            FlatSigId(3),
            FlatSigId(4),
            FlatSigId(5),
            FlatSigId(6),
            FlatSigId(7),
            FlatSigId(8),
            FlatSigId(9),
            FlatSigId(12),
            FlatSigId(13),
        ]);
        let full_ref = index.filter_safe(&flat, &unshadowed, &all_wires, &avail_out);
        let full_fast = index.filter_safe_for_available(&flat, &unshadowed, &all_wires, &avail_out);
        assert_eq!(full_fast, full_ref);

        // 2. On a subset of `available_wires`, `filter_safe_for_available` matches `filter_safe` on all
        //    signals in `available_wires | available_outputs`.
        let sub_wires = HashSet::from([
            FlatSigId(3),
            FlatSigId(4),
            FlatSigId(5),
            FlatSigId(6),
            FlatSigId(8),
            FlatSigId(9),
            FlatSigId(12),
            FlatSigId(13),
        ]);
        let sub_ref = index.filter_safe(&flat, &unshadowed, &sub_wires, &avail_out);
        let sub_fast = index.filter_safe_for_available(&flat, &unshadowed, &sub_wires, &avail_out);
        for &s in sub_wires.iter().chain(avail_out.iter()) {
            assert_eq!(sub_fast.get(&s), sub_ref.get(&s), "mismatch on {:?}", s);
        }
        assert!(sub_fast.contains_key(&FlatSigId(3)));
        assert!(sub_fast.contains_key(&FlatSigId(4)));
        assert!(sub_fast.contains_key(&FlatSigId(10)));
        assert!(sub_fast.contains_key(&FlatSigId(12)));
        assert!(!sub_fast.contains_key(&FlatSigId(5)));
        assert!(!sub_fast.contains_key(&FlatSigId(6)));
        assert!(!sub_fast.contains_key(&FlatSigId(7)));
        assert!(!sub_fast.contains_key(&FlatSigId(13)));

        // 3. `extend_safe_for_exprs` matches `filter_safe` on reachable predicate/expression cones.
        let e_chain = sig_expr(4, 8);
        let e_bad = sig_expr(6, 8);
        let mut cone_defs = Default::default();
        let mut visited = FastSet::default();
        index.extend_safe_for_exprs(
            &flat,
            &[&e_chain, &e_bad],
            &unshadowed,
            &[&sub_wires],
            &[&avail_out],
            None,
            &mut visited,
            &mut cone_defs,
        );
        assert_eq!(cone_defs.get(&FlatSigId(4)), sub_ref.get(&FlatSigId(4)));
        assert_eq!(cone_defs.get(&FlatSigId(3)), sub_ref.get(&FlatSigId(3)));
        assert!(!cone_defs.contains_key(&FlatSigId(6)));
    }

    #[test]
    fn iterative_expr_ops_and_stmt_cost_handle_deep_trees() {
        let flat = make_flat(vec![
            make_sig(0, "c", SignalKind::PortInput, 1),
            make_sig(1, "x", SignalKind::PortInput, 8),
            make_sig(2, "r", SignalKind::Reg, 8),
        ]);
        let mut deep_expr = sig_expr(1, 8);
        for _ in 0..2000 {
            deep_expr = Expr::Mux {
                cond: Box::new(sig_expr(0, 1)),
                then_val: Box::new(deep_expr),
                else_val: Box::new(sig_expr(1, 8)),
                width: 8,
            };
        }
        assert_eq!(expr_ops(&deep_expr), 2000);

        let mut deep_stmts = vec![Stmt::Assign {
            lhs: LValue::Whole { signal: SignalId(2) },
            rhs: sig_expr(1, 8),
        }];
        for _ in 0..2000 {
            deep_stmts = vec![Stmt::If {
                cond: sig_expr(0, 1),
                then_stmts: deep_stmts,
                else_stmts: vec![],
            }];
        }
        let c = stmt_cost(&deep_stmts, 0, &flat);
        assert!(c > 1.9 && c < 2.1, "unexpected deep stmt_cost {c}");

        let mut bs = BitSet::new(200);
        for b in [0, 63, 64, 127, 128, 199] {
            bs.set(b);
        }
        bs.clear(63);
        let mut seen = Vec::new();
        bs.for_each_bit(|b| seen.push(b));
        assert_eq!(seen, vec![0, 64, 127, 128, 199]);
        assert!(bs.any_bit(|b| b == 128));
        assert!(!bs.any_bit(|b| b == 63));
    }
}
