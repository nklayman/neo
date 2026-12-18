//! Parallel multi-translation-unit C++20 simulator emission for `neo-sim`.
//!
//! Splits large designs across a shared class header (`.sim.hpp`) and up to `max_units`
//! implementation translation units (`.cpp`) using stack-allocated Frame outlining and
//! straight-line chunking, preserving single-core runtime throughput and AVX2 vectorization.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use neo_ir::{IrDesign, IrResetKind, LValue, SignalId, SignalKind, Stmt};

use crate::analysis::{
    AnalyzedDesign, BatchStrategy, ClockDomainAnalysis, CombNode, IslandResetPolicy,
    PipelineIsland, collect_expr_sigs, collect_stmt_sig_io, visit_expr_sigs,
};
use crate::comb_opt::{
    CaseSinkPlan, SchedItem, SparseCombLoop, collect_comb_idx_expr_sigs,
    collect_comb_node_read_sigs, collect_comb_node_written, collect_positive_guard_sigs,
    find_case_sinks, find_sparse_comb_loops, plan_pre_seq_guards, schedule_comb_nodes_by_guard,
    schedule_items_by_guard,
};
use crate::emit::{
    CppEmitter, DomainSteadyPlan, EmitShared, GatedGroupPlan, GuardSpanIndex,
    OwnedCombSliceMuxUpdate, PartitionEmitMode, PartitionSubset, ReadScope, SimOptions,
    build_case_children, collapse_comb_slice_mux_items, collect_case_subtree_positions,
    collect_comb_node_written_sigs, collect_slice_mux_positions, cpp_ident, cpp_type,
    island_has_comb_work, resolve_codegen_threads, run_parallel,
    split_early_late_base_pre_nodes,
};
use crate::flatten::{FlatClock, FlatDesign, FlatSigId};
use crate::mt::{self, ClockIndependenceInfo};
use crate::partition::DomainPartitionPlan;
use crate::patterns::{expr_reads_sig, match_decoded_slice_writes};
use crate::seq_opt::{
    SeqMutTracker, WireDefs, action_safe_at_pos, collect_seq_emitted_reads_filtered,
    match_indexed_seq_run,
};
use crate::{SimError, SimReport};

const EVAL_PIPE_INLINE_MAX_LINES: usize = 600;
const FRAME_METHOD_THRESHOLD_LINES: usize = 1500;
const OUTLINE_COMB_GUARD_LINES: usize = 100;
const OUTLINE_SEQ_IF_LINES: usize = 80;
const OUTLINE_SEQ_CASE_LINES: usize = 120;
const OUTLINE_SEQ_CASE_GROUP_LINES: usize = 300;
const OUTLINE_SEQ_CASE_MAX_ARMS: usize = 64;
const CHUNK_TARGET_LINES: usize = 1600;
const SINGLE_CHUNK_INLINE_MAX_LINES: usize = 2000;

/// Options controlling split multi-TU C++20 code generation.
#[derive(Debug, Clone)]
pub struct SplitSimOptions {
    pub sim: SimOptions,
    /// Target maximum number of `.cpp` translation units to generate.
    pub max_units: usize,
    /// Header filename included at the top of each `.cpp` TU (e.g. `"BoomSoc.sim.hpp"`).
    pub header_name: String,
    /// Filename stem for generated `.cpp` units (`"{unit_stem}_0.cpp"`, ...).
    pub unit_stem: String,
}

/// One generated C++20 implementation translation unit.
#[derive(Debug, Clone)]
pub struct SplitUnit {
    /// Output filename (e.g. `"BoomSoc_0.cpp"`).
    pub filename: String,
    /// Full C++20 source contents of this translation unit.
    pub source: String,
}

/// Complete split simulator output: shared header plus parallel `.cpp` translation units.
#[derive(Debug, Clone)]
pub struct SplitSimOutput {
    pub header: String,
    pub units: Vec<SplitUnit>,
    pub report: SimReport,
}

/// Compiles `design` into a shared `.sim.hpp` header and parallel `.cpp` translation units.
pub fn emit_sim_split(
    design: &IrDesign,
    options: &SplitSimOptions,
) -> Result<SplitSimOutput, SimError> {
    emit_sim_split_with_report(design, options)
}

/// Compiles `design` into a shared `.sim.hpp` header, parallel `.cpp` TUs, and a [`SimReport`].
pub fn emit_sim_split_with_report(
    design: &IrDesign,
    options: &SplitSimOptions,
) -> Result<SplitSimOutput, SimError> {
    let prep = crate::prepare_sim_inputs(design, &options.sim)?;
    let mut output = emit_sim_split_with_mt(
        &prep.flat,
        &prep.analyzed,
        &prep.clock_indep,
        &prep.partition_plans,
        options,
    )?;
    output.report.intra_cycle_partitions = prep.intra_cycle_partitions;
    Ok(output)
}

/// Emits a split multi-TU C++20 simulator from pre-analyzed design structures.
pub(crate) fn emit_sim_split_with_mt(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    clock_indep: &ClockIndependenceInfo,
    partition_plans: &[Option<DomainPartitionPlan>],
    options: &SplitSimOptions,
) -> Result<SplitSimOutput, SimError> {
    let shared = EmitShared::new_with_mt(
        flat,
        analyzed,
        &options.sim,
        None,
        clock_indep,
        partition_plans,
    );
    let mut report = crate::build_sim_report(flat, analyzed, &options.sim, Vec::new());
    report.independent_clock_domains = clock_indep.all_independent;

    let emitter = SplitEmitter { shared: &shared };
    let (header, units) = emitter.emit_all(options)?;
    Ok(SplitSimOutput {
        header,
        units,
        report,
    })
}

// ============================================================================
// AST Line Estimators
// ============================================================================

fn est_stmt_lines(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Assign { .. } => 1,
        Stmt::If {
            then_stmts,
            else_stmts,
            ..
        } => {
            let then_l: usize = then_stmts.iter().map(est_stmt_lines).sum();
            let else_l: usize = else_stmts.iter().map(est_stmt_lines).sum();
            2 + then_l + if else_stmts.is_empty() { 0 } else { 1 + else_l }
        }
        Stmt::Case { items, default, .. } => {
            let arms_l: usize = items
                .iter()
                .map(|it| 1 + it.stmts.iter().map(est_stmt_lines).sum::<usize>())
                .sum();
            let def_l: usize = if default.is_empty() {
                0
            } else {
                1 + default.iter().map(est_stmt_lines).sum::<usize>()
            };
            2 + arms_l + def_l
        }
    }
}

fn est_comb_node_lines(node: CombNode, flat: &FlatDesign) -> usize {
    match node {
        CombNode::MemoryRead { .. } | CombNode::Assign(_) => 1,
        CombNode::CombBlock(bi) => {
            if flat.submodule_eval_blocks.contains_key(&bi) {
                1
            } else {
                flat.comb_blocks[bi]
                    .stmts
                    .iter()
                    .map(est_stmt_lines)
                    .sum::<usize>()
                    .max(1)
            }
        }
    }
}

fn est_comb_subtree_lines(
    node: CombNode,
    case_children: &HashMap<CombNode, Vec<CombNode>>,
    flat: &FlatDesign,
) -> usize {
    let mut total = 0usize;
    let mut stack = vec![node];
    let mut seen = HashSet::new();
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        total += est_comb_node_lines(cur, flat);
        if let Some(children) = case_children.get(&cur) {
            stack.extend(children.iter().copied());
        }
    }
    total
}

fn est_eval_pipe_lines(isl: &PipelineIsland, flat: &FlatDesign) -> usize {
    let mut total = 4usize + isl.output_regs.len();
    for stage in &isl.stages {
        for &cnode in &stage.comb_nodes {
            total += est_comb_node_lines(cnode, flat);
        }
        for stmt in &stage.seq_stmts {
            total += est_stmt_lines(stmt);
        }
        total += stage.regs.len() + 2;
    }
    total
}

// ============================================================================
// Split Job / Method Representation & LPT Bin Packing
// ============================================================================

struct SplitMethod {
    stable_id: usize,
    code: String,
    lines: usize,
    affinity: Option<String>,
}

struct AffinityCluster {
    min_id: usize,
    total_weight: usize,
    methods: Vec<SplitMethod>,
}

#[inline]
fn method_weight(m: &SplitMethod) -> usize {
    m.code.len() + m.lines * 32
}

fn pack_methods_lpt(
    methods: Vec<SplitMethod>,
    max_units: usize,
    header_name: &str,
    unit_stem: &str,
) -> Vec<SplitUnit> {
    let u_target = max_units.max(1);
    let total_all_weight: usize = methods.iter().map(method_weight).sum();
    let avg_weight = (total_all_weight / u_target).max(1);

    let mut grouped: BTreeMap<String, Vec<SplitMethod>> = BTreeMap::new();
    let mut clusters: Vec<AffinityCluster> = Vec::new();
    for m in methods {
        if let Some(ref key) = m.affinity {
            grouped.entry(key.clone()).or_default().push(m);
        } else {
            clusters.push(AffinityCluster {
                min_id: m.stable_id,
                total_weight: method_weight(&m),
                methods: vec![m],
            });
        }
    }
    for (_, mut ms) in grouped {
        ms.sort_by_key(|m| m.stable_id);
        let group_weight: usize = ms.iter().map(method_weight).sum();
        if u_target > 1
            && ms.len() > 1
            && group_weight
                .saturating_mul(2)
                .saturating_mul(u_target)
                > total_all_weight.saturating_mul(3)
        {
            // Break oversized affinity groups into contiguous sub-clusters so `max_units`
            // compiler workers do not starve when `K < max_units` or one partition dominates.
            let mut cur_methods: Vec<SplitMethod> = Vec::new();
            let mut cur_weight = 0usize;
            for m in ms {
                let w = method_weight(&m);
                if !cur_methods.is_empty() && cur_weight + w > avg_weight {
                    let min_id = cur_methods.iter().map(|x| x.stable_id).min().unwrap_or(0);
                    clusters.push(AffinityCluster {
                        min_id,
                        total_weight: cur_weight,
                        methods: std::mem::take(&mut cur_methods),
                    });
                    cur_weight = 0;
                }
                cur_weight += w;
                cur_methods.push(m);
            }
            if !cur_methods.is_empty() {
                let min_id = cur_methods.iter().map(|x| x.stable_id).min().unwrap_or(0);
                clusters.push(AffinityCluster {
                    min_id,
                    total_weight: cur_weight,
                    methods: cur_methods,
                });
            }
        } else {
            let min_id = ms.iter().map(|m| m.stable_id).min().unwrap_or(0);
            clusters.push(AffinityCluster {
                min_id,
                total_weight: group_weight,
                methods: ms,
            });
        }
    }

    let u = u_target.min(clusters.len().max(1));
    clusters.sort_by_key(|c| (Reverse(c.total_weight), c.min_id));

    let mut bins: Vec<(usize, Vec<AffinityCluster>)> = (0..u).map(|_| (0, Vec::new())).collect();
    for cluster in clusters {
        let best_idx = bins
            .iter()
            .enumerate()
            .min_by_key(|(idx, (load, _))| (*load, *idx))
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        bins[best_idx].0 += cluster.total_weight;
        bins[best_idx].1.push(cluster);
    }

    let mut units = Vec::with_capacity(u);
    for (idx, (_, mut assigned)) in bins.into_iter().enumerate() {
        assigned.sort_by_key(|c| c.min_id);
        let mut src = format!("#include \"{header_name}\"\n\n");
        for cluster in assigned {
            for m in cluster.methods {
                src.push_str(&m.code);
                if !src.ends_with("\n\n") {
                    if !src.ends_with('\n') {
                        src.push('\n');
                    }
                    src.push('\n');
                }
            }
        }
        units.push(SplitUnit {
            filename: format!("{unit_stem}_{idx}.cpp"),
            source: src,
        });
    }
    units
}

// ============================================================================
// Frame Planning for Large Comb & Seq Sections
// ============================================================================

#[derive(Copy, Clone)]
enum FrameCombItem {
    Node(CombNode),
    SparseLoop(usize),
    SliceMux(usize),
}

enum CombSpanUnit {
    Single {
        pos: usize,
        est_lines: usize,
    },
    GuardSpan {
        root_guard: FlatSigId,
        start: usize,
        end: usize,
        est_lines: usize,
        outlined_idx: Option<usize>,
    },
}

#[derive(Clone)]
struct FrameFieldInit {
    cpp_decl: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
enum CombFuncOwner {
    Driver,
    Chunk(usize),
    OutlinedGuard(usize),
}

struct CombFramePlan {
    visible_items: Vec<FrameCombItem>,
    guards_per_pos: Vec<Vec<FlatSigId>>,
    case_sinks: CaseSinkPlan,
    sparse_loops: Vec<SparseCombLoop>,
    slice_mux_updates: Vec<OwnedCombSliceMuxUpdate>,
    dst_map: HashMap<FlatSigId, String>,
    read_overrides: HashMap<FlatSigId, String>,
    frame_wires: HashSet<FlatSigId>,
    uninit_frame_fields: Vec<FrameFieldInit>,
    zero_frame_fields: Vec<FrameFieldInit>,
    zero_inits: Vec<String>,
    anchored_decls: BTreeMap<(usize, usize), Vec<FlatSigId>>,
    func_locals: HashMap<CombFuncOwner, Vec<(FlatSigId, bool)>>,
    inline_init_pos: HashMap<usize, FlatSigId>,
    units: Vec<CombSpanUnit>,
    chunks: Vec<Vec<usize>>,
    need_chunks: bool,
}

#[derive(Clone)]
enum SeqChunkOp {
    Range {
        start: usize,
        end: usize,
        init_mutated: HashSet<FlatSigId>,
    },
    CallOutlined {
        stmt_idx: usize,
        outlined_idx: usize,
        init_mutated: HashSet<FlatSigId>,
    },
    CallOutlinedCase {
        stmt_idx: usize,
        outlined_idx: usize,
        groups: Vec<(usize, usize)>,
        has_default: bool,
        init_mutated: HashSet<FlatSigId>,
    },
}

struct SeqChunkPlan {
    ops: Vec<SeqChunkOp>,
    chunks: Vec<Vec<SeqChunkOp>>,
    inline_in_driver: Vec<SeqChunkOp>,
}

fn add_interval(intervals: &mut Vec<(u32, u32)>, lo: u32, hi: u32) {
    if lo >= hi {
        return;
    }
    intervals.push((lo, hi));
    intervals.sort_unstable();
    let mut write = 0usize;
    for i in 0..intervals.len() {
        let (s, e) = intervals[i];
        if write > 0 && s <= intervals[write - 1].1 {
            intervals[write - 1].1 = intervals[write - 1].1.max(e);
        } else {
            intervals[write] = (s, e);
            write += 1;
        }
    }
    intervals.truncate(write);
}

fn intersect_intervals(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let s = a[i].0.max(b[j].0);
        let e = a[i].1.min(b[j].1);
        if s < e {
            out.push((s, e));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

#[inline]
fn is_full_cover(intervals: &[(u32, u32)], total_w: u32) -> bool {
    intervals == [(0, total_w)]
}

fn stmt_covers_sig_before_read(
    stmts: &[Stmt],
    sig: SignalId,
    total_w: u32,
    initial: &[(u32, u32)],
) -> Option<Vec<(u32, u32)>> {
    let mut cur = initial.to_vec();
    for stmt in stmts {
        if is_full_cover(&cur, total_w) {
            return Some(cur);
        }
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                if expr_reads_sig(rhs, sig) {
                    return None;
                }
                if lhs.signal() == sig {
                    match *lhs {
                        LValue::Whole { .. } => add_interval(&mut cur, 0, total_w),
                        LValue::Slice { lo, width, .. } => {
                            add_interval(&mut cur, lo, (lo + width).min(total_w))
                        }
                    }
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                if expr_reads_sig(cond, sig) {
                    return None;
                }
                let c_then = stmt_covers_sig_before_read(then_stmts, sig, total_w, &cur)?;
                let c_else = stmt_covers_sig_before_read(else_stmts, sig, total_w, &cur)?;
                cur = intersect_intervals(&c_then, &c_else);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                if expr_reads_sig(scrutinee, sig) || default.is_empty() {
                    return None;
                }
                let mut joined = stmt_covers_sig_before_read(default, sig, total_w, &cur)?;
                for item in items {
                    let c_arm = stmt_covers_sig_before_read(&item.stmts, sig, total_w, &cur)?;
                    joined = intersect_intervals(&joined, &c_arm);
                }
                cur = joined;
            }
        }
    }
    Some(cur)
}

struct CombBlockCoverSummary {
    covered: HashMap<FlatSigId, Vec<(u32, u32)>>,
    unshielded_reads: HashSet<FlatSigId>,
    needs_exact: HashSet<FlatSigId>,
    kills_unwritten: bool,
}

#[derive(Default)]
struct CombBlockCoverCache {
    cache: HashMap<usize, CombBlockCoverSummary>,
}

fn mark_cover_read(
    r: FlatSigId,
    flat: &FlatDesign,
    cur: &HashMap<FlatSigId, Vec<(u32, u32)>>,
    unshielded: &mut HashSet<FlatSigId>,
    needs_exact: &mut HashSet<FlatSigId>,
) {
    let w = flat.signal(r).width;
    if cur.get(&r).is_some_and(|iv| is_full_cover(iv, w)) {
        return;
    }
    unshielded.insert(r);
    if cur.get(&r).is_some_and(|iv| !iv.is_empty()) {
        needs_exact.insert(r);
    }
}

fn prune_partial_on_barrier(
    cur: &mut HashMap<FlatSigId, Vec<(u32, u32)>>,
    needs_exact: &mut HashSet<FlatSigId>,
    flat: &FlatDesign,
) -> bool {
    cur.retain(|&sig, iv| {
        let w = flat.signal(sig).width;
        if is_full_cover(iv, w) {
            true
        } else {
            if !iv.is_empty() {
                needs_exact.insert(sig);
            }
            false
        }
    });
    true
}

fn summarize_stmts_cover(
    stmts: &[Stmt],
    flat: &FlatDesign,
    cur: &mut HashMap<FlatSigId, Vec<(u32, u32)>>,
    unshielded: &mut HashSet<FlatSigId>,
    needs_exact: &mut HashSet<FlatSigId>,
) -> bool {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                visit_expr_sigs(rhs, |r| {
                    mark_cover_read(r, flat, cur, unshielded, needs_exact);
                });
                let w_sig = FlatSigId(lhs.signal().0);
                if !unshielded.contains(&w_sig) {
                    let total_w = flat.signal(w_sig).width;
                    let iv = cur.entry(w_sig).or_default();
                    if !is_full_cover(iv, total_w) {
                        match *lhs {
                            LValue::Whole { .. } => add_interval(iv, 0, total_w),
                            LValue::Slice { lo, width, .. } => {
                                add_interval(iv, lo, (lo + width).min(total_w))
                            }
                        }
                    }
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                visit_expr_sigs(cond, |r| {
                    mark_cover_read(r, flat, cur, unshielded, needs_exact);
                });
                let mut t_cur = HashMap::new();
                let mut t_u = HashSet::new();
                let t_kills =
                    summarize_stmts_cover(then_stmts, flat, &mut t_cur, &mut t_u, needs_exact);
                let mut e_cur = HashMap::new();
                let mut e_u = HashSet::new();
                let e_kills =
                    summarize_stmts_cover(else_stmts, flat, &mut e_cur, &mut e_u, needs_exact);
                for r in t_u.into_iter().chain(e_u.into_iter()) {
                    mark_cover_read(r, flat, cur, unshielded, needs_exact);
                }
                for (sig, t_iv) in t_cur {
                    if unshielded.contains(&sig) {
                        continue;
                    }
                    let w = flat.signal(sig).width;
                    if cur.get(&sig).is_some_and(|iv| is_full_cover(iv, w)) {
                        continue;
                    }
                    if let Some(e_iv) = e_cur.get(&sig) {
                        let inter = intersect_intervals(&t_iv, e_iv);
                        if !inter.is_empty() {
                            let dst = cur.entry(sig).or_default();
                            for (lo, hi) in inter {
                                add_interval(dst, lo, hi);
                            }
                        }
                    }
                }
                if t_kills || e_kills {
                    return prune_partial_on_barrier(cur, needs_exact, flat);
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                visit_expr_sigs(scrutinee, |r| {
                    mark_cover_read(r, flat, cur, unshielded, needs_exact);
                });
                if default.is_empty() {
                    return prune_partial_on_barrier(cur, needs_exact, flat);
                }
                let mut joined_cur = HashMap::new();
                let mut def_u = HashSet::new();
                let mut any_kills = summarize_stmts_cover(
                    default,
                    flat,
                    &mut joined_cur,
                    &mut def_u,
                    needs_exact,
                );
                for r in def_u {
                    mark_cover_read(r, flat, cur, unshielded, needs_exact);
                }
                joined_cur.retain(|sig, _| !unshielded.contains(sig));
                for item in items {
                    let mut arm_cur = HashMap::new();
                    let mut arm_u = HashSet::new();
                    if summarize_stmts_cover(
                        &item.stmts,
                        flat,
                        &mut arm_cur,
                        &mut arm_u,
                        needs_exact,
                    ) {
                        any_kills = true;
                    }
                    for r in arm_u {
                        mark_cover_read(r, flat, cur, unshielded, needs_exact);
                    }
                    if !joined_cur.is_empty() {
                        joined_cur.retain(|sig, j_iv| {
                            if unshielded.contains(sig) {
                                return false;
                            }
                            if let Some(a_iv) = arm_cur.get(sig) {
                                let inter = intersect_intervals(j_iv, a_iv);
                                if !inter.is_empty() {
                                    *j_iv = inter;
                                    return true;
                                }
                            }
                            false
                        });
                    }
                }
                for (sig, iv) in joined_cur {
                    if !unshielded.contains(&sig) {
                        let w = flat.signal(sig).width;
                        if !cur.get(&sig).is_some_and(|c| is_full_cover(c, w)) {
                            let dst = cur.entry(sig).or_default();
                            for (lo, hi) in iv {
                                add_interval(dst, lo, hi);
                            }
                        }
                    }
                }
                if any_kills {
                    return prune_partial_on_barrier(cur, needs_exact, flat);
                }
            }
        }
    }
    false
}

impl CombBlockCoverCache {
    fn eval_block(
        &mut self,
        bi: usize,
        sig: FlatSigId,
        total_w: u32,
        covered: &[(u32, u32)],
        flat: &FlatDesign,
    ) -> Option<Vec<(u32, u32)>> {
        let summary = self.cache.entry(bi).or_insert_with(|| {
            let mut covered_map = HashMap::new();
            let mut unshielded_reads = HashSet::new();
            let mut needs_exact = HashSet::new();
            let kills_unwritten = summarize_stmts_cover(
                &flat.comb_blocks[bi].stmts,
                flat,
                &mut covered_map,
                &mut unshielded_reads,
                &mut needs_exact,
            );
            CombBlockCoverSummary {
                covered: covered_map,
                unshielded_reads,
                needs_exact,
                kills_unwritten,
            }
        });
        if summary.needs_exact.contains(&sig)
            || ((summary.kills_unwritten || summary.unshielded_reads.contains(&sig))
                && !covered.is_empty())
        {
            return stmt_covers_sig_before_read(
                &flat.comb_blocks[bi].stmts,
                SignalId(sig.0),
                total_w,
                covered,
            );
        }
        if covered.is_empty() {
            if summary.unshielded_reads.contains(&sig) {
                return None;
            }
            if summary.kills_unwritten {
                return summary
                    .covered
                    .get(&sig)
                    .filter(|iv| is_full_cover(iv, total_w))
                    .cloned();
            }
        }
        let mut out = covered.to_vec();
        if let Some(ivs) = summary.covered.get(&sig) {
            for &(lo, hi) in ivs {
                add_interval(&mut out, lo, hi);
            }
        }
        Some(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn can_skip_frame_zero_init(
    sig: FlatSigId,
    sig_positions: &HashMap<FlatSigId, Vec<usize>>,
    guards_per_pos: &[Vec<FlatSigId>],
    visible_items: &[FrameCombItem],
    slice_mux_updates: &[OwnedCombSliceMuxUpdate],
    case_children: &HashMap<CombNode, Vec<CombNode>>,
    unpacked_arrays: &HashMap<FlatSigId, crate::array_opt::UnpackedArrayInfo>,
    cover_cache: &mut CombBlockCoverCache,
    flat: &FlatDesign,
) -> bool {
    if unpacked_arrays.contains_key(&sig) {
        return false;
    }
    let total_w = flat.signal(sig).width;
    if total_w == 0 {
        return false;
    }
    let Some(positions) = sig_positions.get(&sig) else {
        return false;
    };
    let mut sorted = positions.clone();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return false;
    }
    let sig_id = SignalId(sig.0);
    let mut covered: Vec<(u32, u32)> = Vec::new();
    for p in sorted {
        if !guards_per_pos[p].is_empty() {
            return false;
        }
        match visible_items[p] {
            FrameCombItem::SliceMux(si) => {
                if slice_mux_updates[si].dst_sig == sig {
                    return true;
                }
                return false;
            }
            FrameCombItem::Node(cnode) => {
                if case_children.contains_key(&cnode) {
                    return false;
                }
                match cnode {
                    CombNode::Assign(ai) => {
                        let assign = &flat.assigns[ai];
                        if expr_reads_sig(&assign.rhs, sig_id) || assign.lhs.signal() != sig_id {
                            return false;
                        }
                        match assign.lhs {
                            LValue::Whole { .. } => add_interval(&mut covered, 0, total_w),
                            LValue::Slice { lo, width, .. } => {
                                add_interval(&mut covered, lo, (lo + width).min(total_w))
                            }
                        }
                    }
                    CombNode::CombBlock(bi) => {
                        let Some(new_cov) =
                            cover_cache.eval_block(bi, sig, total_w, &covered, flat)
                        else {
                            return false;
                        };
                        covered = new_cov;
                    }
                    CombNode::MemoryRead { .. } => return false,
                }
            }
            FrameCombItem::SparseLoop(_) => return false,
        }
        if is_full_cover(&covered, total_w) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn plan_comb_frame(
    shared: &EmitShared<'_>,
    scheduled_items: Vec<FrameCombItem>,
    guards_map: &HashMap<CombNode, Vec<FlatSigId>>,
    sparse_loops: Vec<SparseCombLoop>,
    external_uses: &HashSet<FlatSigId>,
    base_overrides: &HashMap<FlatSigId, String>,
    preset_dsts: &HashMap<FlatSigId, String>,
    preset_zero_inits: &[(FlatSigId, String)],
    preserve_unconditional_c_wires: bool,
    extra_shadows: &[FlatSigId],
    frame_var: &str,
) -> CombFramePlan {
    let flat = shared.flat;
    let empty_skip = HashSet::new();
    let scheduled_nodes: Vec<CombNode> = scheduled_items
        .iter()
        .filter_map(|it| match *it {
            FrameCombItem::Node(n) => Some(n),
            FrameCombItem::SparseLoop(_) | FrameCombItem::SliceMux(_) => None,
        })
        .collect();
    let mut case_ext_uses = external_uses.clone();
    for &cnode in &scheduled_nodes {
        if let Some(gs) = guards_map.get(&cnode) {
            case_ext_uses.extend(gs.iter().copied());
        }
    }
    let case_sinks = find_case_sinks(&scheduled_nodes, &case_ext_uses, &empty_skip, flat);
    let raw_visible_items: Vec<FrameCombItem> = scheduled_items
        .into_iter()
        .filter(|it| match *it {
            FrameCombItem::Node(n) => !case_sinks.sunk_nodes.contains(&n),
            FrameCombItem::SparseLoop(_) | FrameCombItem::SliceMux(_) => true,
        })
        .collect();

    let raw_guards_per_pos: Vec<Vec<FlatSigId>> = raw_visible_items
        .iter()
        .map(|it| match *it {
            FrameCombItem::Node(n) => guards_map.get(&n).cloned().unwrap_or_default(),
            FrameCombItem::SparseLoop(_) | FrameCombItem::SliceMux(_) => Vec::new(),
        })
        .collect();

    let case_children = build_case_children(&case_sinks);
    let (visible_items, guards_per_pos, slice_mux_updates) = collapse_comb_slice_mux_items(
        raw_visible_items,
        raw_guards_per_pos,
        |it| match it {
            FrameCombItem::Node(n) => Some(n),
            _ => None,
        },
        FrameCombItem::SliceMux,
        &case_children,
        flat,
        &shared.unpacked_arrays,
    );
    let guard_slices: Vec<&[FlatSigId]> = guards_per_pos.iter().map(Vec::as_slice).collect();
    let guard_span = GuardSpanIndex::build(&guard_slices);

    let mut sig_positions: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    let mut all_written_wires: Vec<FlatSigId> = Vec::new();
    for (pos, &it) in visible_items.iter().enumerate() {
        match it {
            FrameCombItem::Node(cnode) => {
                collect_case_subtree_positions(
                    cnode,
                    pos,
                    &case_children,
                    flat,
                    preset_dsts,
                    base_overrides,
                    &mut sig_positions,
                    &mut all_written_wires,
                );
            }
            FrameCombItem::SparseLoop(li) => {
                let lp = &sparse_loops[li];
                for &r in &lp.reads {
                    if !preset_dsts.contains_key(&r) && !base_overrides.contains_key(&r) {
                        sig_positions.entry(r).or_default().push(pos);
                    }
                }
                for t in &lp.targets {
                    sig_positions.entry(t.dst_sig).or_default().push(pos);
                    all_written_wires.push(t.dst_sig);
                }
            }
            FrameCombItem::SliceMux(si) => {
                collect_slice_mux_positions(
                    &slice_mux_updates[si],
                    pos,
                    preset_dsts,
                    base_overrides,
                    &mut sig_positions,
                    &mut all_written_wires,
                );
            }
        }
        for g in &guards_per_pos[pos] {
            if !preset_dsts.contains_key(g) && !base_overrides.contains_key(g) {
                sig_positions.entry(*g).or_default().push(pos);
            }
        }
    }
    all_written_wires.sort();
    all_written_wires.dedup();
    all_written_wires.retain(|s| flat.signal(*s).width > 0 && !preset_dsts.contains_key(s));

    let preset_positions: HashMap<FlatSigId, Vec<usize>> = if preset_zero_inits.is_empty() {
        HashMap::new()
    } else {
        let preset_set: HashSet<FlatSigId> = preset_zero_inits.iter().map(|(s, _)| *s).collect();
        let empty_map = HashMap::new();
        let mut raw_pos: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut dummy_written = Vec::new();
        for (pos, &it) in visible_items.iter().enumerate() {
            match it {
                FrameCombItem::Node(cnode) => {
                    collect_case_subtree_positions(
                        cnode,
                        pos,
                        &case_children,
                        flat,
                        &empty_map,
                        &empty_map,
                        &mut raw_pos,
                        &mut dummy_written,
                    );
                }
                FrameCombItem::SparseLoop(li) => {
                    let lp = &sparse_loops[li];
                    for &r in &lp.reads {
                        if preset_set.contains(&r) {
                            raw_pos.entry(r).or_default().push(pos);
                        }
                    }
                    for t in &lp.targets {
                        if preset_set.contains(&t.dst_sig) {
                            raw_pos.entry(t.dst_sig).or_default().push(pos);
                        }
                    }
                }
                FrameCombItem::SliceMux(si) => {
                    collect_slice_mux_positions(
                        &slice_mux_updates[si],
                        pos,
                        &empty_map,
                        &empty_map,
                        &mut raw_pos,
                        &mut dummy_written,
                    );
                }
            }
            for g in &guards_per_pos[pos] {
                if preset_set.contains(g) {
                    raw_pos.entry(*g).or_default().push(pos);
                }
            }
        }
        raw_pos.retain(|s, _| preset_set.contains(s));
        raw_pos
    };

    let mut units: Vec<CombSpanUnit> = Vec::new();
    let mut outlined_counter = 0usize;
    let mut pos = 0usize;
    let mut total_lines = 0usize;
    while pos < visible_items.len() {
        let est_pos = |idx: usize| match visible_items[idx] {
            FrameCombItem::Node(n) => est_comb_subtree_lines(n, &case_children, flat),
            FrameCombItem::SparseLoop(li) => sparse_loops[li].targets.len() * 8 + 10,
            FrameCombItem::SliceMux(_) => 3,
        };
        if guards_per_pos[pos].is_empty() {
            let l = est_pos(pos);
            total_lines += l;
            units.push(CombSpanUnit::Single { pos, est_lines: l });
            pos += 1;
        } else {
            let root_g = guards_per_pos[pos][0];
            let start = pos;
            let mut span_lines = 0usize;
            while pos < visible_items.len() && guards_per_pos[pos].first().copied() == Some(root_g)
            {
                span_lines += est_pos(pos);
                pos += 1;
            }
            let outlined_idx = if span_lines >= OUTLINE_COMB_GUARD_LINES {
                let idx = outlined_counter;
                outlined_counter += 1;
                Some(idx)
            } else {
                None
            };
            total_lines += span_lines;
            units.push(CombSpanUnit::GuardSpan {
                root_guard: root_g,
                start,
                end: pos,
                est_lines: span_lines,
                outlined_idx,
            });
        }
    }

    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut cur_chunk: Vec<usize> = Vec::new();
    let mut cur_lines = 0usize;
    for (uid, u) in units.iter().enumerate() {
        let u_weight = match u {
            CombSpanUnit::Single { est_lines, .. } => *est_lines,
            CombSpanUnit::GuardSpan {
                est_lines,
                outlined_idx,
                ..
            } => {
                if outlined_idx.is_some() {
                    1
                } else {
                    *est_lines
                }
            }
        };
        if !cur_chunk.is_empty() && cur_lines + u_weight > CHUNK_TARGET_LINES {
            chunks.push(std::mem::take(&mut cur_chunk));
            cur_lines = 0;
        }
        cur_chunk.push(uid);
        cur_lines += u_weight;
    }
    if !cur_chunk.is_empty() {
        chunks.push(cur_chunk);
    }

    let need_chunks = chunks.len() > 1
        || (chunks.len() == 1 && total_lines > SINGLE_CHUNK_INLINE_MAX_LINES);
    let mut pos_owner = vec![CombFuncOwner::Driver; visible_items.len()];
    let mut extra_sig_owners: HashMap<FlatSigId, Vec<CombFuncOwner>> = HashMap::new();
    let mut span_root_guards: HashSet<FlatSigId> = HashSet::new();
    for (c_idx, chunk_uids) in chunks.iter().enumerate() {
        let chunk_owner = if need_chunks {
            CombFuncOwner::Chunk(c_idx)
        } else {
            CombFuncOwner::Driver
        };
        for &uid in chunk_uids {
            match &units[uid] {
                CombSpanUnit::Single { pos, .. } => {
                    pos_owner[*pos] = chunk_owner;
                }
                CombSpanUnit::GuardSpan {
                    root_guard,
                    start,
                    end,
                    outlined_idx,
                    ..
                } => {
                    span_root_guards.insert(*root_guard);
                    if let Some(g_idx) = outlined_idx {
                        for slot in &mut pos_owner[*start..*end] {
                            *slot = CombFuncOwner::OutlinedGuard(*g_idx);
                        }
                        if !preset_dsts.contains_key(root_guard)
                            && !base_overrides.contains_key(root_guard)
                        {
                            extra_sig_owners
                                .entry(*root_guard)
                                .or_default()
                                .push(chunk_owner);
                        }
                    } else {
                        for slot in &mut pos_owner[*start..*end] {
                            *slot = chunk_owner;
                        }
                    }
                }
            }
        }
    }

    let force_frame_set: HashSet<FlatSigId> = all_written_wires
        .iter()
        .copied()
        .filter(|&sig| {
            external_uses.contains(&sig)
                || (preserve_unconditional_c_wires && shared.cached_state_wire_set.contains(&sig))
                || flat.signal(sig).kind == SignalKind::PortOutput
        })
        .collect();

    let mut frame_wires: HashSet<FlatSigId> = HashSet::new();
    let mut uninit_frame_fields: Vec<FrameFieldInit> = Vec::new();
    let mut zero_frame_fields: Vec<FrameFieldInit> = Vec::new();
    let mut cover_cache = CombBlockCoverCache::default();
    let mut zero_inits: Vec<String> = Vec::new();
    for (sig, init_stmt) in preset_zero_inits {
        if !can_skip_frame_zero_init(
            *sig,
            &preset_positions,
            &guards_per_pos,
            &visible_items,
            &slice_mux_updates,
            &case_children,
            &shared.unpacked_arrays,
            &mut cover_cache,
            flat,
        ) {
            zero_inits.push(init_stmt.clone());
        }
    }
    let mut anchored_decls: BTreeMap<(usize, usize), Vec<FlatSigId>> = BTreeMap::new();
    let mut func_locals: HashMap<CombFuncOwner, Vec<(FlatSigId, bool)>> = HashMap::new();
    let mut inline_init_pos: HashMap<usize, FlatSigId> = HashMap::new();
    let mut dst_map = preset_dsts.clone();
    let mut read_overrides = base_overrides.clone();

    for &sig in &all_written_wires {
        let sname = &shared.sig_names[sig.0 as usize];
        let w = flat.signal(sig).width;
        let mut owners: HashSet<CombFuncOwner> = HashSet::new();
        if let Some(positions) = sig_positions.get(&sig) {
            for &p in positions {
                owners.insert(pos_owner[p]);
            }
        }
        if let Some(eos) = extra_sig_owners.get(&sig) {
            for &o in eos {
                owners.insert(o);
            }
        }
        if !force_frame_set.contains(&sig) && owners.len() == 1 {
            let sole_owner = *owners.iter().next().unwrap();
            let vname = format!("w_{sname}");
            dst_map.insert(sig, vname.clone());
            read_overrides.insert(sig, vname);
            if let Some(span_lcp) = guard_span.span_lcp(sig_positions.get(&sig))
                && !span_root_guards.contains(&sig)
                && !span_lcp.contains(&sig)
            {
                let depth = span_lcp.len();
                let first_pos = *sig_positions[&sig].iter().min().unwrap();
                let open_pos = guard_span.open_pos_at_depth(first_pos, depth);
                anchored_decls
                    .entry((open_pos, depth))
                    .or_default()
                    .push(sig);
            } else {
                let mut can_inline = false;
                if let Some(positions) = sig_positions.get(&sig)
                    && let Some(&first_pos) = positions.iter().min()
                    && pos_owner[first_pos] == sole_owner
                    && guards_per_pos[first_pos].is_empty()
                    && !inline_init_pos.contains_key(&first_pos)
                    && !shared.unpacked_arrays.contains_key(&sig)
                    && let FrameCombItem::Node(cnode) = visible_items[first_pos]
                    && !case_children.contains_key(&cnode)
                    && let CombNode::Assign(ai) = cnode
                {
                    let a = &flat.assigns[ai];
                    if FlatSigId(a.lhs.signal().0) == sig
                        && !expr_reads_sig(&a.rhs, SignalId(sig.0))
                    {
                        let whole = match a.lhs {
                            LValue::Whole { .. } => true,
                            LValue::Slice { lo: 0, width, .. } => width == w,
                            LValue::Slice { .. } => false,
                        };
                        if whole {
                            inline_init_pos.insert(first_pos, sig);
                            can_inline = true;
                        }
                    }
                }
                if !can_inline {
                    let skip_zero = can_skip_frame_zero_init(
                        sig,
                        &sig_positions,
                        &guards_per_pos,
                        &visible_items,
                        &slice_mux_updates,
                        &case_children,
                        &shared.unpacked_arrays,
                        &mut cover_cache,
                        flat,
                    );
                    func_locals.entry(sole_owner).or_default().push((sig, skip_zero));
                }
            }
        } else {
            let field_name = format!("w_{sname}");
            let skip_zero = can_skip_frame_zero_init(
                sig,
                &sig_positions,
                &guards_per_pos,
                &visible_items,
                &slice_mux_updates,
                &case_children,
                &shared.unpacked_arrays,
                &mut cover_cache,
                flat,
            );
            frame_wires.insert(sig);
            let full_name = if skip_zero {
                uninit_frame_fields.push(FrameFieldInit {
                    cpp_decl: format!("{} {field_name};", cpp_type(w)),
                });
                format!("{frame_var}.{field_name}")
            } else {
                zero_frame_fields.push(FrameFieldInit {
                    cpp_decl: format!("{} {field_name};", cpp_type(w)),
                });
                format!("{frame_var}._z.{field_name}")
            };
            dst_map.insert(sig, full_name.clone());
            read_overrides.insert(sig, full_name);
        }
    }

    if !zero_frame_fields.is_empty() {
        zero_inits.push(format!("{frame_var}._z = {{}};"));
    }

    for &r in extra_shadows {
        let rname = &shared.sig_names[r.0 as usize];
        let field_name = format!("_old_{rname}");
        let cpp_decl = if let Some(&ua) = shared.unpacked_arrays.get(&r) {
            format!("std::array<{}, {}> {field_name};", cpp_type(ua.elem_w), ua.count)
        } else {
            format!("{} {field_name};", cpp_type(flat.signal(r).width))
        };
        uninit_frame_fields.push(FrameFieldInit { cpp_decl });
    }

    CombFramePlan {
        visible_items,
        guards_per_pos,
        case_sinks,
        sparse_loops,
        slice_mux_updates,
        dst_map,
        read_overrides,
        frame_wires,
        uninit_frame_fields,
        zero_frame_fields,
        zero_inits,
        anchored_decls,
        func_locals,
        inline_init_pos,
        units,
        chunks,
        need_chunks,
    }
}

fn emit_comb_unit_range(
    em: &mut CppEmitter<'_>,
    plan: &CombFramePlan,
    range: std::ops::Range<usize>,
    strip_leading_guard: bool,
) -> Result<(), SimError> {
    let empty_ring = HashMap::new();
    let scope = ReadScope::Member {
        overrides: &plan.read_overrides,
        ring_elem_overrides: &empty_ring,
    };
    let strip = usize::from(strip_leading_guard);
    if strip_leading_guard {
        let start = range.start;
        for ((open_pos, depth), sigs) in &plan.anchored_decls {
            if *open_pos == start && *depth == 1 {
                for &sig in sigs {
                    let w = em.shared.flat.signal(sig).width;
                    let vname = &plan.read_overrides[&sig];
                    em.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                }
            }
        }
    }
    let mut active_guards: Vec<FlatSigId> = Vec::new();
    for pos in range {
        let desired = if plan.guards_per_pos[pos].len() > strip {
            &plan.guards_per_pos[pos][strip..]
        } else {
            &[]
        };
        em.transition_guard_stack(
            &mut active_guards,
            desired,
            &scope,
            |_| {},
            |this, inner_depth| {
                let full_depth = inner_depth + strip;
                if let Some(decls) = plan.anchored_decls.get(&(pos, full_depth)) {
                    for &sig in decls {
                        let w = this.shared.flat.signal(sig).width;
                        let vname = &plan.read_overrides[&sig];
                        this.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                    }
                }
            },
        );
        match plan.visible_items[pos] {
            FrameCombItem::Node(cnode) => {
                if let Some(&sig) = plan.inline_init_pos.get(&pos) {
                    em.emit_inline_gpu_whole_assign(sig, cnode, &scope, &plan.dst_map)?;
                } else {
                    em.emit_comb_node_with_sinks(cnode, &scope, &plan.dst_map, &plan.case_sinks)?;
                }
            }
            FrameCombItem::SparseLoop(li) => {
                em.emit_sparse_comb_loop(&plan.sparse_loops[li], &scope, &plan.dst_map)?;
            }
            FrameCombItem::SliceMux(si) => {
                em.emit_comb_slice_mux_update(&plan.slice_mux_updates[si], &scope, &plan.dst_map)?;
            }
        }
    }
    em.close_guard_stack(&mut active_guards);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_comb_chunk_units(
    em: &mut CppEmitter<'_>,
    plan: &CombFramePlan,
    unit_indices: &[usize],
    gblk_prefix: &str,
    has_cur_nxt: bool,
    frame_var: &str,
    extra_frame_arg: &str,
) -> Result<(), SimError> {
    let cur_nxt_args = if has_cur_nxt { ", _cur, _nxt" } else { "" };
    let empty_ring = HashMap::new();
    let scope = ReadScope::Member {
        overrides: &plan.read_overrides,
        ring_elem_overrides: &empty_ring,
    };
    let mut idx = 0usize;
    while idx < unit_indices.len() {
        let uid = unit_indices[idx];
        match &plan.units[uid] {
            CombSpanUnit::Single { pos, .. } => {
                let first_pos = *pos;
                let mut end_pos = first_pos + 1;
                idx += 1;
                while idx < unit_indices.len() {
                    let next_uid = unit_indices[idx];
                    match &plan.units[next_uid] {
                        CombSpanUnit::Single { pos, .. } if *pos == end_pos => {
                            end_pos = pos + 1;
                            idx += 1;
                        }
                        CombSpanUnit::GuardSpan {
                            start,
                            end,
                            outlined_idx: None,
                            ..
                        } if *start == end_pos => {
                            end_pos = *end;
                            idx += 1;
                        }
                        _ => break,
                    }
                }
                emit_comb_unit_range(em, plan, first_pos..end_pos, false)?;
            }
            CombSpanUnit::GuardSpan {
                root_guard,
                start,
                end,
                outlined_idx,
                ..
            } => {
                if let Some(g_idx) = outlined_idx {
                    let gs = em.read_sig(*root_guard, &scope);
                    em.line(&format!(
                        "if (({gs}) != 0) {gblk_prefix}_{g_idx}({frame_var}{extra_frame_arg}{cur_nxt_args});"
                    ));
                    idx += 1;
                } else {
                    let first_pos = *start;
                    let mut end_pos = *end;
                    idx += 1;
                    while idx < unit_indices.len() {
                        let next_uid = unit_indices[idx];
                        match &plan.units[next_uid] {
                            CombSpanUnit::Single { pos, .. } if *pos == end_pos => {
                                end_pos = pos + 1;
                                idx += 1;
                            }
                            CombSpanUnit::GuardSpan {
                                start,
                                end,
                                outlined_idx: None,
                                ..
                            } if *start == end_pos => {
                                end_pos = *end;
                                idx += 1;
                            }
                            _ => break,
                        }
                    }
                    emit_comb_unit_range(em, plan, first_pos..end_pos, false)?;
                }
            }
        }
    }
    Ok(())
}

fn push_seq_range_op(
    ops_weighted: &mut Vec<(SeqChunkOp, usize)>,
    tracker: &SeqMutTracker<'_>,
    start: usize,
    end: usize,
    weight: usize,
) {
    if let Some((SeqChunkOp::Range { end: prev_end, .. }, prev_l)) = ops_weighted.last_mut()
        && *prev_end == start
    {
        *prev_end = end;
        *prev_l += weight;
    } else {
        ops_weighted.push((
            SeqChunkOp::Range {
                start,
                end,
                init_mutated: tracker.mutated_unshadowed.clone(),
            },
            weight,
        ));
    }
}

fn try_group_outlined_case(items: &[neo_ir::CaseItem]) -> Option<(Vec<(usize, usize)>, usize)> {
    let mut seen_pats: HashSet<u64> = HashSet::new();
    let mut total_pats = 0usize;
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut cur_lo = 0usize;
    let mut cur_arms = 0usize;
    let mut cur_lines = 0usize;

    for (arm_idx, item) in items.iter().enumerate() {
        for pat in &item.patterns {
            let v = pat.as_u64()?;
            if !seen_pats.insert(v) {
                return None;
            }
        }
        total_pats += item.patterns.len();
        let arm_l = 1 + item.stmts.iter().map(est_stmt_lines).sum::<usize>();
        if cur_arms > 0
            && (cur_arms >= OUTLINE_SEQ_CASE_MAX_ARMS
                || cur_lines + arm_l > OUTLINE_SEQ_CASE_GROUP_LINES)
        {
            groups.push((cur_lo, arm_idx));
            cur_lo = arm_idx;
            cur_arms = 0;
            cur_lines = 0;
        }
        cur_arms += 1;
        cur_lines += arm_l;
    }
    if cur_lo < items.len() {
        groups.push((cur_lo, items.len()));
    }
    (!groups.is_empty()).then_some((groups, total_pats))
}

fn plan_seq_chunks(
    em: &CppEmitter<'_>,
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    in_scope_wires: &HashSet<FlatSigId>,
    dst_map: &HashMap<FlatSigId, String>,
    initial_mutated: &HashSet<FlatSigId>,
    writable_unshadowed: &HashSet<FlatSigId>,
) -> SeqChunkPlan {
    let mut tracker = SeqMutTracker::new(initial_mutated, writable_unshadowed);
    let mut ops_weighted: Vec<(SeqChunkOp, usize)> = Vec::new();
    let mut outlined_counter = 0usize;
    let mut outlined_case_counter = 0usize;
    let mut has_outlined = false;
    let mut idx = 0usize;
    while idx < stmts.len() {
        if let Some((consumed, sig, ..)) = match_decoded_slice_writes(&stmts[idx..]) {
            let l: usize = stmts[idx..idx + consumed]
                .iter()
                .map(est_stmt_lines)
                .sum();
            push_seq_range_op(&mut ops_weighted, &tracker, idx, idx + consumed, l);
            tracker.record_sig(sig);
            idx += consumed;
            continue;
        }
        if let Some((consumed, action)) = match_indexed_seq_run(
            &stmts[idx..],
            wire_defs,
            &em.shared.guaranteed_onehot,
            em.shared.flat,
            in_scope_wires,
        ) && action_safe_at_pos(&stmts[idx..idx + consumed], &action, &tracker, em.shared.flat)
            && em.can_emit_indexed_action(&action, dst_map)
        {
            push_seq_range_op(&mut ops_weighted, &tracker, idx, idx + consumed, 16);
            tracker.record_action(&action);
            idx += consumed;
            continue;
        }
        let stmt = &stmts[idx];
        let l = est_stmt_lines(stmt);
        if let Stmt::If { else_stmts, .. } = stmt
            && else_stmts.is_empty()
            && l >= OUTLINE_SEQ_IF_LINES
        {
            let snap = tracker.mutated_unshadowed.clone();
            tracker.record_stmt(stmt);
            let oi = outlined_counter;
            outlined_counter += 1;
            has_outlined = true;
            ops_weighted.push((
                SeqChunkOp::CallOutlined {
                    stmt_idx: idx,
                    outlined_idx: oi,
                    init_mutated: snap,
                },
                1,
            ));
        } else if let Stmt::Case {
            scrutinee,
            items,
            default,
            ..
        } = stmt
            && let sw = scrutinee.width()
            && sw > 0
            && sw <= 64
            && !items.is_empty()
            && l >= OUTLINE_SEQ_CASE_LINES
            && let Some((groups, total_pats)) = try_group_outlined_case(items)
        {
            let snap = tracker.mutated_unshadowed.clone();
            tracker.record_stmt(stmt);
            let oi = outlined_case_counter;
            outlined_case_counter += 1;
            has_outlined = true;
            ops_weighted.push((
                SeqChunkOp::CallOutlinedCase {
                    stmt_idx: idx,
                    outlined_idx: oi,
                    groups,
                    has_default: !default.is_empty(),
                    init_mutated: snap,
                },
                1 + total_pats / 16,
            ));
        } else {
            push_seq_range_op(&mut ops_weighted, &tracker, idx, idx + 1, l);
            tracker.record_stmt(stmt);
        }
        idx += 1;
    }

    let total_chunk_weight: usize = ops_weighted.iter().map(|(_, w)| *w).sum();
    if !has_outlined && total_chunk_weight <= SINGLE_CHUNK_INLINE_MAX_LINES {
        let inline_ops: Vec<SeqChunkOp> = ops_weighted.into_iter().map(|(op, _)| op).collect();
        return SeqChunkPlan {
            ops: inline_ops.clone(),
            chunks: Vec::new(),
            inline_in_driver: inline_ops,
        };
    }

    let mut chunks: Vec<Vec<SeqChunkOp>> = Vec::new();
    let mut cur: Vec<SeqChunkOp> = Vec::new();
    let mut cur_w = 0usize;
    for &(ref op, w) in &ops_weighted {
        if !cur.is_empty() && cur_w + w > CHUNK_TARGET_LINES {
            chunks.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(op.clone());
        cur_w += w;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }

    let ops: Vec<SeqChunkOp> = ops_weighted.into_iter().map(|(op, _)| op).collect();
    if chunks.len() <= 1 && total_chunk_weight <= SINGLE_CHUNK_INLINE_MAX_LINES {
        SeqChunkPlan {
            ops: ops.clone(),
            chunks: Vec::new(),
            inline_in_driver: ops,
        }
    } else {
        SeqChunkPlan {
            ops,
            chunks,
            inline_in_driver: Vec::new(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_seq_ops(
    em: &mut CppEmitter<'_>,
    stmts: &[Stmt],
    ops: &[SeqChunkOp],
    wire_defs: &WireDefs<'_>,
    read_scope: &ReadScope<'_>,
    dst_map: &HashMap<FlatSigId, String>,
    in_scope_wires: &HashSet<FlatSigId>,
    writable_unshadowed: &HashSet<FlatSigId>,
    sblk_prefix: &str,
    has_cur_nxt: bool,
    extra_frame_arg: &str,
) -> Result<(), SimError> {
    let cur_nxt_args = if has_cur_nxt { ", _cur, _nxt" } else { "" };
    for op in ops {
        match op {
            SeqChunkOp::Range {
                start,
                end,
                init_mutated,
            } => {
                let mut tr = SeqMutTracker::new(init_mutated, writable_unshadowed);
                em.emit_stmts_with_seq_opt(
                    &stmts[*start..*end],
                    wire_defs,
                    read_scope,
                    dst_map,
                    in_scope_wires,
                    &mut tr,
                )?;
            }
            SeqChunkOp::CallOutlined {
                stmt_idx,
                outlined_idx,
                ..
            } => {
                let Stmt::If { cond, .. } = &stmts[*stmt_idx] else {
                    unreachable!();
                };
                let c_bool = em.emit_cond_bool(cond, read_scope)?;
                em.line(&format!(
                    "if ({c_bool}) {sblk_prefix}_{outlined_idx}(_f{extra_frame_arg}{cur_nxt_args});"
                ));
            }
            SeqChunkOp::CallOutlinedCase {
                stmt_idx,
                outlined_idx,
                groups,
                has_default,
                ..
            } => {
                let Stmt::Case {
                    scrutinee, items, ..
                } = &stmts[*stmt_idx]
                else {
                    unreachable!();
                };
                let sc = em.emit_expr(scrutinee, read_scope)?;
                em.line("{");
                em.indent += 1;
                em.line(&format!("const uint64_t _sc = static_cast<uint64_t>({sc});"));
                em.line("switch (_sc) {");
                em.indent += 1;
                for (g_idx, &(lo, hi)) in groups.iter().enumerate() {
                    let mut has_any_pat = false;
                    for item in &items[lo..hi] {
                        for pat in &item.patterns {
                            let v = pat.as_u64().unwrap();
                            em.line(&format!("case {v}ULL:"));
                            has_any_pat = true;
                        }
                    }
                    if has_any_pat {
                        em.line("{");
                        em.indent += 1;
                        em.line(&format!(
                            "{sblk_prefix}_c{outlined_idx}_g{g_idx}(_f{extra_frame_arg}{cur_nxt_args}, _sc);"
                        ));
                        em.line("break;");
                        em.indent -= 1;
                        em.line("}");
                    }
                }
                if *has_default {
                    em.line("default: {");
                    em.indent += 1;
                    em.line(&format!(
                        "{sblk_prefix}_c{outlined_idx}_def(_f{extra_frame_arg}{cur_nxt_args});"
                    ));
                    em.line("break;");
                    em.indent -= 1;
                    em.line("}");
                }
                em.indent -= 1;
                em.line("}");
                em.indent -= 1;
                em.line("}");
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_seq_external_reads_complete(
    shared: &EmitShared<'_>,
    stmts: &[Stmt],
    wire_defs: &WireDefs<'_>,
    available_wires: &HashSet<FlatSigId>,
    reg_dsts: &HashMap<FlatSigId, String>,
    initial_mutated: &HashSet<FlatSigId>,
    writable_unshadowed: &HashSet<FlatSigId>,
    out: &mut HashSet<FlatSigId>,
) {
    let sub = CppEmitter::sub(shared, 0);
    let mut seq_reads = HashSet::new();
    let mut tracker = SeqMutTracker::new(initial_mutated, writable_unshadowed);
    collect_seq_emitted_reads_filtered(
        stmts,
        wire_defs,
        &shared.guaranteed_onehot,
        shared.flat,
        available_wires,
        &mut tracker,
        &|a| sub.can_emit_indexed_action(a, reg_dsts),
        &mut seq_reads,
    );
    let mut raw_ws = HashSet::new();
    let mut raw_rs = HashSet::new();
    collect_stmt_sig_io(stmts, &mut raw_ws, &mut raw_rs);
    seq_reads.extend(raw_rs);

    for s in seq_reads {
        if available_wires.contains(&s) {
            out.insert(s);
        }
    }
}

fn collect_gated_external_reads_complete(
    shared: &EmitShared<'_>,
    dom: &ClockDomainAnalysis,
    steady_plan: &DomainSteadyPlan,
    grp: &GatedGroupPlan,
    part_id: Option<usize>,
    available_outputs: &HashSet<FlatSigId>,
    base_overrides: &HashMap<FlatSigId, String>,
    restrict_port_inputs: bool,
) -> HashSet<FlatSigId> {
    let mut c_k_written = HashSet::new();
    for &cnode in &grp.comb_nodes {
        let mut ws = Vec::new();
        collect_comb_node_written_sigs(cnode, shared.flat, &mut ws);
        c_k_written.extend(ws);
    }

    let mut external_uses: HashSet<FlatSigId> = HashSet::new();
    for &cnode in &grp.comb_nodes {
        if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cnode) {
            for &g in gs {
                if g != grp.root_en {
                    external_uses.insert(g);
                }
            }
        }
    }
    for &mi in &grp.memories {
        let ram = &shared.flat.memories[mi];
        if let Some(en) = ram.enable
            && en != grp.root_en
        {
            external_uses.insert(en);
        }
        if ram.synchronous {
            external_uses.insert(ram.raddr);
        }
        external_uses.extend([ram.waddr, ram.wdata, ram.wmask]);
    }
    for &ii in &grp.island_indices {
        let isl = &dom.fused_islands[ii];
        external_uses.extend(isl.input_signals.iter().copied());
        if let Some(gate) = &isl.gate {
            collect_expr_sigs(gate, &mut external_uses);
        }
    }
    external_uses.extend(grp.wire_defs_sigs.iter().copied());

    let mut avail_w = if part_id.is_some() {
        HashSet::new()
    } else {
        shared.cached_state_wire_set.clone()
    };
    avail_w.extend(c_k_written.iter().copied());
    for &sig in base_overrides.keys() {
        if shared.flat.signal(sig).kind == SignalKind::Wire {
            avail_w.insert(sig);
        }
    }
    let empty_set = HashSet::new();
    let c_k_outs: HashSet<FlatSigId> = c_k_written
        .iter()
        .copied()
        .filter(|&sig| shared.flat.signal(sig).kind == SignalKind::PortOutput)
        .collect();
    let extra_state_outs: &HashSet<FlatSigId> = if part_id.is_none() {
        &shared.cached_state_output_set
    } else {
        &empty_set
    };
    let empty_regs = HashSet::new();
    let wire_defs = shared.wire_def_index.filter_safe_for_stmts(
        shared.flat,
        &grp.seq_stmts,
        &empty_regs,
        &[
            &avail_w,
            &steady_plan.base_written_wires,
            &steady_plan.guard_plan.dead_sigs,
        ],
        &[
            available_outputs,
            &steady_plan.base_written_outs,
            &c_k_outs,
            extra_state_outs,
        ],
        restrict_port_inputs.then_some(base_overrides),
    );
    let sub_em = CppEmitter::sub(shared, 0);
    let mut sub_part = CppEmitter::sub(shared, 0);
    if let Some(k) = part_id {
        sub_part.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
    }
    let reg_dsts = if let Some(k) = part_id
        && let Some(pp) = shared.active_partition_plan
    {
        let part = &pp.partitions[k];
        part.private_regs
            .iter()
            .chain(part.boundary_regs.iter())
            .map(|&r| (r, sub_part.reg_lvalue_expr(r)))
            .collect()
    } else {
        sub_em.stateful_reg_member_map(dom)
    };
    collect_seq_external_reads_complete(
        shared,
        &grp.seq_stmts,
        &wire_defs,
        &avail_w,
        &reg_dsts,
        &grp.initial_mutated,
        &grp.writable_unshadowed,
        &mut external_uses,
    );
    external_uses
}

#[allow(clippy::too_many_arguments)]
fn emit_helper_comb_jobs<'a>(
    shared: &'a EmitShared<'a>,
    cls: &str,
    header_decls: &mut CppEmitter<'a>,
    jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
    next_id: &mut usize,
    comb_plan: &Arc<CombFramePlan>,
    frame_name: String,
    tag: String,
    part_mode: PartitionEmitMode,
    comb_affinity: Option<String>,
    frame_var: &str,
    extra_const_frame: Option<(&str, &str)>,
) {
    let has_cur_nxt = matches!(part_mode, PartitionEmitMode::ParallelStep { .. });
    let part_params = if has_cur_nxt {
        ", uint32_t _cur, uint32_t _nxt"
    } else {
        ""
    };
    let (extra_param, extra_arg, extra_var) = match extra_const_frame {
        Some((efrm, evar)) => (
            format!(", const {efrm}& {evar}"),
            format!(", {evar}"),
            Some(evar.to_string()),
        ),
        None => (String::new(), String::new(), None),
    };
    for u in &comb_plan.units {
        if let CombSpanUnit::GuardSpan {
            start,
            end,
            outlined_idx: Some(g_idx),
            ..
        } = u
        {
            let fn_name = format!("{tag}_gblk_{g_idx}");
            header_decls.line(&format!(
                "[[gnu::noinline]] void {fn_name}({frame_name}& {frame_var}{extra_param}{part_params}) noexcept;"
            ));
            let sid = *next_id;
            *next_id += 1;
            let fn_n = fn_name.clone();
            let frm = frame_name.clone();
            let fvar = frame_var.to_string();
            let eparam = extra_param.clone();
            let evar_c = extra_var.clone();
            let range = *start..*end;
            let cls_s = cls.to_string();
            let cp = Arc::clone(comb_plan);
            let gi = *g_idx;
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.part_ctx = part_mode;
                sub.line(&format!(
                    "void {cls_s}::{fn_n}({frm}& {fvar}{eparam}{part_params}) noexcept {{"
                ));
                sub.indent += 1;
                if let Some(ref ev) = evar_c {
                    sub.line(&format!("(void){ev};"));
                }
                if has_cur_nxt {
                    sub.line("(void)_cur; (void)_nxt;");
                }
                emit_func_locals(&mut sub, &cp, CombFuncOwner::OutlinedGuard(gi));
                emit_comb_unit_range(&mut sub, &cp, range, true)?;
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                // Outlined guard blocks are cold; keep affinity None so LPT balances them across TUs.
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }
    }

    if comb_plan.need_chunks {
        for (c_idx, chunk_unit_ids) in comb_plan.chunks.iter().enumerate() {
            let fn_name = format!("{tag}_comb_{c_idx}");
            header_decls.line(&format!(
                "void {fn_name}({frame_name}& {frame_var}{extra_param}{part_params}) noexcept;"
            ));
            let sid = *next_id;
            *next_id += 1;
            let fn_n = fn_name.clone();
            let frm = frame_name.clone();
            let fvar = frame_var.to_string();
            let eparam = extra_param.clone();
            let earg = extra_arg.clone();
            let evar_c = extra_var.clone();
            let gblk_pfx = format!("{tag}_gblk");
            let uids = chunk_unit_ids.clone();
            let aff = comb_affinity.clone();
            let cls_s = cls.to_string();
            let cp = Arc::clone(comb_plan);
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.part_ctx = part_mode;
                sub.line(&format!(
                    "void {cls_s}::{fn_n}({frm}& {fvar}{eparam}{part_params}) noexcept {{"
                ));
                sub.indent += 1;
                if let Some(ref ev) = evar_c {
                    sub.line(&format!("(void){ev};"));
                }
                if has_cur_nxt {
                    sub.line("(void)_cur; (void)_nxt;");
                }
                emit_func_locals(&mut sub, &cp, CombFuncOwner::Chunk(c_idx));
                emit_comb_chunk_units(&mut sub, &cp, &uids, &gblk_pfx, has_cur_nxt, &fvar, &earg)?;
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: aff,
                })
            }));
        }
    }
}

fn emit_func_locals(em: &mut CppEmitter<'_>, comb_plan: &CombFramePlan, owner: CombFuncOwner) {
    if let Some(locals) = comb_plan.func_locals.get(&owner) {
        for &(sig, skip_zero) in locals {
            let w = em.shared.flat.signal(sig).width;
            let vname = &comb_plan.read_overrides[&sig];
            if skip_zero {
                em.line(&format!("{} {vname};", cpp_type(w)));
            } else {
                em.line(&format!("{} {vname} = {{}};", cpp_type(w)));
            }
        }
    }
}

fn emit_comb_driver_calls(
    sub: &mut CppEmitter<'_>,
    comb_plan: &CombFramePlan,
    tag: &str,
    has_cur_nxt: bool,
    frame_var: &str,
    extra_frame_arg: &str,
) -> Result<(), SimError> {
    let cur_nxt_args = if has_cur_nxt { ", _cur, _nxt" } else { "" };
    if comb_plan.need_chunks {
        for c_idx in 0..comb_plan.chunks.len() {
            sub.line(&format!(
                "{tag}_comb_{c_idx}({frame_var}{extra_frame_arg}{cur_nxt_args});"
            ));
        }
    } else {
        emit_func_locals(sub, comb_plan, CombFuncOwner::Driver);
        let all_uids: Vec<usize> = (0..comb_plan.units.len()).collect();
        let gblk_pfx = format!("{tag}_gblk");
        emit_comb_chunk_units(
            sub,
            comb_plan,
            &all_uids,
            &gblk_pfx,
            has_cur_nxt,
            frame_var,
            extra_frame_arg,
        )?;
    }
    Ok(())
}

// ============================================================================
// SplitEmitter Orchestration
// ============================================================================

struct SplitEmitter<'a> {
    shared: &'a EmitShared<'a>,
}

impl<'a> SplitEmitter<'a> {
    fn emit_all(&self, options: &SplitSimOptions) -> Result<(String, Vec<SplitUnit>), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let analyzed = shared.analyzed;
        let cls = &shared.class_name;
        let cg_threads = resolve_codegen_threads(shared.options.codegen_threads);

        let base_em = CppEmitter::new(shared);
        let all_islands = base_em.sorted_islands();
        let domains = analyzed.domains.clone();
        let steady_plans: Vec<Option<DomainSteadyPlan>> =
            run_parallel(domains.iter().collect(), cg_threads, |dom| {
                if shared
                    .active_partition_plan
                    .is_some_and(|pp| pp.clock == dom.clock)
                {
                    return Ok(None);
                }
                let sub = CppEmitter::sub(shared, 0);
                Ok(Some(sub.plan_domain_steady_state(dom)))
            })?;
        let shared_c_guards = base_em.compute_eval_state_cached_guards(&domains, &steady_plans);

        let mut header = CppEmitter::sub(shared, 0);
        header.emit_cpu_preamble();
        header.blank();

        let mut jobs: Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + '_>> =
            Vec::new();
        let mut next_id = 0usize;

        for tpl in &flat.submodules {
            if tpl.instance_count == 0 {
                continue;
            }
            let mut defs = String::new();
            crate::submod::emit_cpu_submodule_template(tpl, Some(&mut defs), &mut header.out)?;
            if !defs.is_empty() {
                let sid = next_id;
                next_id += 1;
                let lines = defs.lines().count();
                let aff = Some(format!("submod_{}", tpl.id));
                jobs.push(Box::new(move || {
                    Ok(SplitMethod {
                        stable_id: sid,
                        code: defs,
                        lines,
                        affinity: aff,
                    })
                }));
            }
        }

        header.emit_class_header_open();

        // Constructor + destructor / MT API
        header.line(&format!("{cls}() noexcept;"));
        header.emit_cpu_dtor_and_mt_api();
        header.blank();

        let mut priv_frames = CppEmitter::sub(shared, 1);
        let mut priv_decls = CppEmitter::sub(shared, 1);

        // 1. Pipeline islands (`eval_pipe_*`, `init_pipe_*`)
        for &isl in &all_islands {
            let dom_idx = domains
                .iter()
                .position(|d| d.clock == isl.clock)
                .unwrap_or(0);
            let is_open_loop_vec = matches!(
                domains[dom_idx].batch_strategy,
                BatchStrategy::OpenLoopVectorized { island_id, .. } if island_id == isl.id
            );
            let is_closed_loop_super = matches!(
                domains[dom_idx].batch_strategy,
                BatchStrategy::ClosedLoopSuperStep { .. }
            );
            let pipe_lines = est_eval_pipe_lines(isl, flat);
            let param_str = header.eval_pipe_param_list(isl);
            if (is_open_loop_vec || is_closed_loop_super || pipe_lines <= 12)
                && pipe_lines <= EVAL_PIPE_INLINE_MAX_LINES
            {
                header.emit_eval_pipe(isl)?;
                header.blank();
            } else {
                let raw_name = if isl.invalid_guard.is_some() {
                    format!("eval_pipe_{}_raw", isl.id)
                } else {
                    format!("eval_pipe_{}", isl.id)
                };
                header.line(&format!(
                    "PipeOut_{} {raw_name}({param_str}) const noexcept;",
                    isl.id
                ));
                if let Some(ref guard) = isl.invalid_guard {
                    header.blank();
                    header.emit_eval_pipe_invalid_guard_header(isl, guard, &param_str);
                }
                header.blank();

                let sid = next_id;
                next_id += 1;
                let cls_s = cls.clone();
                let aff = if is_open_loop_vec {
                    Some(format!("pipe_batch_{dom_idx}"))
                } else {
                    None
                };
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    let raw_n = if isl.invalid_guard.is_some() {
                        format!("eval_pipe_{}_raw", isl.id)
                    } else {
                        format!("eval_pipe_{}", isl.id)
                    };
                    let ps = sub.eval_pipe_param_list(isl);
                    sub.line(&format!(
                        "{cls_s}::PipeOut_{} {cls_s}::{raw_n}({ps}) const noexcept {{",
                        isl.id
                    ));
                    sub.indent += 1;
                    sub.emit_eval_pipe_body(isl)?;
                    sub.indent -= 1;
                    sub.line("}");
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid,
                        code: sub.out,
                        lines,
                        affinity: aff,
                    })
                }));
            }

            header.line(&format!("void init_pipe_{}(bool from_reset) noexcept;", isl.id));
            let sid = next_id;
            next_id += 1;
            let cls_s = cls.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!(
                    "void {cls_s}::init_pipe_{}(bool from_reset) noexcept {{",
                    isl.id
                ));
                sub.indent += 1;
                sub.emit_init_pipe_body(isl)?;
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }

        // Open-loop materialize_out helper kept inline in header for SIMD vectorization.
        for dom in &domains {
            if let BatchStrategy::OpenLoopVectorized { island_id, .. } = dom.batch_strategy {
                let isl = shared.islands[&island_id];
                header.emit_pipe_out_to_outputs_helper(isl, dom)?;
                header.blank();
            }
        }

        // 2. Constructor
        {
            let sid = next_id;
            next_id += 1;
            let cls_s = cls.clone();
            let islands_clone = all_islands.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!("{cls_s}::{cls_s}() noexcept {{"));
                sub.indent += 1;
                sub.emit_cpu_ctor_body(&islands_clone);
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }

        // 3. `eval_state_comb()` and `eval_comb()`
        if shared.use_state_cache {
            header.line("void eval_state_comb() noexcept;");
            self.schedule_eval_state_comb(
                shared_c_guards,
                &mut priv_frames,
                &mut priv_decls,
                &mut jobs,
                &mut next_id,
            )?;
        }

        if shared.use_state_cache && analyzed.input_output_comb_nodes.is_empty() {
            header.line("inline void eval_comb() noexcept {}");
        } else {
            header.line("void eval_comb() noexcept;");
            self.schedule_eval_comb(&mut priv_frames, &mut priv_decls, &mut jobs, &mut next_id)?;
        }
        header.blank();

        // 4. Per-clock stepping, reset, batch, and RepCut methods
        let steady_plans_shared: Vec<Option<Arc<DomainSteadyPlan>>> =
            steady_plans.into_iter().map(|opt| opt.map(Arc::new)).collect();
        for (dom_idx, (dom, steady_plan)) in
            domains.iter().zip(steady_plans_shared.iter()).enumerate()
        {
            let dom_arc = Arc::new(dom.clone());
            let clk = &flat.clocks[dom.clock.0 as usize];
            if shared
                .active_partition_plan
                .is_some_and(|pp| pp.clock == dom.clock)
            {
                self.schedule_partitioned_clock(
                    dom_idx,
                    clk,
                    &dom_arc,
                    &mut header,
                    &mut priv_frames,
                    &mut priv_decls,
                    &mut jobs,
                    &mut next_id,
                )?;
            } else {
                self.schedule_standard_clock(
                    dom_idx,
                    clk,
                    &dom_arc,
                    steady_plan,
                    &mut header,
                    &mut priv_frames,
                    &mut priv_decls,
                    &mut jobs,
                    &mut next_id,
                )?;
            }
        }

        // 5. Multi-clock independent parallel methods
        if base_em.is_mt() && shared.clock_indep.all_independent {
            let step_params: Vec<String> = flat
                .clocks
                .iter()
                .map(|c| format!("uint64_t n_{}", cpp_ident(&c.name)))
                .collect();
            header.line(&format!(
                "void step_domains_parallel({}) noexcept;",
                step_params.join(", ")
            ));

            let n_clk = domains.len();
            let all_soa_ready = shared.clock_indep.all_inputs_exclusive
                && shared.clock_indep.all_outputs_exclusive
                && (0..n_clk).all(|di| mt::domain_has_soa_batch(di, analyzed, shared.clock_indep));
            if all_soa_ready {
                let mut all_params = Vec::new();
                for (di, dom) in domains.iter().enumerate() {
                    let cname = cpp_ident(&flat.clocks[dom.clock.0 as usize].name);
                    match dom.batch_strategy {
                        BatchStrategy::OpenLoopVectorized { island_id, .. } => {
                            let isl = shared.islands[&island_id];
                            for &s in &isl.input_signals {
                                let fs = flat.signal(s);
                                all_params.push(format!(
                                    "const {}* __restrict__ in_{}",
                                    cpp_type(fs.width),
                                    cpp_ident(&fs.name)
                                ));
                            }
                            for &s in &dom.domain_output_ports {
                                let fs = flat.signal(s);
                                all_params.push(format!(
                                    "{}* __restrict__ out_{}",
                                    cpp_type(fs.width),
                                    cpp_ident(&fs.name)
                                ));
                            }
                            all_params.push(format!("size_t n_{cname}"));
                        }
                        BatchStrategy::ClosedLoopSuperStep { .. } | BatchStrategy::StandardLoop => {
                            for &s in &shared.clock_indep.domain_input_ports[di] {
                                let fs = flat.signal(s);
                                all_params.push(format!(
                                    "const {}* __restrict__ in_{}",
                                    cpp_type(fs.width),
                                    cpp_ident(&fs.name)
                                ));
                            }
                            for &s in &shared.clock_indep.domain_output_ports[di] {
                                let fs = flat.signal(s);
                                all_params.push(format!(
                                    "{}* __restrict__ out_{}",
                                    cpp_type(fs.width),
                                    cpp_ident(&fs.name)
                                ));
                            }
                            all_params.push(format!("size_t n_{cname}"));
                        }
                    }
                }
                header.line(&format!(
                    "void step_batch_domains_soa({}) noexcept;",
                    all_params.join(", ")
                ));
            }
            header.blank();

            let sid = next_id;
            next_id += 1;
            let cls_s = cls.clone();
            let domains_c = domains.clone();
            jobs.push(Box::new(move || {
                let mut raw = CppEmitter::sub(shared, 0);
                raw.emit_multi_clock_parallel_methods(&domains_c)?;
                let qualified = qualify_member_definitions(&raw.out, &cls_s);
                let lines = qualified.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: qualified,
                    lines,
                    affinity: None,
                })
            }));
        }

        // 6. Single-clock inline convenience aliases
        header.emit_single_clock_convenience_aliases();

        // 7. Waveform tracing & state snapshot API
        if shared.options.enable_trace {
            header.emit_trace_header_decls(&domains)?;
            header.blank();
            let trace_defs = base_em.emit_trace_out_of_line_defs(&domains)?;
            for (_name, code) in trace_defs {
                let sid = next_id;
                next_id += 1;
                let lines = code.lines().count();
                jobs.push(Box::new(move || {
                    Ok(SplitMethod {
                        stable_id: sid,
                        code,
                        lines,
                        affinity: None,
                    })
                }));
            }
        }

        // 8. Private section: Frame structs first, then helper declarations, then state fields.
        header.indent -= 1;
        header.line("private:");
        header.indent += 1;
        header.out.push_str(&priv_frames.out);
        header.out.push_str(&priv_decls.out);
        if !priv_frames.out.is_empty() || !priv_decls.out.is_empty() {
            header.blank();
        }
        header.emit_private_state_fields(&domains);

        header.indent -= 1;
        header.line("};");

        if base_em.is_mt() && !shared.options.enable_trace {
            header.blank();
            let fused_run = base_em.fused_run_eligible();
            mt::emit_cpu_swarm_class(&mut header.out, cls, flat, analyzed, fused_run);
        }

        let methods = run_parallel(jobs, cg_threads, |job| job())?;
        let units = pack_methods_lpt(
            methods,
            options.max_units,
            &options.header_name,
            &options.unit_stem,
        );

        Ok((header.out, units))
    }

    fn schedule_eval_state_comb(
        &self,
        cached_wire_guards: Option<HashMap<FlatSigId, HashSet<FlatSigId>>>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let cls = &shared.class_name;
        let nodes = &shared.analyzed.state_output_comb_nodes;
        let est_lines: usize = nodes
            .iter()
            .map(|&n| est_comb_node_lines(n, flat))
            .sum::<usize>()
            + 8;

        if est_lines <= FRAME_METHOD_THRESHOLD_LINES {
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!("void {cls_s}::eval_state_comb() noexcept {{"));
                sub.indent += 1;
                sub.emit_eval_state_comb_body(false, cached_wire_guards.as_ref())?;
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
            return Ok(());
        }

        let nodes_vec = nodes.clone();
        let mut external_live: HashSet<FlatSigId> = shared.cached_state_wire_set.clone();
        for p in &shared.data_outputs {
            external_live.insert(p.signal);
        }
        let sparse_loops = find_sparse_comb_loops(&nodes_vec, &external_live, flat);
        let mut all_absorbed: HashSet<CombNode> = HashSet::new();
        for lp in &sparse_loops {
            all_absorbed.extend(lp.absorbed_nodes.iter().copied());
        }
        let remaining_nodes: Vec<CombNode> = nodes_vec
            .iter()
            .copied()
            .filter(|n| !all_absorbed.contains(n))
            .collect();

        let mut unconditional_reads: HashSet<FlatSigId> = HashSet::new();
        let mut extra_guarded_reads: Vec<(FlatSigId, HashSet<FlatSigId>)> = Vec::new();
        for p in &shared.data_outputs {
            unconditional_reads.insert(p.signal);
        }
        let mut sparse_target_sigs: HashSet<FlatSigId> = HashSet::new();
        for lp in &sparse_loops {
            for t in &lp.targets {
                sparse_target_sigs.insert(t.dst_sig);
            }
            unconditional_reads.insert(lp.mask_sig);
            for &(ms, _, _) in &lp.extra_pos_masks {
                unconditional_reads.insert(ms);
            }
            for &(ms, _, _) in &lp.neg_masks {
                unconditional_reads.insert(ms);
            }
            let mut lp_pos = HashSet::new();
            lp_pos.insert(lp.mask_sig);
            for &(ms, _, _) in &lp.extra_pos_masks {
                lp_pos.insert(ms);
            }
            for ig in &lp.inv_guards {
                collect_expr_sigs(ig, &mut unconditional_reads);
                collect_positive_guard_sigs(ig, &mut lp_pos);
            }
            let mut body_reads = HashSet::new();
            for csg in &lp.common_slot_guards {
                collect_comb_idx_expr_sigs(csg, &mut body_reads);
            }
            for t in &lp.targets {
                for ec in &t.extra_conds {
                    collect_comb_idx_expr_sigs(ec, &mut body_reads);
                }
            }
            for r in body_reads {
                extra_guarded_reads.push((r, lp_pos.clone()));
            }
        }
        for &sig in &shared.cached_state_wire_set {
            if let Some(gs) = cached_wire_guards.as_ref().and_then(|m| m.get(&sig))
                && !gs.is_empty()
            {
                extra_guarded_reads.push((sig, gs.clone()));
            } else {
                unconditional_reads.insert(sig);
            }
        }

        let empty_wire_defs: WireDefs<'_> = WireDefs::default();
        let empty_set: HashSet<FlatSigId> = HashSet::new();
        let non_scalar_regs: HashSet<FlatSigId> = shared.unpacked_arrays.keys().copied().collect();
        let guard_plan = plan_pre_seq_guards(
            &remaining_nodes,
            &[],
            &empty_wire_defs,
            &shared.guaranteed_onehot,
            &unconditional_reads,
            &extra_guarded_reads,
            &empty_set,
            &empty_set,
            &non_scalar_regs,
            &empty_set,
            &empty_set,
            flat,
        );

        let live_set: HashSet<CombNode> = remaining_nodes
            .into_iter()
            .filter(|cnode| {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(*cnode, flat, &mut ws);
                ws.is_empty()
                    || ws.iter().any(|s| {
                        !guard_plan.dead_sigs.contains(s)
                            || external_live.contains(s)
                            || unconditional_reads.contains(s)
                    })
            })
            .collect();

        let mut loops_at: HashMap<usize, Vec<usize>> = HashMap::new();
        for (li, lp) in sparse_loops.iter().enumerate() {
            loops_at.entry(lp.emit_at_index).or_default().push(li);
        }
        let mut items: Vec<FrameCombItem> = Vec::with_capacity(live_set.len() + sparse_loops.len());
        let mut sched_storage: Vec<(HashSet<FlatSigId>, Vec<FlatSigId>, &[FlatSigId])> =
            Vec::with_capacity(live_set.len() + sparse_loops.len());
        for (pos, &cnode) in nodes_vec.iter().enumerate() {
            if live_set.contains(&cnode) {
                let mut reads = HashSet::new();
                collect_comb_node_read_sigs(cnode, flat, &mut reads);
                let mut writes = Vec::new();
                collect_comb_node_written(cnode, flat, &mut writes);
                let guards = guard_plan
                    .node_guards
                    .get(&cnode)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                items.push(FrameCombItem::Node(cnode));
                sched_storage.push((reads, writes, guards));
            }
            if let Some(lis) = loops_at.get(&pos) {
                for &li in lis {
                    let lp = &sparse_loops[li];
                    let writes: Vec<FlatSigId> = lp.targets.iter().map(|t| t.dst_sig).collect();
                    items.push(FrameCombItem::SparseLoop(li));
                    sched_storage.push((lp.reads.clone(), writes, &[]));
                }
            }
        }
        let sched_refs: Vec<SchedItem<'_>> = sched_storage
            .iter()
            .map(|(reads, writes, guards)| SchedItem {
                reads: reads.clone(),
                writes: writes.clone(),
                guards,
            })
            .collect();
        let scheduled_order = schedule_items_by_guard(&sched_refs);
        let scheduled_items: Vec<FrameCombItem> =
            scheduled_order.iter().map(|&i| items[i]).collect();

        let mut ext_uses = external_live;
        ext_uses.extend(unconditional_reads.iter().copied());
        ext_uses.extend(sparse_target_sigs.iter().copied());
        for lp in &sparse_loops {
            ext_uses.extend(lp.reads.iter().copied());
        }

        let sub_em = CppEmitter::sub(shared, 0);
        let mut all_written_sigs: Vec<FlatSigId> = Vec::new();
        for &it in &scheduled_items {
            match it {
                FrameCombItem::Node(n) => {
                    collect_comb_node_written_sigs(n, flat, &mut all_written_sigs);
                }
                FrameCombItem::SparseLoop(li) => {
                    for t in &sparse_loops[li].targets {
                        all_written_sigs.push(t.dst_sig);
                    }
                }
                FrameCombItem::SliceMux(_) => {}
            }
        }
        all_written_sigs.sort();
        all_written_sigs.dedup();
        let mut preset_dsts: HashMap<FlatSigId, String> = HashMap::new();
        let mut base_overrides: HashMap<FlatSigId, String> = HashMap::new();
        let mut preset_z: Vec<(FlatSigId, String)> = Vec::new();
        for &sig in &all_written_sigs {
            let fs = flat.signal(sig);
            if fs.width == 0 {
                continue;
            }
            if fs.kind == SignalKind::PortOutput {
                let ident = sub_em.port_output_expr(sig);
                preset_dsts.insert(sig, ident.clone());
                preset_z.push((sig, format!("{ident} = {{}};")));
            } else if shared.cached_state_wire_set.contains(&sig) {
                let cname = format!("c_{}", shared.sig_names[sig.0 as usize]);
                preset_dsts.insert(sig, cname.clone());
                base_overrides.insert(sig, cname.clone());
                preset_z.push((sig, format!("{cname} = {{}};")));
            }
        }

        let comb_plan = Arc::new(plan_comb_frame(
            shared,
            scheduled_items,
            &guard_plan.node_guards,
            sparse_loops,
            &ext_uses,
            &base_overrides,
            &preset_dsts,
            &preset_z,
            true,
            &[],
            "_f",
        ));

        let frame_name = "_EvalStateCombFrame".to_string();
        emit_frame_struct(
            priv_frames,
            &frame_name,
            &comb_plan.uninit_frame_fields,
            &comb_plan.zero_frame_fields,
        );
        emit_helper_comb_jobs(
            shared,
            cls,
            priv_decls,
            jobs,
            next_id,
            &comb_plan,
            frame_name.clone(),
            "_esc".to_string(),
            PartitionEmitMode::None,
            None,
            "_f",
            None,
        );

        let sid = *next_id;
        *next_id += 1;
        let cls_s = cls.clone();
        jobs.push(Box::new(move || {
            let mut sub = CppEmitter::sub(shared, 0);
            sub.line(&format!("void {cls_s}::eval_state_comb() noexcept {{"));
            sub.indent += 1;
            sub.line(&format!("{frame_name} _f;"));
            if comb_plan.uninit_frame_fields.is_empty() && comb_plan.zero_frame_fields.is_empty() {
                sub.line("(void)_f;");
            }
            for z in &comb_plan.zero_inits {
                sub.line(z);
            }
            emit_comb_driver_calls(&mut sub, &comb_plan, "_esc", false, "_f", "")?;
            sub.indent -= 1;
            sub.line("}");
            let lines = sub.out.lines().count();
            Ok(SplitMethod {
                stable_id: sid,
                code: sub.out,
                lines,
                affinity: None,
            })
        }));

        Ok(())
    }

    fn schedule_eval_comb(
        &self,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let analyzed = shared.analyzed;
        let cls = &shared.class_name;

        let nodes: Vec<CombNode> = if shared.options.enable_trace {
            let mut owned = HashSet::new();
            for dom in &analyzed.domains {
                for isl in &dom.fused_islands {
                    owned.extend(isl.owned_comb_nodes.iter().copied());
                }
            }
            analyzed
                .comb_topo
                .iter()
                .copied()
                .filter(|n| !owned.contains(n))
                .collect()
        } else if shared.use_state_cache {
            analyzed.input_output_comb_nodes.clone()
        } else {
            analyzed.output_comb_nodes.clone()
        };

        let est_lines: usize = nodes
            .iter()
            .map(|&n| est_comb_node_lines(n, flat))
            .sum::<usize>()
            + 8;

        if est_lines <= FRAME_METHOD_THRESHOLD_LINES {
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let is_part = shared.active_partition_plan.is_some();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                if is_part {
                    sub.part_ctx = PartitionEmitMode::Serial;
                }
                sub.line(&format!("void {cls_s}::eval_comb() noexcept {{"));
                sub.indent += 1;
                sub.emit_comb_nodes_into_outputs(&nodes, shared.options.enable_trace)?;
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
            return Ok(());
        }

        let sub_em = CppEmitter::sub(shared, 0);
        let mut all_written: Vec<FlatSigId> = Vec::new();
        for &cnode in &nodes {
            collect_comb_node_written_sigs(cnode, flat, &mut all_written);
        }
        all_written.sort();
        all_written.dedup();
        let mut preset_dsts: HashMap<FlatSigId, String> = HashMap::new();
        let mut preset_z: Vec<(FlatSigId, String)> = Vec::new();
        let mut traced_wire_sigs: Vec<FlatSigId> = Vec::new();
        let mut ext_uses: HashSet<FlatSigId> = HashSet::new();
        for &sig in &all_written {
            let fs = flat.signal(sig);
            if fs.kind == SignalKind::PortOutput {
                let dst = sub_em.port_output_expr(sig);
                preset_dsts.insert(sig, dst.clone());
                preset_z.push((sig, format!("{dst} = {{}};")));
            } else if shared.options.enable_trace && shared.traced_wires.contains(&sig) {
                ext_uses.insert(sig);
                traced_wire_sigs.push(sig);
            }
        }

        let scheduled_items: Vec<FrameCombItem> =
            nodes.iter().copied().map(FrameCombItem::Node).collect();
        let comb_plan = Arc::new(plan_comb_frame(
            shared,
            scheduled_items,
            &HashMap::new(),
            Vec::new(),
            &ext_uses,
            &HashMap::new(),
            &preset_dsts,
            &preset_z,
            false,
            &[],
            "_f",
        ));
        let frame_name = "_EvalCombFrame".to_string();
        emit_frame_struct(
            priv_frames,
            &frame_name,
            &comb_plan.uninit_frame_fields,
            &comb_plan.zero_frame_fields,
        );
        let eval_comb_part_mode = if shared.active_partition_plan.is_some() {
            PartitionEmitMode::Serial
        } else {
            PartitionEmitMode::None
        };
        emit_helper_comb_jobs(
            shared,
            cls,
            priv_decls,
            jobs,
            next_id,
            &comb_plan,
            frame_name.clone(),
            "_ec".to_string(),
            eval_comb_part_mode,
            None,
            "_f",
            None,
        );

        let sid = *next_id;
        *next_id += 1;
        let cls_s = cls.clone();
        let is_part = shared.active_partition_plan.is_some();
        jobs.push(Box::new(move || {
            let mut sub = CppEmitter::sub(shared, 0);
            if is_part {
                sub.part_ctx = PartitionEmitMode::Serial;
            }
            sub.line(&format!("void {cls_s}::eval_comb() noexcept {{"));
            sub.indent += 1;
            sub.line(&format!("{frame_name} _f;"));
            if comb_plan.uninit_frame_fields.is_empty() && comb_plan.zero_frame_fields.is_empty() {
                sub.line("(void)_f;");
            }
            for z in &comb_plan.zero_inits {
                sub.line(z);
            }
            emit_comb_driver_calls(&mut sub, &comb_plan, "_ec", false, "_f", "")?;
            for sig in traced_wire_sigs {
                if comb_plan.frame_wires.contains(&sig) {
                    let sname = &shared.sig_names[sig.0 as usize];
                    let src = &comb_plan.read_overrides[&sig];
                    sub.line(&format!("tw_{sname} = {src};"));
                }
            }
            sub.indent -= 1;
            sub.line("}");
            sub.part_ctx = PartitionEmitMode::None;
            let lines = sub.out.lines().count();
            Ok(SplitMethod {
                stable_id: sid,
                code: sub.out,
                lines,
                affinity: None,
            })
        }));

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_standard_clock(
        &self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &Arc<ClockDomainAnalysis>,
        steady_plan: &Option<Arc<DomainSteadyPlan>>,
        header: &mut CppEmitter<'a>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let steady_plan = steady_plan
            .as_ref()
            .expect("missing steady_plan for non-partitioned domain");
        let shared = self.shared;
        let cls = &shared.class_name;
        let cname = cpp_ident(&clk.name);
        let is_mt_indep = header.is_mt() && shared.clock_indep.all_independent;

        header.line(&format!("void step_{cname}() noexcept;"));
        if is_mt_indep {
            header.line(&format!("void eval_domain_comb_{cname}() noexcept;"));
            header.line(&format!("void step_domain_{cname}() noexcept;"));
            priv_decls.line(&format!("void step_steady_{cname}() noexcept;"));

            self.schedule_steady_plan_method(
                &cname,
                format!("step_steady_{cname}"),
                format!("_St_{cname}Frame"),
                format!("_st_{cname}"),
                dom,
                steady_plan,
                None,
                false,
                None,
                priv_frames,
                priv_decls,
                jobs,
                next_id,
            )?;

            let sid1 = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let cn = cname.clone();
            let trace_en = shared.options.enable_trace;
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!("void {cls_s}::step_{cn}() noexcept {{"));
                sub.indent += 1;
                sub.line(&format!("step_steady_{cn}();"));
                sub.emit_call_post_state_comb();
                if trace_en {
                    sub.line(&format!(
                        "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cn}\", false);"
                    ));
                }
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid1,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));

            let sid2 = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let cn = cname.clone();
            jobs.push(Box::new(move || {
                let dom_nodes = shared.clock_indep.domain_output_comb_nodes[dom_idx].clone();
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!("void {cls_s}::eval_domain_comb_{cn}() noexcept {{"));
                sub.indent += 1;
                sub.emit_comb_nodes_into_outputs(&dom_nodes, false)?;
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid2,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));

            let sid3 = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let cn = cname.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!("void {cls_s}::step_domain_{cn}() noexcept {{"));
                sub.indent += 1;
                sub.line(&format!("step_steady_{cn}();"));
                sub.line(&format!("eval_domain_comb_{cn}();"));
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid3,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        } else {
            self.schedule_steady_plan_method(
                &cname,
                format!("step_{cname}"),
                format!("_Step_{cname}Frame"),
                format!("_sc_{cname}"),
                dom,
                steady_plan,
                None,
                true,
                shared.options.enable_trace.then_some(cname.as_str()),
                priv_frames,
                priv_decls,
                jobs,
                next_id,
            )?;
        }

        if header.fused_run_eligible() {
            self.emit_thin_run_template(header, &cname);
        }

        self.schedule_reset_and_batch(
            dom_idx,
            clk,
            dom,
            header,
            priv_frames,
            priv_decls,
            jobs,
            next_id,
        )?;
        Ok(())
    }

    fn emit_thin_run_template(&self, header: &mut CppEmitter<'a>, cname: &str) {
        let outs: Vec<String> = self
            .shared
            .data_outputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        let ins: Vec<String> = self
            .shared
            .data_inputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        let has_asserts = !self.shared.flat.assertions.is_empty();
        header.line("template <class IO>");
        header.line(&format!(
            "[[gnu::always_inline]] inline uint64_t run_{cname}(IO&& io, uint64_t n) noexcept {{"
        ));
        header.indent += 1;
        header.line(&format!("Inputs _in{{{}}};", ins.join(", ")));
        header.line("uint64_t _it = 0;");
        header.line("for (; _it < n; ++_it) {");
        header.indent += 1;
        header.line(&format!("const Outputs _o{{{}}};", outs.join(", ")));
        header.line("if (!io(_o, _in)) break;");
        for name in &ins {
            header.line(&format!("{name} = _in.{name};"));
        }
        if has_asserts {
            header.line("neo_assertion_failure = nullptr;");
        }
        header.line(&format!("step_{cname}();"));
        if has_asserts {
            header.line("if (__builtin_expect(neo_assertion_failure != nullptr, 0)) break;");
        }
        header.indent -= 1;
        header.line("}");
        for name in &ins {
            header.line(&format!("{name} = _in.{name};"));
        }
        header.line("eval_state_comb();");
        header.line("return _it;");
        header.indent -= 1;
        header.line("}");
        header.blank();
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_partitioned_clock(
        &self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &Arc<ClockDomainAnalysis>,
        header: &mut CppEmitter<'a>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let cls = &shared.class_name;
        let cname = cpp_ident(&clk.name);
        let pp = shared
            .active_partition_plan
            .expect("schedule_partitioned_clock without active_partition_plan");
        let k_total = pp.partitions.len();

        let cg_threads = resolve_codegen_threads(shared.options.codegen_threads);
        let part_plans: Vec<Arc<DomainSteadyPlan>> =
            run_parallel(pp.partitions.iter().collect(), cg_threads, |part| {
                let subset = PartitionSubset {
                    part,
                    assert_set: part.assertions.iter().copied().collect(),
                    mem_set: part.memories.iter().copied().collect(),
                    island_set: part.islands.iter().copied().collect(),
                };
                Ok(Arc::new(
                    CppEmitter::sub(shared, 0).plan_steady_for_subset(dom, Some(&subset)),
                ))
            })?;

        for (part, part_plan) in pp.partitions.iter().zip(part_plans) {
            let k = part.id;

            header.line(&format!(
                "[[gnu::noinline]] void step_part_{k}(uint32_t _cur, uint32_t _nxt) noexcept;"
            ));
            self.schedule_steady_plan_method(
                &cname,
                format!("step_part_{k}"),
                format!("_Part_{k}Frame"),
                format!("_p{k}"),
                dom,
                &part_plan,
                Some(k),
                false,
                None,
                priv_frames,
                priv_decls,
                jobs,
                next_id,
            )?;
        }

        header.line("void eval_post_barrier_outputs() noexcept;");
        {
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.part_ctx = PartitionEmitMode::Serial;
                sub.line(&format!("void {cls_s}::eval_post_barrier_outputs() noexcept {{"));
                sub.indent += 1;
                for part in &pp.partitions {
                    let k = part.id;
                    for &osig in &part.owned_outputs {
                        let pname = cpp_ident(&flat.signal(osig).name);
                        sub.line(&format!("{pname} = part_out_{k}_.{pname};"));
                    }
                }
                if !pp.post_barrier_output_comb_nodes.is_empty() {
                    sub.emit_comb_nodes_into_outputs(&pp.post_barrier_output_comb_nodes, false)?;
                }
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }

        header.line(&format!(
            "void step_{cname}_parallel_dispatch_pool(neo_sim::WorkerPool* _pool, uint32_t _active) noexcept;"
        ));
        header.line(&format!(
            "void step_{cname}_parallel_dispatch() noexcept;"
        ));
        {
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let cn = cname.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!(
                    "void {cls_s}::step_{cn}_parallel_dispatch_pool(neo_sim::WorkerPool* _pool, uint32_t _active) noexcept {{"
                ));
                sub.indent += 1;
                sub.line("const uint32_t _cur = parity_;");
                sub.line("const uint32_t _nxt = _cur ^ 1u;");
                sub.line("if (_active <= 1u) {");
                sub.indent += 1;
                for part in &pp.partitions {
                    sub.line(&format!("step_part_{}(_cur, _nxt);", part.id));
                }
                sub.indent -= 1;
                sub.line("} else {");
                sub.indent += 1;
                sub.line(
                    "_pool->run_slots(_active, [this, _cur, _nxt, _active](uint32_t _tid) noexcept {",
                );
                sub.indent += 1;
                sub.line(&format!(
                    "for (uint32_t _p = _tid; _p < {k_total}u; _p += _active) {{"
                ));
                sub.indent += 1;
                sub.line("switch (_p) {");
                for part in &pp.partitions {
                    let k = part.id;
                    sub.line(&format!("  case {k}u: step_part_{k}(_cur, _nxt); break;"));
                }
                sub.line("  default: break;");
                sub.line("}");
                sub.indent -= 1;
                sub.line("}");
                sub.indent -= 1;
                sub.line("});");
                sub.indent -= 1;
                sub.line("}");
                if !flat.assertions.is_empty() {
                    let assert_parts: Vec<usize> = pp
                        .partitions
                        .iter()
                        .filter(|p| !p.assertions.is_empty())
                        .map(|p| p.id)
                        .collect();
                    if !assert_parts.is_empty() {
                        sub.line("const char* _best_msg = nullptr;");
                        sub.line("uint32_t _best_idx = ~0u;");
                        for k in assert_parts {
                            sub.line(&format!(
                                "if (part_{k}_.assert_fail != nullptr && part_{k}_.assert_idx < _best_idx) {{"
                            ));
                            sub.line(&format!(
                                "  _best_idx = part_{k}_.assert_idx; _best_msg = part_{k}_.assert_fail;"
                            ));
                            sub.line("}");
                        }
                        sub.line("if (__builtin_expect(_best_msg != nullptr, 0)) {");
                        sub.line("  neo_assertion_failure = _best_msg;");
                        sub.line("  std::fprintf(stderr, \"%s\\n\", neo_assertion_failure);");
                        sub.line("  std::exit(EXIT_FAILURE);");
                        sub.line("}");
                    }
                }
                sub.line("parity_ = _nxt;");
                sub.indent -= 1;
                sub.line("}");
                sub.blank();
                sub.line(&format!(
                    "void {cls_s}::step_{cn}_parallel_dispatch() noexcept {{"
                ));
                sub.indent += 1;
                sub.line(&format!(
                    "const uint32_t _active = (mt_threads_ < {k_total}u) ? mt_threads_ : {k_total}u;"
                ));
                sub.line(&format!(
                    "step_{cn}_parallel_dispatch_pool((_active > 1u) ? ensure_pool() : nullptr, _active);"
                ));
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }

        let has_dom_asserts = flat.assertions.iter().any(|a| a.clock == dom.clock);
        if has_dom_asserts {
            header.line(&format!(
                "[[gnu::cold]] [[gnu::noinline]] bool check_{cname}_assertions() noexcept;"
            ));
            let assert_plan = Arc::new(header.plan_assert_cone(dom));
            let dom_assert_count = flat.assertions.iter().filter(|a| a.clock == dom.clock).count();
            let assert_est_lines: usize = assert_plan
                .live_nodes
                .iter()
                .map(|&n| est_comb_node_lines(n, flat))
                .sum::<usize>()
                + dom_assert_count
                + 16;

            if assert_est_lines <= FRAME_METHOD_THRESHOLD_LINES {
                let sid = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                let dom_c = Arc::clone(dom);
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    sub.part_ctx = PartitionEmitMode::Serial;
                    sub.assert_return_bool = true;
                    sub.line(&format!("bool {cls_s}::check_{cn}_assertions() noexcept {{"));
                    sub.indent += 1;
                    let body_res = sub.emit_check_assertions_body(&dom_c, &assert_plan);
                    sub.indent -= 1;
                    sub.line("}");
                    sub.assert_return_bool = false;
                    sub.part_ctx = PartitionEmitMode::None;
                    body_res?;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));
            } else {
                let frame_name = format!("_Chk_{cname}Frame");
                let tag = format!("_chk_{cname}");
                let scheduled = schedule_comb_nodes_by_guard(
                    &assert_plan.live_nodes,
                    &assert_plan.guard_plan.node_guards,
                    &HashSet::new(),
                    flat,
                );
                let sched_items: Vec<FrameCombItem> =
                    scheduled.into_iter().map(FrameCombItem::Node).collect();
                let comb_plan = Arc::new(plan_comb_frame(
                    shared,
                    sched_items,
                    &assert_plan.guard_plan.node_guards,
                    Vec::new(),
                    &assert_plan.external_uses,
                    &HashMap::new(),
                    &HashMap::new(),
                    &[],
                    false,
                    &[],
                    "_f",
                ));
                emit_frame_struct(
                    priv_frames,
                    &frame_name,
                    &comb_plan.uninit_frame_fields,
                    &comb_plan.zero_frame_fields,
                );
                emit_helper_comb_jobs(
                    shared,
                    cls,
                    priv_decls,
                    jobs,
                    next_id,
                    &comb_plan,
                    frame_name.clone(),
                    tag.clone(),
                    PartitionEmitMode::Serial,
                    None,
                    "_f",
                    None,
                );

                let assert_fn = format!("{tag}_asserts");
                priv_decls.line(&format!("bool {assert_fn}(const {frame_name}& _f) noexcept;"));
                {
                    let sid = *next_id;
                    *next_id += 1;
                    let cls_s = cls.clone();
                    let frm = frame_name.clone();
                    let afn = assert_fn.clone();
                    let dom_c = Arc::clone(dom);
                    let ap_c = Arc::clone(&assert_plan);
                    let cp_c = Arc::clone(&comb_plan);
                    jobs.push(Box::new(move || {
                        let mut sub = CppEmitter::sub(shared, 0);
                        sub.part_ctx = PartitionEmitMode::Serial;
                        sub.assert_return_bool = true;
                        sub.line(&format!("bool {cls_s}::{afn}(const {frm}& _f) noexcept {{"));
                        sub.indent += 1;
                        sub.line("(void)_f;");
                        let empty_ring = HashMap::new();
                        let ascope = ReadScope::Member {
                            overrides: &cp_c.read_overrides,
                            ring_elem_overrides: &empty_ring,
                        };
                        sub.emit_assertions_only(&dom_c, false, &ap_c.assertion_plan, &ascope);
                        sub.line("return false;");
                        sub.indent -= 1;
                        sub.line("}");
                        sub.assert_return_bool = false;
                        sub.part_ctx = PartitionEmitMode::None;
                        let lines = sub.out.lines().count();
                        Ok(SplitMethod {
                            stable_id: sid,
                            code: sub.out,
                            lines,
                            affinity: None,
                        })
                    }));
                }

                let sid = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                let frm = frame_name;
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    sub.part_ctx = PartitionEmitMode::Serial;
                    sub.line(&format!("bool {cls_s}::check_{cn}_assertions() noexcept {{"));
                    sub.indent += 1;
                    sub.line(&format!("{frm} _f;"));
                    if comb_plan.uninit_frame_fields.is_empty()
                        && comb_plan.zero_frame_fields.is_empty()
                    {
                        sub.line("(void)_f;");
                    }
                    for z in &comb_plan.zero_inits {
                        sub.line(z);
                    }
                    emit_comb_driver_calls(&mut sub, &comb_plan, &tag, false, "_f", "")?;
                    sub.line(&format!("return {assert_fn}(_f);"));
                    sub.indent -= 1;
                    sub.line("}");
                    sub.part_ctx = PartitionEmitMode::None;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));
            }
        }

        header.line(&format!("void step_{cname}() noexcept;"));
        {
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let cn = cname.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.line(&format!("void {cls_s}::step_{cn}() noexcept {{"));
                sub.indent += 1;
                if has_dom_asserts {
                    sub.line(&format!(
                        "if (__builtin_expect(neo_capture_assertions, 0)) {{ if (check_{cn}_assertions()) return; }}"
                    ));
                }
                sub.line(&format!("step_{cn}_parallel_dispatch();"));
                sub.line("eval_post_barrier_outputs();");
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }

        if header.fused_run_eligible() {
            let outs: Vec<String> = shared
                .data_outputs
                .iter()
                .map(|p| cpp_ident(&p.name))
                .collect();
            let ins: Vec<String> = shared
                .data_inputs
                .iter()
                .map(|p| cpp_ident(&p.name))
                .collect();
            header.line("template <class IO>");
            header.line(&format!(
                "[[gnu::always_inline]] inline uint64_t run_{cname}(IO&& io, uint64_t n) noexcept {{"
            ));
            header.indent += 1;
            header.line(&format!("Inputs _in{{{}}};", ins.join(", ")));
            header.line(&format!(
                "const uint32_t _active = (mt_threads_ < {k_total}u) ? mt_threads_ : {k_total}u;"
            ));
            header.line(
                "neo_sim::WorkerPool* const _pool = (_active > 1u) ? ensure_pool() : nullptr;",
            );
            header.line("uint64_t _it = 0;");
            header.line("for (; _it < n; ++_it) {");
            header.indent += 1;
            header.line(&format!("const Outputs _o{{{}}};", outs.join(", ")));
            header.line("if (!io(_o, _in)) break;");
            for name in &ins {
                header.line(&format!("{name} = _in.{name};"));
            }
            if has_dom_asserts {
                header.line("if (__builtin_expect(neo_capture_assertions, 0)) {");
                header.line(&format!("  if (check_{cname}_assertions()) break;"));
                header.line("}");
            }
            header.line(&format!(
                "step_{cname}_parallel_dispatch_pool(_pool, _active);"
            ));
            header.line("eval_post_barrier_outputs();");
            header.indent -= 1;
            header.line("}");
            for name in &ins {
                header.line(&format!("{name} = _in.{name};"));
            }
            header.line("return _it;");
            header.indent -= 1;
            header.line("}");
            header.blank();
        }

        self.schedule_reset_and_batch(
            dom_idx,
            clk,
            dom,
            header,
            priv_frames,
            priv_decls,
            jobs,
            next_id,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_reset_and_batch(
        &self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &Arc<ClockDomainAnalysis>,
        header: &mut CppEmitter<'a>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let cls = &shared.class_name;
        let cname = cpp_ident(&clk.name);
        let is_part = shared.active_partition_plan.is_some();

        if let Some(rst_port_name) = &clk.reset_port_name {
            let rident = cpp_ident(rst_port_name);
            if header.has_async_reset(clk, dom) {
                header.line(&format!("void apply_async_reset_{cname}() noexcept;"));
                let sid = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                let trace_en = shared.options.enable_trace;
                let rst_k = clk.reset_kind;
                let dom_c = Arc::clone(dom);
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    if is_part {
                        sub.part_ctx = PartitionEmitMode::Serial;
                    }
                    sub.line(&format!("void {cls_s}::apply_async_reset_{cn}() noexcept {{"));
                    sub.indent += 1;
                    let empty = HashMap::new();
                    let scope = ReadScope::PureLocal { locals: &empty };
                    if rst_k == Some(IrResetKind::Async) {
                        let reg_dsts = sub.stateful_reg_member_map(&dom_c);
                        sub.emit_stmts(&dom_c.stateful_reset_stmts, &scope, &reg_dsts)?;
                        for isl in &dom_c.fused_islands {
                            if isl.reset_policy == IslandResetPolicy::AllConstReset {
                                sub.line(&format!("init_pipe_{}(true);", isl.id));
                            }
                        }
                    }
                    if !dom_c.cascaded_async_reset_stmts.is_empty() {
                        let all_reg_dsts = sub.all_reg_member_map();
                        sub.emit_stmts(&dom_c.cascaded_async_reset_stmts, &scope, &all_reg_dsts)?;
                    }
                    if rst_k == Some(IrResetKind::Async) {
                        sub.emit_submodule_async_resets(dom_c.clock);
                    }
                    sub.emit_call_post_state_comb();
                    if trace_en {
                        sub.line(&format!(
                            "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cn}\", true);"
                        ));
                    }
                    sub.indent -= 1;
                    sub.line("}");
                    sub.part_ctx = PartitionEmitMode::None;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));
            }

            header.line(&format!("void step_{cname}_reset() noexcept;"));
            self.schedule_domain_step_method(
                &cname,
                format!("step_{cname}_reset"),
                format!("_Reset_{cname}Frame"),
                format!("_rst_{cname}"),
                dom,
                true,
                is_part,
                shared.options.enable_trace.then_some(cname.as_str()),
                priv_frames,
                priv_decls,
                jobs,
                next_id,
            )?;

            let active_cond = if clk.reset_active_low {
                format!("({rident} == 0)")
            } else {
                format!("({rident} != 0)")
            };
            header.line(&format!("inline void step_{cname}_checked() noexcept {{"));
            header.indent += 1;
            header.line(&format!(
                "if (__builtin_expect({active_cond}, 0)) {{ step_{cname}_reset(); }} else {{ step_{cname}(); }}"
            ));
            header.indent -= 1;
            header.line("}");
            header.blank();
        }

        let soa_params = header.soa_param_list();
        let trivial_delay_in_large_domain = is_part
            || (dom.stateful_regs.len() >= 8
                && !dom.fused_islands.iter().any(island_has_comb_work));

        let emit_std_domain_soa_decl_and_job =
            |hdr: &mut CppEmitter<'a>,
             jbs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
             nid: &mut usize| {
                if hdr.is_mt()
                    && shared.clock_indep.all_independent
                    && mt::domain_has_soa_batch(dom_idx, shared.analyzed, shared.clock_indep)
                {
                    let std_params = hdr.std_domain_soa_param_list(dom_idx);
                    hdr.line(&format!(
                        "void step_batch_{cname}_domain_soa({std_params}) noexcept;"
                    ));
                    let sid = *nid;
                    *nid += 1;
                    let cls_s = cls.clone();
                    let cn = cname.clone();
                    jbs.push(Box::new(move || {
                        let mut sub = CppEmitter::sub(shared, 0);
                        let ps = sub.std_domain_soa_param_list(dom_idx);
                        sub.line(&format!(
                            "void {cls_s}::step_batch_{cn}_domain_soa({ps}) noexcept {{"
                        ));
                        sub.indent += 1;
                        sub.line("for (size_t i = 0; i < n; ++i) {");
                        sub.indent += 1;
                        for &s in &shared.clock_indep.domain_input_ports[dom_idx] {
                            let pname = cpp_ident(&flat.signal(s).name);
                            sub.line(&format!("{pname} = in_{pname}[i];"));
                        }
                        sub.line(&format!("step_domain_{cn}();"));
                        for &s in &shared.clock_indep.domain_output_ports[dom_idx] {
                            let pname = cpp_ident(&flat.signal(s).name);
                            sub.line(&format!("out_{pname}[i] = {pname};"));
                        }
                        sub.indent -= 1;
                        sub.line("}");
                        sub.indent -= 1;
                        sub.line("}");
                        let lines = sub.out.lines().count();
                        Ok(SplitMethod {
                            stable_id: sid,
                            code: sub.out,
                            lines,
                            affinity: None,
                        })
                    }));
                }
            };

        match dom.batch_strategy {
            BatchStrategy::OpenLoopVectorized { island_id, depth } => {
                let isl = shared.islands[&island_id];
                let batch_aff = Some(format!("pipe_batch_{dom_idx}"));
                if flat.clocks.len() == 1 {
                    header.line(&format!(
                        "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept;"
                    ));
                    header.line(&format!(
                        "void step_batch_{cname}_soa({soa_params}) noexcept;"
                    ));

                    let sid1 = *next_id;
                    *next_id += 1;
                    let cls_s = cls.clone();
                    let cn = cname.clone();
                    let aff = batch_aff.clone();
                    let dom_c = Arc::clone(dom);
                    jobs.push(Box::new(move || {
                        let mut sub = CppEmitter::sub(shared, 0);
                        sub.line(&format!(
                            "void {cls_s}::step_batch_{cn}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                        ));
                        sub.indent += 1;
                        sub.emit_open_loop_batch_body(
                            isl, &dom_c, depth, &cn, false, false, None,
                        )?;
                        sub.indent -= 1;
                        sub.line("}");
                        let lines = sub.out.lines().count();
                        Ok(SplitMethod {
                            stable_id: sid1,
                            code: sub.out,
                            lines,
                            affinity: aff,
                        })
                    }));

                    let sid2 = *next_id;
                    *next_id += 1;
                    let cls_s = cls.clone();
                    let cn = cname.clone();
                    let aff = batch_aff;
                    let dom_c = Arc::clone(dom);
                    jobs.push(Box::new(move || {
                        let mut sub = CppEmitter::sub(shared, 0);
                        let sp = sub.soa_param_list();
                        sub.line(&format!("void {cls_s}::step_batch_{cn}_soa({sp}) noexcept {{"));
                        sub.indent += 1;
                        sub.emit_open_loop_batch_body(isl, &dom_c, depth, &cn, true, false, None)?;
                        sub.indent -= 1;
                        sub.line("}");
                        let lines = sub.out.lines().count();
                        Ok(SplitMethod {
                            stable_id: sid2,
                            code: sub.out,
                            lines,
                            affinity: aff,
                        })
                    }));
                } else {
                    let dom_soa_params = header.domain_soa_param_list(isl, dom);
                    if header.is_mt() {
                        let dom_soa_args = header.domain_soa_arg_list(isl, dom);
                        header.line(&format!(
                            "void step_batch_{cname}_domain_soa_impl({dom_soa_params}, bool _allow_mt) noexcept;"
                        ));
                        header.line(&format!(
                            "inline void step_batch_{cname}_domain_soa({dom_soa_params}) noexcept {{ step_batch_{cname}_domain_soa_impl({dom_soa_args}, true); }}"
                        ));
                        let sid = *next_id;
                        *next_id += 1;
                        let cls_s = cls.clone();
                        let cn = cname.clone();
                        let dom_c = Arc::clone(dom);
                        jobs.push(Box::new(move || {
                            let mut sub = CppEmitter::sub(shared, 0);
                            let ps = sub.domain_soa_param_list(isl, &dom_c);
                            sub.line(&format!(
                                "void {cls_s}::step_batch_{cn}_domain_soa_impl({ps}, bool _allow_mt) noexcept {{"
                            ));
                            sub.indent += 1;
                            sub.emit_open_loop_batch_body(
                                isl,
                                &dom_c,
                                depth,
                                &cn,
                                true,
                                true,
                                Some("_allow_mt"),
                            )?;
                            sub.indent -= 1;
                            sub.line("}");
                            let lines = sub.out.lines().count();
                            Ok(SplitMethod {
                                stable_id: sid,
                                code: sub.out,
                                lines,
                                affinity: batch_aff,
                            })
                        }));
                    } else {
                        header.line(&format!(
                            "void step_batch_{cname}_domain_soa({dom_soa_params}) noexcept;"
                        ));
                        let sid = *next_id;
                        *next_id += 1;
                        let cls_s = cls.clone();
                        let cn = cname.clone();
                        let dom_c = Arc::clone(dom);
                        jobs.push(Box::new(move || {
                            let mut sub = CppEmitter::sub(shared, 0);
                            let ps = sub.domain_soa_param_list(isl, &dom_c);
                            sub.line(&format!(
                                "void {cls_s}::step_batch_{cn}_domain_soa({ps}) noexcept {{"
                            ));
                            sub.indent += 1;
                            sub.emit_open_loop_batch_body(
                                isl, &dom_c, depth, &cn, true, true, None,
                            )?;
                            sub.indent -= 1;
                            sub.line("}");
                            let lines = sub.out.lines().count();
                            Ok(SplitMethod {
                                stable_id: sid,
                                code: sub.out,
                                lines,
                                affinity: batch_aff,
                            })
                        }));
                    }
                }
            }
            BatchStrategy::ClosedLoopSuperStep { k_min } => {
                header.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept;"
                ));
                header.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept;"
                ));

                let sid1 = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                let dom_c = Arc::clone(dom);
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    if is_part {
                        sub.part_ctx = PartitionEmitMode::Serial;
                    }
                    sub.line(&format!(
                        "void {cls_s}::step_batch_{cn}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                    ));
                    sub.indent += 1;
                    if trivial_delay_in_large_domain {
                        sub.emit_scalar_batch_loop(&cn, false);
                    } else {
                        sub.emit_closed_loop_superstep_body(&dom_c, k_min, &cn, false)?;
                    }
                    sub.indent -= 1;
                    sub.line("}");
                    sub.part_ctx = PartitionEmitMode::None;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid1,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));

                let sid2 = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                let dom_c = Arc::clone(dom);
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    if is_part {
                        sub.part_ctx = PartitionEmitMode::Serial;
                    }
                    let sp = sub.soa_param_list();
                    sub.line(&format!("void {cls_s}::step_batch_{cn}_soa({sp}) noexcept {{"));
                    sub.indent += 1;
                    if trivial_delay_in_large_domain {
                        sub.emit_scalar_batch_loop(&cn, true);
                    } else {
                        sub.emit_closed_loop_superstep_body(&dom_c, k_min, &cn, true)?;
                    }
                    sub.indent -= 1;
                    sub.line("}");
                    sub.part_ctx = PartitionEmitMode::None;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid2,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));
                emit_std_domain_soa_decl_and_job(header, jobs, next_id);
            }
            BatchStrategy::StandardLoop => {
                header.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept;"
                ));
                header.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept;"
                ));

                let sid1 = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    if is_part {
                        sub.part_ctx = PartitionEmitMode::Serial;
                    }
                    sub.line(&format!(
                        "void {cls_s}::step_batch_{cn}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                    ));
                    sub.indent += 1;
                    sub.emit_scalar_batch_loop(&cn, false);
                    sub.indent -= 1;
                    sub.line("}");
                    sub.part_ctx = PartitionEmitMode::None;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid1,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));

                let sid2 = *next_id;
                *next_id += 1;
                let cls_s = cls.clone();
                let cn = cname.clone();
                jobs.push(Box::new(move || {
                    let mut sub = CppEmitter::sub(shared, 0);
                    if is_part {
                        sub.part_ctx = PartitionEmitMode::Serial;
                    }
                    let sp = sub.soa_param_list();
                    sub.line(&format!("void {cls_s}::step_batch_{cn}_soa({sp}) noexcept {{"));
                    sub.indent += 1;
                    sub.emit_scalar_batch_loop(&cn, true);
                    sub.indent -= 1;
                    sub.line("}");
                    sub.part_ctx = PartitionEmitMode::None;
                    let lines = sub.out.lines().count();
                    Ok(SplitMethod {
                        stable_id: sid2,
                        code: sub.out,
                        lines,
                        affinity: None,
                    })
                }));
                emit_std_domain_soa_decl_and_job(header, jobs, next_id);
            }
        }
        header.blank();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_outlined_gated_group(
        &self,
        cname: &str,
        g_idx: usize,
        dom: &Arc<ClockDomainAnalysis>,
        steady_plan: &Arc<DomainSteadyPlan>,
        part_id: Option<usize>,
        parent_frame: Option<(&str, &HashMap<FlatSigId, String>)>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let cls = &shared.class_name;
        let grp = &steady_plan.groups[g_idx];
        let fn_name = match part_id {
            Some(k) => format!("step_part_{k}_gated_{g_idx}"),
            None => format!("step_gated_{cname}_{g_idx}"),
        };

        let part_params = if part_id.is_some() {
            ", uint32_t _cur, uint32_t _nxt"
        } else {
            ""
        };
        let sig_str = if let Some((pfn, _)) = parent_frame {
            format!("const {pfn}& _pf{part_params}")
        } else {
            let mut params =
                Vec::with_capacity(grp.ext_params.len() + usize::from(part_id.is_some()) * 2);
            if part_id.is_some() {
                params.push("uint32_t _cur".to_string());
                params.push("uint32_t _nxt".to_string());
            }
            for &sig in &grp.ext_params {
                let pname = format!("_p_{}", sig.0);
                let pty = if let Some(&ua) = shared.unpacked_arrays.get(&sig) {
                    format!("const std::array<{}, {}>&", cpp_type(ua.elem_w), ua.count)
                } else {
                    format!("neo_sim::param_t<{}>", flat.signal(sig).width)
                };
                params.push(format!("{pty} {pname}"));
            }
            params.join(", ")
        };
        priv_decls.line(&format!("[[gnu::noinline]] void {fn_name}({sig_str}) noexcept;"));

        let est_lines: usize = grp
            .comb_nodes
            .iter()
            .map(|&n| est_comb_node_lines(n, flat))
            .sum::<usize>()
            + grp.seq_stmts.iter().map(est_stmt_lines).sum::<usize>()
            + 8;

        let mut avail_outs = HashSet::new();
        if parent_frame.is_some() && part_id.is_none() {
            avail_outs.extend(shared.cached_state_output_set.iter().copied());
        }
        for &sig in &grp.ext_params {
            if flat.signal(sig).kind == SignalKind::PortOutput {
                avail_outs.insert(sig);
            }
        }
        let root_sig = flat.signal(grp.root_en);

        if est_lines <= FRAME_METHOD_THRESHOLD_LINES {
            let mut caller_overrides: HashMap<FlatSigId, String> = HashMap::new();
            if let Some((_, pf_map)) = parent_frame {
                for &sig in &grp.ext_params {
                    if let Some(suffix) = pf_map.get(&sig) {
                        caller_overrides.insert(sig, format!("_pf.{suffix}"));
                    }
                }
                if root_sig.kind == SignalKind::Wire && root_sig.width == 1 {
                    caller_overrides
                        .entry(grp.root_en)
                        .or_insert_with(|| "uint8_t(1)".to_string());
                }
            }
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let cn = cname.to_string();
            let fn_n = fn_name;
            let sig_s = sig_str;
            let has_pf = parent_frame.is_some();
            let dom_c = Arc::clone(dom);
            let sp_c = Arc::clone(steady_plan);
            jobs.push(Box::new(move || {
                let mut raw = CppEmitter::sub(shared, 0);
                if let Some(k) = part_id {
                    raw.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
                }
                let code = if has_pf {
                    raw.line(&format!("void {cls_s}::{fn_n}({sig_s}) noexcept {{"));
                    raw.indent += 1;
                    raw.line("(void)_pf;");
                    if part_id.is_some() {
                        raw.line("(void)_cur; (void)_nxt;");
                    }
                    raw.emit_gated_group_body(
                        &dom_c,
                        &sp_c,
                        &sp_c.groups[g_idx],
                        &caller_overrides,
                        false,
                        &avail_outs,
                    )?;
                    raw.indent -= 1;
                    raw.line("}");
                    raw.out
                } else {
                    raw.emit_outlined_gated_group(
                        &cn,
                        g_idx,
                        &dom_c,
                        &sp_c,
                        &sp_c.groups[g_idx],
                        part_id,
                    )?;
                    strip_leading_noinline_and_qualify(&raw.out, &cls_s)
                };
                let lines = code.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code,
                    lines,
                    affinity: None,
                })
            }));
            return Ok(());
        }

        let mut frame_base_overrides: HashMap<FlatSigId, String> = HashMap::new();
        let mut extra_param_fields: Vec<(String, String)> = Vec::new();
        if let Some((pfn, pf_map)) = parent_frame {
            extra_param_fields.push((format!("const {pfn}* _pf;"), "_f._pf = &_pf;".to_string()));
            for &sig in &grp.ext_params {
                if let Some(suffix) = pf_map.get(&sig) {
                    frame_base_overrides.insert(sig, format!("_f._pf->{suffix}"));
                }
            }
        } else {
            for &sig in &grp.ext_params {
                let pname = format!("_p_{}", sig.0);
                if let Some(&ua) = shared.unpacked_arrays.get(&sig) {
                    let ty = format!("const std::array<{}, {}>*", cpp_type(ua.elem_w), ua.count);
                    extra_param_fields.push((format!("{ty} {pname};"), format!("_f.{pname} = &{pname};")));
                    frame_base_overrides.insert(sig, format!("(*_f.{pname})"));
                } else {
                    let ty = cpp_type(flat.signal(sig).width);
                    extra_param_fields.push((format!("{ty} {pname};"), format!("_f.{pname} = {pname};")));
                    frame_base_overrides.insert(sig, format!("_f.{pname}"));
                }
            }
        }
        if root_sig.kind == SignalKind::Wire && root_sig.width == 1 {
            frame_base_overrides
                .entry(grp.root_en)
                .or_insert_with(|| "uint8_t(1)".to_string());
        }

        let mut stripped_guards: HashMap<CombNode, Vec<FlatSigId>> = HashMap::new();
        for &cnode in &grp.comb_nodes {
            if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cnode) {
                let sgs: Vec<FlatSigId> =
                    gs.iter().copied().filter(|&g| g != grp.root_en).collect();
                if !sgs.is_empty() {
                    stripped_guards.insert(cnode, sgs);
                }
            }
        }

        let scheduled =
            schedule_comb_nodes_by_guard(&grp.comb_nodes, &stripped_guards, &HashSet::new(), flat);
        let sched_items: Vec<FrameCombItem> = scheduled.into_iter().map(FrameCombItem::Node).collect();
        let ext_uses = collect_gated_external_reads_complete(
            shared,
            dom,
            steady_plan,
            grp,
            part_id,
            &avail_outs,
            &frame_base_overrides,
            parent_frame.is_none(),
        );
        let comb_plan = Arc::new(plan_comb_frame(
            shared,
            sched_items,
            &stripped_guards,
            Vec::new(),
            &ext_uses,
            &frame_base_overrides,
            &HashMap::new(),
            &[],
            false,
            &grp.internal_shadows,
            "_f",
        ));

        let frame_name = match part_id {
            Some(k) => format!("_Part{k}_G{g_idx}Frame"),
            None => format!("_G_{cname}_{g_idx}Frame"),
        };
        let uninit_fields: Vec<FrameFieldInit> = extra_param_fields
            .iter()
            .map(|(decl, _)| FrameFieldInit {
                cpp_decl: decl.clone(),
            })
            .chain(comb_plan.uninit_frame_fields.iter().cloned())
            .collect();
        let no_fields = uninit_fields.is_empty() && comb_plan.zero_frame_fields.is_empty();
        emit_frame_struct(
            priv_frames,
            &frame_name,
            &uninit_fields,
            &comb_plan.zero_frame_fields,
        );

        let tag = match part_id {
            Some(k) => format!("_p{k}_g{g_idx}"),
            None => format!("_g_{cname}_{g_idx}"),
        };
        let part_mode =
            part_id.map_or(PartitionEmitMode::None, |id| PartitionEmitMode::ParallelStep { part_id: id });
        emit_helper_comb_jobs(
            shared,
            cls,
            priv_decls,
            jobs,
            next_id,
            &comb_plan,
            frame_name.clone(),
            tag.clone(),
            part_mode,
            None,
            "_f",
            None,
        );

        let sub_em = CppEmitter::sub(shared, 0);
        let mut sub_part = CppEmitter::sub(shared, 0);
        if let Some(k) = part_id {
            sub_part.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
        }
        let mut c_k_written = HashSet::new();
        for &cnode in &grp.comb_nodes {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, flat, &mut ws);
            c_k_written.extend(ws);
        }
        let reg_dsts = Arc::new(
            if let Some(k) = part_id
                && let Some(pp) = shared.active_partition_plan
            {
                let part = &pp.partitions[k];
                part.private_regs
                    .iter()
                    .chain(part.boundary_regs.iter())
                    .map(|&r| (r, sub_part.reg_lvalue_expr(r)))
                    .collect()
            } else {
                sub_em.stateful_reg_member_map(dom)
            },
        );
        let mut avail_w = if part_id.is_some() {
            HashSet::new()
        } else {
            shared.cached_state_wire_set.clone()
        };
        avail_w.extend(c_k_written.iter().copied());
        for &sig in frame_base_overrides.keys() {
            if flat.signal(sig).kind == SignalKind::Wire {
                avail_w.insert(sig);
            }
        }
        let empty_set = HashSet::new();
        let c_k_outs: HashSet<FlatSigId> = c_k_written
            .iter()
            .copied()
            .filter(|&sig| flat.signal(sig).kind == SignalKind::PortOutput)
            .collect();
        let extra_state_outs: &HashSet<FlatSigId> = if part_id.is_none() {
            &shared.cached_state_output_set
        } else {
            &empty_set
        };
        let empty_regs = HashSet::new();
        let wire_defs_map = shared.wire_def_index.filter_safe_for_stmts(
            flat,
            &grp.seq_stmts,
            &empty_regs,
            &[
                &avail_w,
                &steady_plan.base_written_wires,
                &steady_plan.guard_plan.dead_sigs,
            ],
            &[
                &avail_outs,
                &steady_plan.base_written_outs,
                &c_k_outs,
                extra_state_outs,
            ],
            parent_frame.is_none().then_some(&frame_base_overrides),
        );
        let wire_defs = Arc::new(wire_defs_map);
        let avail_w_arc = Arc::new(avail_w);
        let seq_overrides = Arc::new({
            let mut m = comb_plan.read_overrides.clone();
            for &r in &grp.internal_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                m.insert(r, format!("_f._old_{rname}"));
            }
            m
        });
        let seq_plan = Arc::new(plan_seq_chunks(
            &sub_part,
            &grp.seq_stmts,
            &wire_defs,
            &avail_w_arc,
            &reg_dsts,
            &grp.initial_mutated,
            &grp.writable_unshadowed,
        ));
        let stmts_arc = Arc::new(grp.seq_stmts.clone());
        let writable_arc = Arc::new(grp.writable_unshadowed.clone());

        self.emit_seq_helper_jobs(
            priv_decls,
            jobs,
            next_id,
            &stmts_arc,
            &seq_plan,
            &wire_defs,
            &seq_overrides,
            &reg_dsts,
            &avail_w_arc,
            &writable_arc,
            &frame_name,
            &tag,
            part_mode,
            None,
            None,
        );

        let sid = *next_id;
        *next_id += 1;
        let cls_s = cls.clone();
        let fn_n = fn_name;
        let frm = frame_name;
        let param_assigns: Vec<String> = extra_param_fields.into_iter().map(|(_, init)| init).collect();
        let dom_c = Arc::clone(dom);
        let sp_c = Arc::clone(steady_plan);
        jobs.push(Box::new(move || {
            let grp_r = &sp_c.groups[g_idx];
            let mut sub = CppEmitter::sub(shared, 0);
            if let Some(k) = part_id {
                sub.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
            }
            sub.line(&format!("void {cls_s}::{fn_n}({sig_str}) noexcept {{"));
            sub.indent += 1;
            if part_id.is_some() {
                sub.line("(void)_cur; (void)_nxt;");
            }
            sub.line(&format!("{frm} _f;"));
            if no_fields {
                sub.line("(void)_f;");
            }
            for init in &param_assigns {
                sub.line(init);
            }
            for z in &comb_plan.zero_inits {
                sub.line(z);
            }
            emit_comb_driver_calls(&mut sub, &comb_plan, &tag, part_id.is_some(), "_f", "")?;

            let empty_ring = HashMap::new();
            let edge_scope = ReadScope::Member {
                overrides: &comb_plan.read_overrides,
                ring_elem_overrides: &empty_ring,
            };
            for &mi in &grp_r.memories {
                let ram = &flat.memories[mi];
                if ram.enable == Some(grp_r.root_en) {
                    sub.emit_memory_edge_updates(mi, ram, &edge_scope);
                } else {
                    sub.emit_memory_edge(mi, ram, &edge_scope);
                }
            }
            for &ii in &grp_r.island_indices {
                sub.emit_island_eval(&dom_c.fused_islands[ii], Some(grp_r.root_en), &edge_scope)?;
            }
            for &r in &grp_r.internal_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                let src = sub.reg_read_expr(r);
                sub.line(&format!("_f._old_{rname} = {src};"));
            }
            let seq_scope = ReadScope::Member {
                overrides: &seq_overrides,
                ring_elem_overrides: &empty_ring,
            };
            let sblk_pfx = format!("{tag}_sblk");
            if seq_plan.chunks.is_empty() {
                emit_seq_ops(
                    &mut sub,
                    &stmts_arc,
                    &seq_plan.inline_in_driver,
                    &wire_defs,
                    &seq_scope,
                    &reg_dsts,
                    &avail_w_arc,
                    &writable_arc,
                    &sblk_pfx,
                    part_id.is_some(),
                    "",
                )?;
            } else {
                for c_idx in 0..seq_plan.chunks.len() {
                    if part_id.is_some() {
                        sub.line(&format!("{tag}_seq_{c_idx}(_f, _cur, _nxt);"));
                    } else {
                        sub.line(&format!("{tag}_seq_{c_idx}(_f);"));
                    }
                }
            }
            for &ii in &grp_r.island_indices {
                sub.emit_island_commit(&dom_c.fused_islands[ii], Some(grp_r.root_en));
            }
            sub.indent -= 1;
            sub.line("}");
            sub.part_ctx = PartitionEmitMode::None;
            let lines = sub.out.lines().count();
            Ok(SplitMethod {
                stable_id: sid,
                code: sub.out,
                lines,
                affinity: None,
            })
        }));

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_steady_plan_method(
        &self,
        cname: &str,
        method_name: String,
        frame_name: String,
        tag: String,
        dom: &Arc<ClockDomainAnalysis>,
        steady_plan: &Arc<DomainSteadyPlan>,
        part_id: Option<usize>,
        has_post_comb: bool,
        trace_clock_name: Option<&str>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let cls = &shared.class_name;

        let submod_count = flat
            .submodule_insts
            .iter()
            .filter(|inst| inst.clock == Some(dom.clock))
            .count();
        let est_lines: usize = steady_plan
            .base_pre_nodes
            .iter()
            .map(|&n| est_comb_node_lines(n, flat))
            .sum::<usize>()
            + steady_plan
                .groups
                .iter()
                .filter(|g| !g.should_outline())
                .map(|g| {
                    g.comb_nodes
                        .iter()
                        .map(|&n| est_comb_node_lines(n, flat))
                        .sum::<usize>()
                        + g.seq_stmts.iter().map(est_stmt_lines).sum::<usize>()
                })
                .sum::<usize>()
            + steady_plan
                .base_seq_stmts
                .iter()
                .map(est_stmt_lines)
                .sum::<usize>()
            + submod_count
            + 16;

        let part_sig = if part_id.is_some() {
            "uint32_t _cur, uint32_t _nxt"
        } else {
            ""
        };
        if est_lines <= FRAME_METHOD_THRESHOLD_LINES {
            for (g_idx, grp) in steady_plan.groups.iter().enumerate() {
                if grp.should_outline() {
                    self.schedule_outlined_gated_group(
                        cname,
                        g_idx,
                        dom,
                        steady_plan,
                        part_id,
                        None,
                        priv_frames,
                        priv_decls,
                        jobs,
                        next_id,
                    )?;
                }
            }
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let mn = method_name;
            let trace_cn = trace_clock_name.map(ToString::to_string);
            let dom_c = Arc::clone(dom);
            let sp_c = Arc::clone(steady_plan);
            jobs.push(Box::new(move || {
                let pp_opt = part_id.and_then(|k| {
                    shared.active_partition_plan.map(|pp| {
                        let part = &pp.partitions[k];
                        PartitionSubset {
                            part,
                            assert_set: part.assertions.iter().copied().collect(),
                            mem_set: part.memories.iter().copied().collect(),
                            island_set: part.islands.iter().copied().collect(),
                        }
                    })
                });
                let mut sub = CppEmitter::sub(shared, 0);
                if let Some(k) = part_id {
                    sub.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
                }
                sub.line(&format!("void {cls_s}::{mn}({part_sig}) noexcept {{"));
                sub.indent += 1;
                if let Some(ref sub_s) = pp_opt
                    && let Some(pp) = shared.active_partition_plan
                    && !pp.partitions.is_empty()
                {
                    let k = sub_s.part.id;
                    sub.line("(void)_cur; (void)_nxt;");
                    if !sub_s.part.assertions.is_empty() {
                        sub.line(&format!("part_{k}_.assert_fail = nullptr;"));
                        sub.line(&format!("part_{k}_.assert_idx = ~0u;"));
                    }
                }
                sub.emit_steady_plan_body(&dom_c, &sp_c, pp_opt.as_ref())?;
                if let Some(ref sub_s) = pp_opt
                    && !sub_s.part.owned_outputs.is_empty()
                {
                    let k = sub_s.part.id;
                    sub.part_ctx = PartitionEmitMode::ParallelPostOut { part_id: k };
                    sub.line("{");
                    sub.indent += 1;
                    sub.emit_comb_nodes_into_outputs(&sub_s.part.owned_output_comb_nodes, false)?;
                    sub.indent -= 1;
                    sub.line("}");
                }
                sub.part_ctx = PartitionEmitMode::None;
                if has_post_comb {
                    sub.emit_call_post_state_comb();
                }
                if let Some(ref cn) = trace_cn {
                    sub.line(&format!(
                        "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cn}\", false);"
                    ));
                }
                sub.indent -= 1;
                sub.line("}");
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: part_id.map(|k| format!("part_{k}_hot")),
                })
            }));
            return Ok(());
        }

        let hot_aff = part_id.map(|k| format!("part_{k}_hot"));
        let sub_em = CppEmitter::sub(shared, 0);
        let mut sub_part = CppEmitter::sub(shared, 0);
        if let Some(k) = part_id {
            sub_part.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
        }
        let assert_set: Option<HashSet<usize>> = part_id.and_then(|k| {
            shared
                .active_partition_plan
                .map(|pp| pp.partitions[k].assertions.iter().copied().collect())
        });

        let mut base_avail_wires = if part_id.is_some() {
            HashSet::new()
        } else {
            shared.cached_state_wire_set.clone()
        };
        let mut base_avail_outputs = if part_id.is_some() {
            HashSet::new()
        } else {
            shared.cached_state_output_set.clone()
        };
        base_avail_wires.extend(steady_plan.base_written_wires.iter().copied());
        base_avail_outputs.extend(steady_plan.base_written_outs.iter().copied());
        let empty_regs = HashSet::new();
        let base_wire_defs = Arc::new(shared.wire_def_index.filter_safe_for_stmts(
            flat,
            &steady_plan.base_seq_stmts,
            &empty_regs,
            &[&base_avail_wires, &steady_plan.guard_plan.dead_sigs],
            &[&base_avail_outputs],
            None,
        ));
        let base_avail_w_arc = Arc::new(base_avail_wires);
        let base_avail_out_arc = Arc::new(base_avail_outputs);

        let mut early_needed_sigs: HashSet<FlatSigId> = HashSet::new();
        sub_em.collect_assertion_reads_for_subset(
            dom,
            false,
            assert_set.as_ref(),
            &steady_plan.assertion_plan,
            &mut early_needed_sigs,
        );
        for grp in &steady_plan.groups {
            early_needed_sigs.insert(grp.root_en);
            early_needed_sigs.extend(grp.ext_params.iter().copied());
            early_needed_sigs.extend(grp.wire_defs_sigs.iter().copied());
            if !grp.should_outline() {
                for &cn in &grp.comb_nodes {
                    let mut rs = HashSet::new();
                    collect_comb_node_read_sigs(cn, flat, &mut rs);
                    early_needed_sigs.extend(rs);
                    if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cn) {
                        early_needed_sigs.extend(gs.iter().copied());
                    }
                }
                let mut sw = HashSet::new();
                let mut sr = HashSet::new();
                collect_stmt_sig_io(&grp.seq_stmts, &mut sw, &mut sr);
                early_needed_sigs.extend(sr);
                for &mi in &grp.memories {
                    let ram = &flat.memories[mi];
                    early_needed_sigs.extend([ram.raddr, ram.waddr, ram.wdata, ram.wmask]);
                    if let Some(en) = ram.enable {
                        early_needed_sigs.insert(en);
                    }
                    if let Some(en) = ram.read_enable {
                        early_needed_sigs.insert(en);
                    }
                }
                for &ii in &grp.island_indices {
                    let isl = &dom.fused_islands[ii];
                    early_needed_sigs.extend(isl.input_signals.iter().copied());
                    if let Some(ref gate) = isl.gate {
                        collect_expr_sigs(gate, &mut early_needed_sigs);
                    }
                }
            }
        }

        let reg_dsts = Arc::new(
            if let Some(k) = part_id
                && let Some(pp) = shared.active_partition_plan
            {
                let part = &pp.partitions[k];
                part.private_regs
                    .iter()
                    .chain(part.boundary_regs.iter())
                    .map(|&r| (r, sub_part.reg_lvalue_expr(r)))
                    .collect()
            } else {
                sub_em.stateful_reg_member_map(dom)
            },
        );
        let mut base_seq_reads = HashSet::new();
        collect_seq_external_reads_complete(
            shared,
            &steady_plan.base_seq_stmts,
            &base_wire_defs,
            &base_avail_w_arc,
            &reg_dsts,
            &steady_plan.base_initial_mutated,
            &steady_plan.base_writable_unshadowed,
            &mut base_seq_reads,
        );
        let mut base_post_reads = base_seq_reads.clone();
        for &mi in &steady_plan.base_memories {
            let ram = &flat.memories[mi];
            if ram.clock == dom.clock {
                if let Some(en) = ram.enable {
                    base_post_reads.insert(en);
                }
                base_post_reads.extend([ram.waddr, ram.wdata, ram.wmask]);
            }
            if ram.synchronous && ram.read_clock == dom.clock {
                if let Some(en) = ram.read_enable {
                    base_post_reads.insert(en);
                }
                base_post_reads.insert(ram.raddr);
            }
        }
        for &ii in &steady_plan.base_island_indices {
            let isl = &dom.fused_islands[ii];
            base_post_reads.extend(isl.input_signals.iter().copied());
            if let Some(ref gate) = isl.gate {
                collect_expr_sigs(gate, &mut base_post_reads);
            }
        }
        if part_id.is_none() {
            for inst in &flat.submodule_insts {
                if inst.clock == Some(dom.clock) {
                    base_post_reads.extend(inst.edge_input_sigs.iter().copied());
                    if !inst.reset_matches_parent_primary
                        && let Some(rsig) = inst.reset_sig
                    {
                        base_post_reads.insert(rsig);
                    }
                }
            }
        }

        let (early_nodes, late_nodes) = split_early_late_base_pre_nodes(
            flat,
            dom,
            steady_plan,
            &early_needed_sigs,
            &shared.cached_state_wire_set,
        );
        let mut early_external_uses = early_needed_sigs;
        early_external_uses.extend(base_post_reads.iter().copied());
        for &cnode in &late_nodes {
            collect_comb_node_read_sigs(cnode, flat, &mut early_external_uses);
            if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cnode) {
                early_external_uses.extend(gs.iter().copied());
            }
        }

        let scheduled = schedule_comb_nodes_by_guard(
            &early_nodes,
            &steady_plan.guard_plan.node_guards,
            &HashSet::new(),
            flat,
        );
        let sched_items: Vec<FrameCombItem> = scheduled.into_iter().map(FrameCombItem::Node).collect();
        let mut all_shadows = steady_plan.cross_shadows.clone();
        for &s in &steady_plan.base_shadows {
            if !all_shadows.contains(&s) {
                all_shadows.push(s);
            }
        }
        let comb_plan = Arc::new(plan_comb_frame(
            shared,
            sched_items,
            &steady_plan.guard_plan.node_guards,
            Vec::new(),
            &early_external_uses,
            &HashMap::new(),
            &HashMap::new(),
            &[],
            false,
            &all_shadows,
            "_f",
        ));

        emit_frame_struct(
            priv_frames,
            &frame_name,
            &comb_plan.uninit_frame_fields,
            &comb_plan.zero_frame_fields,
        );
        let mut early_frame_overrides: HashMap<FlatSigId, String> = HashMap::new();
        for (&sig, expr) in &comb_plan.read_overrides {
            if comb_plan.frame_wires.contains(&sig) {
                early_frame_overrides.insert(sig, expr.clone());
            }
        }
        let mut parent_field_map: HashMap<FlatSigId, String> = HashMap::new();
        for (&sig, expr) in &early_frame_overrides {
            if let Some(suffix) = expr.strip_prefix("_f.") {
                parent_field_map.insert(sig, suffix.to_string());
            }
        }
        for &r in &steady_plan.cross_shadows {
            let rname = &shared.sig_names[r.0 as usize];
            parent_field_map.insert(r, format!("_old_{rname}"));
        }
        for (g_idx, grp) in steady_plan.groups.iter().enumerate() {
            if grp.should_outline() {
                self.schedule_outlined_gated_group(
                    cname,
                    g_idx,
                    dom,
                    steady_plan,
                    part_id,
                    Some((frame_name.as_str(), &parent_field_map)),
                    priv_frames,
                    priv_decls,
                    jobs,
                    next_id,
                )?;
            }
        }
        let part_mode =
            part_id.map_or(PartitionEmitMode::None, |id| PartitionEmitMode::ParallelStep { part_id: id });
        emit_helper_comb_jobs(
            shared,
            cls,
            priv_decls,
            jobs,
            next_id,
            &comb_plan,
            frame_name.clone(),
            tag.clone(),
            part_mode,
            hot_aff.clone(),
            "_f",
            None,
        );

        let has_domain_asserts = flat.assertions.iter().enumerate().any(|(ai, check)| {
            check.clock == dom.clock && assert_set.as_ref().is_none_or(|s| s.contains(&ai))
        });
        if has_domain_asserts {
            let assert_fn = format!("{tag}_asserts");
            if part_id.is_some() {
                priv_decls.line(&format!(
                    "void {assert_fn}(const {frame_name}& _f, uint32_t _cur, uint32_t _nxt) noexcept;"
                ));
            } else {
                priv_decls.line(&format!("bool {assert_fn}(const {frame_name}& _f) noexcept;"));
            }
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let frm = frame_name.clone();
            let afn = assert_fn;
            let dom_c = Arc::clone(dom);
            let sp_c = Arc::clone(steady_plan);
            let cp_c = Arc::clone(&comb_plan);
            let assert_set_c = assert_set;
            let aff_c = hot_aff.clone();
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                if let Some(k) = part_id {
                    sub.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
                    sub.line(&format!(
                        "void {cls_s}::{afn}(const {frm}& _f, uint32_t _cur, uint32_t _nxt) noexcept {{"
                    ));
                    sub.indent += 1;
                    sub.line("(void)_f; (void)_cur; (void)_nxt;");
                } else {
                    sub.assert_return_bool = true;
                    sub.line(&format!(
                        "bool {cls_s}::{afn}(const {frm}& _f) noexcept {{"
                    ));
                    sub.indent += 1;
                    sub.line("(void)_f;");
                }
                let empty_ring = HashMap::new();
                let ascope = ReadScope::Member {
                    overrides: &cp_c.read_overrides,
                    ring_elem_overrides: &empty_ring,
                };
                sub.emit_assertions_only_subset(
                    &dom_c,
                    false,
                    assert_set_c.as_ref(),
                    &sp_c.assertion_plan,
                    &ascope,
                );
                if part_id.is_none() {
                    sub.line("return false;");
                }
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: aff_c,
                })
            }));
        }

        let seq_plan = Arc::new(plan_seq_chunks(
            &sub_part,
            &steady_plan.base_seq_stmts,
            &base_wire_defs,
            &base_avail_w_arc,
            &reg_dsts,
            &steady_plan.base_initial_mutated,
            &steady_plan.base_writable_unshadowed,
        ));
        let seq_is_purely_inline = seq_plan.chunks.is_empty()
            && seq_plan
                .inline_in_driver
                .iter()
                .all(|op| matches!(op, SeqChunkOp::Range { .. }));
        let late_est_lines: usize = late_nodes
            .iter()
            .map(|&n| est_comb_node_lines(n, flat))
            .sum::<usize>()
            + 8;
        let late_written_set: HashSet<FlatSigId> = if late_nodes.is_empty() {
            HashSet::new()
        } else {
            let mut ws = Vec::new();
            for &cnode in &late_nodes {
                collect_comb_node_written_sigs(cnode, flat, &mut ws);
            }
            ws.into_iter().collect()
        };
        let late_reads_from_seq =
            !seq_is_purely_inline && base_seq_reads.iter().any(|s| late_written_set.contains(s));
        let late_sched = if late_nodes.is_empty() {
            Vec::new()
        } else {
            schedule_comb_nodes_by_guard(
                &late_nodes,
                &steady_plan.guard_plan.node_guards,
                &HashSet::new(),
                flat,
            )
        };
        let late_has_outlined_guard = {
            let mut pos = 0usize;
            let mut found = false;
            while pos < late_sched.len() {
                let g0 = steady_plan
                    .guard_plan
                    .node_guards
                    .get(&late_sched[pos])
                    .and_then(|gs| gs.first().copied());
                if let Some(root_g) = g0 {
                    let mut span_lines = 0usize;
                    while pos < late_sched.len()
                        && steady_plan
                            .guard_plan
                            .node_guards
                            .get(&late_sched[pos])
                            .and_then(|gs| gs.first().copied())
                            == Some(root_g)
                    {
                        span_lines += est_comb_node_lines(late_sched[pos], flat);
                        pos += 1;
                    }
                    if span_lines >= OUTLINE_COMB_GUARD_LINES {
                        found = true;
                        break;
                    }
                } else {
                    pos += 1;
                }
            }
            found
        };
        let need_late_frame = !late_nodes.is_empty()
            && (late_est_lines > FRAME_METHOD_THRESHOLD_LINES
                || late_reads_from_seq
                || late_has_outlined_guard);

        let mut late_base_overrides = early_frame_overrides.clone();
        for &r in &steady_plan.cross_shadows {
            let rname = &shared.sig_names[r.0 as usize];
            late_base_overrides.insert(r, format!("_f._old_{rname}"));
        }
        let late_frame_name = format!("{frame_name}Late");
        let late_tag = format!("{tag}_l");
        let mut late_frame_overrides: HashMap<FlatSigId, String> = HashMap::new();
        let late_comb_plan: Option<Arc<CombFramePlan>> = if need_late_frame {
            let late_items: Vec<FrameCombItem> =
                late_sched.into_iter().map(FrameCombItem::Node).collect();
            let lplan = Arc::new(plan_comb_frame(
                shared,
                late_items,
                &steady_plan.guard_plan.node_guards,
                Vec::new(),
                &base_post_reads,
                &late_base_overrides,
                &HashMap::new(),
                &[],
                false,
                &[],
                "_lf",
            ));
            emit_frame_struct(
                priv_frames,
                &late_frame_name,
                &lplan.uninit_frame_fields,
                &lplan.zero_frame_fields,
            );
            emit_helper_comb_jobs(
                shared,
                cls,
                priv_decls,
                jobs,
                next_id,
                &lplan,
                late_frame_name.clone(),
                late_tag.clone(),
                part_mode,
                hot_aff.clone(),
                "_lf",
                Some((frame_name.as_str(), "_f")),
            );
            for (&sig, expr) in &lplan.read_overrides {
                if lplan.frame_wires.contains(&sig) {
                    late_frame_overrides.insert(sig, expr.clone());
                }
            }
            Some(lplan)
        } else {
            None
        };

        let seq_overrides = Arc::new({
            let mut m = early_frame_overrides;
            for &r in &all_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                m.insert(r, format!("_f._old_{rname}"));
            }
            for (&sig, expr) in &late_frame_overrides {
                m.insert(sig, expr.clone());
            }
            m
        });
        let stmts_arc = Arc::new(steady_plan.base_seq_stmts.clone());
        let base_writable_arc = Arc::new(steady_plan.base_writable_unshadowed.clone());

        self.emit_seq_helper_jobs(
            priv_decls,
            jobs,
            next_id,
            &stmts_arc,
            &seq_plan,
            &base_wire_defs,
            &seq_overrides,
            &reg_dsts,
            &base_avail_w_arc,
            &base_writable_arc,
            &frame_name,
            &tag,
            part_mode,
            late_reads_from_seq.then_some((late_frame_name.as_str(), "_lf")),
            hot_aff.clone(),
        );

        let sid = *next_id;
        *next_id += 1;
        let cls_s = cls.clone();
        let mn = method_name;
        let frm = frame_name;
        let lfrm = late_frame_name;
        let ltag = late_tag;
        let cn = cname.to_string();
        let trace_cn = trace_clock_name.map(ToString::to_string);
        let dom_c = Arc::clone(dom);
        let sp_c = Arc::clone(steady_plan);
        let late_nodes_arc = Arc::new(late_nodes);
        let base_post_reads_arc = Arc::new(base_post_reads);
        let late_base_ov_arc = Arc::new(late_base_overrides);
        let late_frame_ov_arc = Arc::new(late_frame_overrides);
        jobs.push(Box::new(move || {
            let mut sub = CppEmitter::sub(shared, 0);
            if let Some(k) = part_id {
                sub.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
                sub.line(&format!("void {cls_s}::{mn}({part_sig}) noexcept {{"));
                sub.indent += 1;
                if let Some(pp) = shared.active_partition_plan
                    && !pp.partitions.is_empty()
                {
                    sub.line("(void)_cur; (void)_nxt;");
                    if !pp.partitions[k].assertions.is_empty() {
                        sub.line(&format!("part_{k}_.assert_fail = nullptr;"));
                        sub.line(&format!("part_{k}_.assert_idx = ~0u;"));
                    }
                }
            } else {
                sub.line(&format!("void {cls_s}::{mn}({part_sig}) noexcept {{"));
                sub.indent += 1;
            }
            sub.line(&format!("{frm} _f;"));
            if comb_plan.uninit_frame_fields.is_empty() && comb_plan.zero_frame_fields.is_empty() {
                sub.line("(void)_f;");
            }
            for z in &comb_plan.zero_inits {
                sub.line(z);
            }
            emit_comb_driver_calls(&mut sub, &comb_plan, &tag, part_id.is_some(), "_f", "")?;

            if has_domain_asserts {
                if part_id.is_some() {
                    sub.line(&format!("{tag}_asserts(_f, _cur, _nxt);"));
                } else {
                    sub.line(&format!(
                        "if (__builtin_expect({tag}_asserts(_f), 0)) return;"
                    ));
                }
            }

            let mut cross_overrides = comb_plan.read_overrides.clone();
            for &r in &sp_c.cross_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                let src = sub.reg_read_expr(r);
                sub.line(&format!("_f._old_{rname} = {src};"));
                cross_overrides.insert(r, format!("_f._old_{rname}"));
            }

            if let Some(k) = part_id
                && let Some(pp) = shared.active_partition_plan
            {
                let part = &pp.partitions[k];
                for &r in &part.boundary_regs {
                    if !pp.boundary_reg_uncond.get(&r).copied().unwrap_or(false) {
                        let rname = &shared.sig_names[r.0 as usize];
                        sub.line(&format!(
                            "boundary_[_nxt].p{k}.r_{rname} = boundary_[_cur].p{k}.r_{rname};"
                        ));
                    }
                }
                for &mi in &part.memories {
                    let ram = &flat.memories[mi];
                    if pp.boundary_sync_rams.contains(&mi)
                        && (ram.enable.is_some() || ram.read_enable.is_some())
                    {
                        sub.line(&format!(
                            "boundary_[_nxt].p{k}.ram_q_{mi} = boundary_[_cur].p{k}.ram_q_{mi};"
                        ));
                    }
                }
            }

            let empty_ring = HashMap::new();
            let caller_scope = ReadScope::Member {
                overrides: &cross_overrides,
                ring_elem_overrides: &empty_ring,
            };
            let cross_wire_set: HashSet<FlatSigId> = cross_overrides
                .keys()
                .copied()
                .filter(|&sig| flat.signal(sig).kind == SignalKind::Wire)
                .collect();
            for (g_idx, grp) in sp_c.groups.iter().enumerate() {
                let en_s = sub.read_sig(grp.root_en, &caller_scope);
                if grp.should_outline() {
                    let g_fn = match part_id {
                        Some(k) => format!("step_part_{k}_gated_{g_idx}"),
                        None => format!("step_gated_{cn}_{g_idx}"),
                    };
                    if part_id.is_some() {
                        sub.line(&format!("if (({en_s}) != 0) {g_fn}(_f, _cur, _nxt);"));
                    } else {
                        sub.line(&format!("if (({en_s}) != 0) {g_fn}(_f);"));
                    }
                } else {
                    sub.line(&format!("if (({en_s}) != 0) {{"));
                    sub.indent += 1;
                    sub.emit_gated_group_body_with_override_wires(
                        &dom_c,
                        &sp_c,
                        grp,
                        &cross_overrides,
                        false,
                        &base_avail_out_arc,
                        Some(&cross_wire_set),
                    )?;
                    sub.indent -= 1;
                    sub.line("}");
                }
            }

            if let Some(k) = part_id
                && let Some(pp) = shared.active_partition_plan
            {
                let part = &pp.partitions[k];
                let base_isl_set: HashSet<usize> =
                    sp_c.base_island_indices.iter().copied().collect();
                for &ii in &part.islands {
                    if !base_isl_set.contains(&ii) {
                        let id = dom_c.fused_islands[ii].id;
                        if pp.boundary_islands.contains(&id) {
                            let ring_expr = sub.pipe_ring_expr(id);
                            let head_expr = sub.pipe_head_expr(id);
                            sub.line(&format!(
                                "boundary_[_nxt].p{k}.pipe_out_{id} = {ring_expr}[{head_expr}];"
                            ));
                        }
                    }
                }
            }

            let mut late_local_wires: HashMap<FlatSigId, String> = HashMap::new();
            if let Some(ref lplan) = late_comb_plan {
                sub.line(&format!("{lfrm} _lf;"));
                if lplan.uninit_frame_fields.is_empty() && lplan.zero_frame_fields.is_empty() {
                    sub.line("(void)_lf;");
                }
                for z in &lplan.zero_inits {
                    sub.line(z);
                }
                emit_comb_driver_calls(
                    &mut sub,
                    lplan,
                    &ltag,
                    part_id.is_some(),
                    "_lf",
                    ", _f",
                )?;
            } else if !late_nodes_arc.is_empty() {
                let mut late_dst_map: HashMap<FlatSigId, String> = HashMap::new();
                sub.emit_clustered_comb_nodes(
                    &late_nodes_arc,
                    &sp_c.guard_plan.node_guards,
                    &base_post_reads_arc,
                    &late_base_ov_arc,
                    &mut late_dst_map,
                    &mut late_local_wires,
                )?;
            }

            let mut base_edge_overrides = (*late_base_ov_arc).clone();
            for (&sig, expr) in late_frame_ov_arc.iter() {
                base_edge_overrides.insert(sig, expr.clone());
            }
            for (&sig, expr) in &late_local_wires {
                base_edge_overrides.insert(sig, expr.clone());
            }
            let base_edge_scope = ReadScope::Member {
                overrides: &base_edge_overrides,
                ring_elem_overrides: &empty_ring,
            };
            for &mi in &sp_c.base_memories {
                sub.emit_memory_edge_for_clock(mi, &flat.memories[mi], dom_c.clock, &base_edge_scope);
            }
            for &ii in &sp_c.base_island_indices {
                sub.emit_island_eval(&dom_c.fused_islands[ii], None, &base_edge_scope)?;
            }
            if part_id.is_none() {
                sub.emit_submodule_edges_for_clock(dom_c.clock, false, &base_edge_scope)?;
            }

            for &r in &sp_c.base_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                let src = sub.reg_read_expr(r);
                sub.line(&format!("_f._old_{rname} = {src};"));
            }

            let mut driver_seq_overrides = (*seq_overrides).clone();
            for (&sig, expr) in &late_local_wires {
                driver_seq_overrides.insert(sig, expr.clone());
            }
            let base_seq_scope = ReadScope::Member {
                overrides: &driver_seq_overrides,
                ring_elem_overrides: &empty_ring,
            };
            let sblk_pfx = format!("{tag}_sblk");
            let seq_extra_arg = if late_reads_from_seq { ", _lf" } else { "" };
            if seq_plan.chunks.is_empty() {
                emit_seq_ops(
                    &mut sub,
                    &stmts_arc,
                    &seq_plan.inline_in_driver,
                    &base_wire_defs,
                    &base_seq_scope,
                    &reg_dsts,
                    &base_avail_w_arc,
                    &base_writable_arc,
                    &sblk_pfx,
                    part_id.is_some(),
                    seq_extra_arg,
                )?;
            } else {
                for c_idx in 0..seq_plan.chunks.len() {
                    if part_id.is_some() {
                        sub.line(&format!("{tag}_seq_{c_idx}(_f{seq_extra_arg}, _cur, _nxt);"));
                    } else {
                        sub.line(&format!("{tag}_seq_{c_idx}(_f{seq_extra_arg});"));
                    }
                }
            }

            for &ii in &sp_c.base_island_indices {
                sub.emit_island_commit(&dom_c.fused_islands[ii], None);
            }

            if let Some(k) = part_id
                && let Some(pp) = shared.active_partition_plan
                && !pp.partitions[k].owned_outputs.is_empty()
            {
                sub.part_ctx = PartitionEmitMode::ParallelPostOut { part_id: k };
                sub.line("{");
                sub.indent += 1;
                sub.emit_comb_nodes_into_outputs(&pp.partitions[k].owned_output_comb_nodes, false)?;
                sub.indent -= 1;
                sub.line("}");
            }
            sub.part_ctx = PartitionEmitMode::None;
            if has_post_comb {
                sub.emit_call_post_state_comb();
            }
            if let Some(ref cn) = trace_cn {
                sub.line(&format!(
                    "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cn}\", false);"
                ));
            }
            sub.indent -= 1;
            sub.line("}");
            let lines = sub.out.lines().count();
            Ok(SplitMethod {
                stable_id: sid,
                code: sub.out,
                lines,
                affinity: hot_aff,
            })
        }));

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_domain_step_method(
        &self,
        cname: &str,
        method_name: String,
        frame_name: String,
        tag: String,
        dom: &Arc<ClockDomainAnalysis>,
        reset_active: bool,
        serial_part_ctx: bool,
        trace_clock_name: Option<&str>,
        priv_frames: &mut CppEmitter<'a>,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
    ) -> Result<(), SimError> {
        let shared = self.shared;
        let flat = shared.flat;
        let cls = &shared.class_name;
        let prep_em = CppEmitter::sub(shared, 0);
        let (
            pre_nodes,
            available_wires,
            _available_outputs,
            opt_reset_seq,
            opt_unreset_seq,
            unconditional_reads,
            extra_guarded_reads,
            guard_plan_val,
            wire_defs_val,
            effective_shadows,
            assertion_plan_val,
        ) = prep_em.prepare_domain_step_plan(dom, reset_active);

        let submod_count = flat
            .submodule_insts
            .iter()
            .filter(|inst| inst.clock == Some(dom.clock))
            .count();
        let est_lines: usize = pre_nodes
            .iter()
            .map(|&n| est_comb_node_lines(n, flat))
            .sum::<usize>()
            + opt_reset_seq.iter().map(est_stmt_lines).sum::<usize>()
            + opt_unreset_seq.iter().map(est_stmt_lines).sum::<usize>()
            + dom.stateful_reset_stmts.iter().map(est_stmt_lines).sum::<usize>()
            + submod_count
            + 16;

        if est_lines <= FRAME_METHOD_THRESHOLD_LINES {
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let mn = method_name;
            let trace_cn = trace_clock_name.map(ToString::to_string);
            let dom_c = Arc::clone(dom);
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                if serial_part_ctx {
                    sub.part_ctx = PartitionEmitMode::Serial;
                }
                sub.line(&format!("void {cls_s}::{mn}() noexcept {{"));
                sub.indent += 1;
                sub.emit_domain_step_body(&dom_c, reset_active)?;
                if serial_part_ctx && !reset_active {
                    sub.line("eval_comb();");
                } else {
                    sub.emit_call_post_state_comb();
                }
                if let Some(ref cn) = trace_cn {
                    let rst_b = if reset_active { "true" } else { "false" };
                    sub.line(&format!(
                        "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cn}\", {rst_b});"
                    ));
                }
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
            return Ok(());
        }

        let guard_plan = Arc::new(guard_plan_val);
        let wire_defs = Arc::new(wire_defs_val);
        let avail_w_arc = Arc::new(available_wires);
        let assertion_plan = Arc::new(assertion_plan_val);
        let opt_reset_arc = Arc::new(opt_reset_seq);
        let opt_unreset_arc = Arc::new(opt_unreset_seq);

        let live_nodes: Vec<CombNode> = pre_nodes
            .iter()
            .copied()
            .filter(|cnode| {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(*cnode, flat, &mut ws);
                ws.is_empty() || !ws.iter().all(|s| guard_plan.dead_sigs.contains(s))
            })
            .collect();

        let mut seq_external_uses = unconditional_reads;
        for (s, _) in &extra_guarded_reads {
            seq_external_uses.insert(*s);
        }
        prep_em.collect_assertion_reads_for_dom(dom, reset_active, &assertion_plan, &mut seq_external_uses);
        let mut ser_em = CppEmitter::sub(shared, 0);
        if serial_part_ctx {
            ser_em.part_ctx = PartitionEmitMode::Serial;
        }
        let reg_dsts = Arc::new(ser_em.stateful_reg_member_map(dom));
        let empty_regs = HashSet::new();
        collect_seq_external_reads_complete(
            shared,
            &opt_reset_arc,
            &wire_defs,
            &avail_w_arc,
            &reg_dsts,
            &empty_regs,
            &empty_regs,
            &mut seq_external_uses,
        );
        collect_seq_external_reads_complete(
            shared,
            &opt_unreset_arc,
            &wire_defs,
            &avail_w_arc,
            &reg_dsts,
            &empty_regs,
            &empty_regs,
            &mut seq_external_uses,
        );

        let scheduled =
            schedule_comb_nodes_by_guard(&live_nodes, &guard_plan.node_guards, &HashSet::new(), flat);
        let sched_items: Vec<FrameCombItem> = scheduled.into_iter().map(FrameCombItem::Node).collect();
        let comb_plan = Arc::new(plan_comb_frame(
            shared,
            sched_items,
            &guard_plan.node_guards,
            Vec::new(),
            &seq_external_uses,
            &HashMap::new(),
            &HashMap::new(),
            &[],
            false,
            &effective_shadows,
            "_f",
        ));

        let dom_step_part_mode = if serial_part_ctx {
            PartitionEmitMode::Serial
        } else {
            PartitionEmitMode::None
        };
        emit_frame_struct(
            priv_frames,
            &frame_name,
            &comb_plan.uninit_frame_fields,
            &comb_plan.zero_frame_fields,
        );
        emit_helper_comb_jobs(
            shared,
            cls,
            priv_decls,
            jobs,
            next_id,
            &comb_plan,
            frame_name.clone(),
            tag.clone(),
            dom_step_part_mode,
            None,
            "_f",
            None,
        );

        let has_dom_asserts = flat
            .assertions
            .iter()
            .any(|a| a.clock == dom.clock && !(reset_active && a.disabled_on_reset));
        if has_dom_asserts {
            let assert_fn = format!("{tag}_asserts");
            priv_decls.line(&format!("bool {assert_fn}(const {frame_name}& _f) noexcept;"));
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let frm = frame_name.clone();
            let afn = assert_fn;
            let dom_c = Arc::clone(dom);
            let ap_c = Arc::clone(&assertion_plan);
            let cp_c = Arc::clone(&comb_plan);
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                if serial_part_ctx {
                    sub.part_ctx = PartitionEmitMode::Serial;
                }
                sub.assert_return_bool = true;
                sub.line(&format!("bool {cls_s}::{afn}(const {frm}& _f) noexcept {{"));
                sub.indent += 1;
                sub.line("(void)_f;");
                let empty_ring = HashMap::new();
                let ascope = ReadScope::Member {
                    overrides: &cp_c.read_overrides,
                    ring_elem_overrides: &empty_ring,
                };
                sub.emit_assertions_only(&dom_c, reset_active, &ap_c, &ascope);
                sub.line("return false;");
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: None,
                })
            }));
        }

        let seq_overrides = Arc::new({
            let mut m = comb_plan.read_overrides.clone();
            for &r in &effective_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                m.insert(r, format!("_f._old_{rname}"));
            }
            m
        });
        let empty_wdefs = Arc::new(WireDefs::default());
        let empty_wset = Arc::new(HashSet::new());
        let all_reg_dsts = Arc::new(ser_em.all_reg_member_map());
        let reset_const_stmts_arc = Arc::new(dom.stateful_reset_stmts.clone());

        let rst_const_plan = reset_active.then(|| {
            Arc::new(plan_seq_chunks(
                &ser_em,
                &reset_const_stmts_arc,
                &empty_wdefs,
                &empty_wset,
                &reg_dsts,
                &empty_wset,
                &empty_wset,
            ))
        });
        if let Some(ref p) = rst_const_plan {
            self.emit_seq_helper_jobs(
                priv_decls,
                jobs,
                next_id,
                &reset_const_stmts_arc,
                p,
                &empty_wdefs,
                &seq_overrides,
                &reg_dsts,
                &empty_wset,
                &empty_wset,
                &frame_name,
                &format!("{tag}_rc"),
                dom_step_part_mode,
                None,
                None,
            );
        }

        let opt_rst_plan = (!reset_active).then(|| {
            Arc::new(plan_seq_chunks(
                &ser_em,
                &opt_reset_arc,
                &wire_defs,
                &avail_w_arc,
                &reg_dsts,
                &empty_wset,
                &empty_wset,
            ))
        });
        if let Some(ref p) = opt_rst_plan {
            self.emit_seq_helper_jobs(
                priv_decls,
                jobs,
                next_id,
                &opt_reset_arc,
                p,
                &wire_defs,
                &seq_overrides,
                &reg_dsts,
                &avail_w_arc,
                &empty_wset,
                &frame_name,
                &format!("{tag}_rs"),
                dom_step_part_mode,
                None,
                None,
            );
        }

        let opt_unrst_plan = Arc::new(plan_seq_chunks(
            &ser_em,
            &opt_unreset_arc,
            &wire_defs,
            &avail_w_arc,
            &reg_dsts,
            &empty_wset,
            &empty_wset,
        ));
        self.emit_seq_helper_jobs(
            priv_decls,
            jobs,
            next_id,
            &opt_unreset_arc,
            &opt_unrst_plan,
            &wire_defs,
            &seq_overrides,
            &reg_dsts,
            &avail_w_arc,
            &empty_wset,
            &frame_name,
            &format!("{tag}_ur"),
            dom_step_part_mode,
            None,
            None,
        );

        let sid = *next_id;
        *next_id += 1;
        let cls_s = cls.clone();
        let mn = method_name;
        let frm = frame_name;
        let trace_cn = trace_clock_name.map(ToString::to_string);
        let dom_c = Arc::clone(dom);
        let _ = cname;
        jobs.push(Box::new(move || {
            let mut sub = CppEmitter::sub(shared, 0);
            if serial_part_ctx {
                sub.part_ctx = PartitionEmitMode::Serial;
            }
            sub.line(&format!("void {cls_s}::{mn}() noexcept {{"));
            sub.indent += 1;
            sub.line(&format!("{frm} _f;"));
            if comb_plan.uninit_frame_fields.is_empty() && comb_plan.zero_frame_fields.is_empty() {
                sub.line("(void)_f;");
            }
            for z in &comb_plan.zero_inits {
                sub.line(z);
            }
            emit_comb_driver_calls(&mut sub, &comb_plan, &tag, false, "_f", "")?;

            if has_dom_asserts {
                sub.line(&format!(
                    "if (__builtin_expect({tag}_asserts(_f), 0)) return;"
                ));
            }
            let empty_ring = HashMap::new();
            let edge_scope = ReadScope::Member {
                overrides: &comb_plan.read_overrides,
                ring_elem_overrides: &empty_ring,
            };
            for (i, ram) in flat.memories.iter().enumerate() {
                if ram.active_on_clock(dom_c.clock) {
                    sub.emit_memory_edge_for_clock(i, ram, dom_c.clock, &edge_scope);
                }
            }
            sub.emit_submodule_edges_for_clock(dom_c.clock, reset_active, &edge_scope)?;
            let mut evaluated_islands = Vec::new();
            for isl in &dom_c.fused_islands {
                if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                    continue;
                }
                sub.emit_island_eval(isl, None, &edge_scope)?;
                evaluated_islands.push(isl);
            }
            for &r in &effective_shadows {
                let rname = &shared.sig_names[r.0 as usize];
                let src = sub.reg_read_expr(r);
                sub.line(&format!("_f._old_{rname} = {src};"));
            }

            let seq_scope = ReadScope::Member {
                overrides: &seq_overrides,
                ring_elem_overrides: &empty_ring,
            };
            if reset_active {
                if let Some(ref p) = rst_const_plan {
                    let empty = HashMap::new();
                    let const_scope = ReadScope::PureLocal { locals: &empty };
                    if p.chunks.is_empty() {
                        emit_seq_ops(
                            &mut sub,
                            &reset_const_stmts_arc,
                            &p.inline_in_driver,
                            &empty_wdefs,
                            &const_scope,
                            &reg_dsts,
                            &empty_wset,
                            &empty_wset,
                            &format!("{tag}_rc_sblk"),
                            false,
                            "",
                        )?;
                    } else {
                        for ci in 0..p.chunks.len() {
                            sub.line(&format!("{tag}_rc_seq_{ci}(_f);"));
                        }
                    }
                }
                if !dom_c.cascaded_async_reset_stmts.is_empty() {
                    let empty = HashMap::new();
                    let const_scope = ReadScope::PureLocal { locals: &empty };
                    sub.emit_seq_stmts(
                        &dom_c,
                        &dom_c.cascaded_async_reset_stmts,
                        &const_scope,
                        &all_reg_dsts,
                        false,
                    )?;
                }
            } else if let Some(ref p) = opt_rst_plan {
                if p.chunks.is_empty() {
                    emit_seq_ops(
                        &mut sub,
                        &opt_reset_arc,
                        &p.inline_in_driver,
                        &wire_defs,
                        &seq_scope,
                        &reg_dsts,
                        &avail_w_arc,
                        &empty_wset,
                        &format!("{tag}_rs_sblk"),
                        false,
                        "",
                    )?;
                } else {
                    for ci in 0..p.chunks.len() {
                        sub.line(&format!("{tag}_rs_seq_{ci}(_f);"));
                    }
                }
            }

            if opt_unrst_plan.chunks.is_empty() {
                emit_seq_ops(
                    &mut sub,
                    &opt_unreset_arc,
                    &opt_unrst_plan.inline_in_driver,
                    &wire_defs,
                    &seq_scope,
                    &reg_dsts,
                    &avail_w_arc,
                    &empty_wset,
                    &format!("{tag}_ur_sblk"),
                    false,
                    "",
                )?;
            } else {
                for ci in 0..opt_unrst_plan.chunks.len() {
                    sub.line(&format!("{tag}_ur_seq_{ci}(_f);"));
                }
            }

            for isl in &dom_c.fused_islands {
                if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                    sub.line(&format!("init_pipe_{}(true);", isl.id));
                } else if evaluated_islands.iter().any(|e| e.id == isl.id) {
                    sub.emit_island_commit(isl, None);
                }
            }
            if serial_part_ctx && !reset_active {
                sub.line("eval_comb();");
            } else {
                sub.emit_call_post_state_comb();
            }
            if let Some(ref cn) = trace_cn {
                let rst_b = if reset_active { "true" } else { "false" };
                sub.line(&format!(
                    "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cn}\", {rst_b});"
                ));
            }
            sub.indent -= 1;
            sub.line("}");
            sub.part_ctx = PartitionEmitMode::None;
            let lines = sub.out.lines().count();
            Ok(SplitMethod {
                stable_id: sid,
                code: sub.out,
                lines,
                affinity: None,
            })
        }));

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_seq_helper_jobs(
        &self,
        priv_decls: &mut CppEmitter<'a>,
        jobs: &mut Vec<Box<dyn FnOnce() -> Result<SplitMethod, SimError> + Send + Sync + 'a>>,
        next_id: &mut usize,
        stmts: &Arc<Vec<Stmt>>,
        seq_plan: &Arc<SeqChunkPlan>,
        wire_defs: &Arc<WireDefs<'a>>,
        seq_overrides: &Arc<HashMap<FlatSigId, String>>,
        reg_dsts: &Arc<HashMap<FlatSigId, String>>,
        in_scope_wires: &Arc<HashSet<FlatSigId>>,
        writable_unshadowed: &Arc<HashSet<FlatSigId>>,
        frame_name: &str,
        tag: &str,
        part_mode: PartitionEmitMode,
        extra_const_frame: Option<(&str, &str)>,
        seq_affinity: Option<String>,
    ) {
        let shared = self.shared;
        let cls = &shared.class_name;
        let has_cur_nxt = matches!(part_mode, PartitionEmitMode::ParallelStep { .. });
        let part_params = if has_cur_nxt {
            ", uint32_t _cur, uint32_t _nxt"
        } else {
            ""
        };
        let (extra_param, extra_arg, extra_var) = match extra_const_frame {
            Some((efrm, evar)) => (
                format!(", const {efrm}& {evar}"),
                format!(", {evar}"),
                Some(evar.to_string()),
            ),
            None => (String::new(), String::new(), None),
        };
        let sblk_pfx = format!("{tag}_sblk");

        for op in &seq_plan.ops {
            match op {
                SeqChunkOp::Range { .. } => {}
                SeqChunkOp::CallOutlined {
                    stmt_idx,
                    outlined_idx,
                    init_mutated,
                } => {
                    let fn_name = format!("{sblk_pfx}_{outlined_idx}");
                    priv_decls.line(&format!(
                        "[[gnu::noinline]] void {fn_name}(const {frame_name}& _f{extra_param}{part_params}) noexcept;"
                    ));
                    let sid = *next_id;
                    *next_id += 1;
                    let cls_s = cls.clone();
                    let frm = frame_name.to_string();
                    let eparam = extra_param.clone();
                    let evar_c = extra_var.clone();
                    let st_idx = *stmt_idx;
                    let stmts_c = Arc::clone(stmts);
                    let wd_c = Arc::clone(wire_defs);
                    let ov_c = Arc::clone(seq_overrides);
                    let rd_c = Arc::clone(reg_dsts);
                    let isw_c = Arc::clone(in_scope_wires);
                    let wr_c = Arc::clone(writable_unshadowed);
                    let init_m = init_mutated.clone();
                    jobs.push(Box::new(move || {
                        let Stmt::If { then_stmts, .. } = &stmts_c[st_idx] else {
                            unreachable!();
                        };
                        let mut sub = CppEmitter::sub(shared, 0);
                        sub.part_ctx = part_mode;
                        sub.line(&format!(
                            "void {cls_s}::{fn_name}(const {frm}& _f{eparam}{part_params}) noexcept {{"
                        ));
                        sub.indent += 1;
                        sub.line("(void)_f;");
                        if let Some(ref ev) = evar_c {
                            sub.line(&format!("(void){ev};"));
                        }
                        if has_cur_nxt {
                            sub.line("(void)_cur; (void)_nxt;");
                        }
                        let empty_ring = HashMap::new();
                        let seq_scope = ReadScope::Member {
                            overrides: &ov_c,
                            ring_elem_overrides: &empty_ring,
                        };
                        let mut tr = SeqMutTracker::new(&init_m, &wr_c);
                        sub.emit_stmts_with_seq_opt(
                            then_stmts,
                            &wd_c,
                            &seq_scope,
                            &rd_c,
                            &isw_c,
                            &mut tr,
                        )?;
                        sub.indent -= 1;
                        sub.line("}");
                        sub.part_ctx = PartitionEmitMode::None;
                        let lines = sub.out.lines().count();
                        Ok(SplitMethod {
                            stable_id: sid,
                            code: sub.out,
                            lines,
                            affinity: None,
                        })
                    }));
                }
                SeqChunkOp::CallOutlinedCase {
                    stmt_idx,
                    outlined_idx,
                    groups,
                    has_default,
                    init_mutated,
                } => {
                    for (g_idx, &(lo, hi)) in groups.iter().enumerate() {
                        let fn_name = format!("{sblk_pfx}_c{outlined_idx}_g{g_idx}");
                        priv_decls.line(&format!(
                            "[[gnu::noinline]] void {fn_name}(const {frame_name}& _f{extra_param}{part_params}, uint64_t _sc) noexcept;"
                        ));
                        let sid = *next_id;
                        *next_id += 1;
                        let cls_s = cls.clone();
                        let frm = frame_name.to_string();
                        let eparam = extra_param.clone();
                        let evar_c = extra_var.clone();
                        let st_idx = *stmt_idx;
                        let stmts_c = Arc::clone(stmts);
                        let wd_c = Arc::clone(wire_defs);
                        let ov_c = Arc::clone(seq_overrides);
                        let rd_c = Arc::clone(reg_dsts);
                        let isw_c = Arc::clone(in_scope_wires);
                        let wr_c = Arc::clone(writable_unshadowed);
                        let init_m = init_mutated.clone();
                        jobs.push(Box::new(move || {
                            let Stmt::Case { items, .. } = &stmts_c[st_idx] else {
                                unreachable!();
                            };
                            let mut sub = CppEmitter::sub(shared, 0);
                            sub.part_ctx = part_mode;
                            sub.line(&format!(
                                "void {cls_s}::{fn_name}(const {frm}& _f{eparam}{part_params}, uint64_t _sc) noexcept {{"
                            ));
                            sub.indent += 1;
                            sub.line("(void)_f;");
                            if let Some(ref ev) = evar_c {
                                sub.line(&format!("(void){ev};"));
                            }
                            if has_cur_nxt {
                                sub.line("(void)_cur; (void)_nxt;");
                            }
                            let empty_ring = HashMap::new();
                            let seq_scope = ReadScope::Member {
                                overrides: &ov_c,
                                ring_elem_overrides: &empty_ring,
                            };
                            let mut tr = SeqMutTracker::new(&init_m, &wr_c);
                            sub.line("switch (_sc) {");
                            sub.indent += 1;
                            for item in &items[lo..hi] {
                                for pat in &item.patterns {
                                    let v = pat.as_u64().unwrap();
                                    sub.line(&format!("case {v}ULL:"));
                                }
                                sub.line("{");
                                sub.indent += 1;
                                let acp = tr.checkpoint();
                                sub.emit_stmts_with_seq_opt(
                                    &item.stmts,
                                    &wd_c,
                                    &seq_scope,
                                    &rd_c,
                                    &isw_c,
                                    &mut tr,
                                )?;
                                tr.rollback_delta(acp);
                                sub.line("break;");
                                sub.indent -= 1;
                                sub.line("}");
                            }
                            sub.indent -= 1;
                            sub.line("}");
                            sub.indent -= 1;
                            sub.line("}");
                            sub.part_ctx = PartitionEmitMode::None;
                            let lines = sub.out.lines().count();
                            Ok(SplitMethod {
                                stable_id: sid,
                                code: sub.out,
                                lines,
                                affinity: None,
                            })
                        }));
                    }
                    if *has_default {
                        let fn_name = format!("{sblk_pfx}_c{outlined_idx}_def");
                        priv_decls.line(&format!(
                            "[[gnu::noinline]] void {fn_name}(const {frame_name}& _f{extra_param}{part_params}) noexcept;"
                        ));
                        let sid = *next_id;
                        *next_id += 1;
                        let cls_s = cls.clone();
                        let frm = frame_name.to_string();
                        let eparam = extra_param.clone();
                        let evar_c = extra_var.clone();
                        let st_idx = *stmt_idx;
                        let stmts_c = Arc::clone(stmts);
                        let wd_c = Arc::clone(wire_defs);
                        let ov_c = Arc::clone(seq_overrides);
                        let rd_c = Arc::clone(reg_dsts);
                        let isw_c = Arc::clone(in_scope_wires);
                        let wr_c = Arc::clone(writable_unshadowed);
                        let init_m = init_mutated.clone();
                        jobs.push(Box::new(move || {
                            let Stmt::Case { default, .. } = &stmts_c[st_idx] else {
                                unreachable!();
                            };
                            let mut sub = CppEmitter::sub(shared, 0);
                            sub.part_ctx = part_mode;
                            sub.line(&format!(
                                "void {cls_s}::{fn_name}(const {frm}& _f{eparam}{part_params}) noexcept {{"
                            ));
                            sub.indent += 1;
                            sub.line("(void)_f;");
                            if let Some(ref ev) = evar_c {
                                sub.line(&format!("(void){ev};"));
                            }
                            if has_cur_nxt {
                                sub.line("(void)_cur; (void)_nxt;");
                            }
                            let empty_ring = HashMap::new();
                            let seq_scope = ReadScope::Member {
                                overrides: &ov_c,
                                ring_elem_overrides: &empty_ring,
                            };
                            let mut tr = SeqMutTracker::new(&init_m, &wr_c);
                            sub.emit_stmts_with_seq_opt(
                                default,
                                &wd_c,
                                &seq_scope,
                                &rd_c,
                                &isw_c,
                                &mut tr,
                            )?;
                            sub.indent -= 1;
                            sub.line("}");
                            sub.part_ctx = PartitionEmitMode::None;
                            let lines = sub.out.lines().count();
                            Ok(SplitMethod {
                                stable_id: sid,
                                code: sub.out,
                                lines,
                                affinity: None,
                            })
                        }));
                    }
                }
            }
        }

        for (c_idx, chunk_ops) in seq_plan.chunks.iter().enumerate() {
            let fn_name = format!("{tag}_seq_{c_idx}");
            priv_decls.line(&format!(
                "void {fn_name}(const {frame_name}& _f{extra_param}{part_params}) noexcept;"
            ));
            let sid = *next_id;
            *next_id += 1;
            let cls_s = cls.clone();
            let frm = frame_name.to_string();
            let eparam = extra_param.clone();
            let earg = extra_arg.clone();
            let evar_c = extra_var.clone();
            let aff = seq_affinity.clone();
            let ops = chunk_ops.clone();
            let pfx = sblk_pfx.clone();
            let stmts_c = Arc::clone(stmts);
            let wd_c = Arc::clone(wire_defs);
            let ov_c = Arc::clone(seq_overrides);
            let rd_c = Arc::clone(reg_dsts);
            let isw_c = Arc::clone(in_scope_wires);
            let wr_c = Arc::clone(writable_unshadowed);
            jobs.push(Box::new(move || {
                let mut sub = CppEmitter::sub(shared, 0);
                sub.part_ctx = part_mode;
                sub.line(&format!(
                    "void {cls_s}::{fn_name}(const {frm}& _f{eparam}{part_params}) noexcept {{"
                ));
                sub.indent += 1;
                sub.line("(void)_f;");
                if let Some(ref ev) = evar_c {
                    sub.line(&format!("(void){ev};"));
                }
                if has_cur_nxt {
                    sub.line("(void)_cur; (void)_nxt;");
                }
                let empty_ring = HashMap::new();
                let seq_scope = ReadScope::Member {
                    overrides: &ov_c,
                    ring_elem_overrides: &empty_ring,
                };
                emit_seq_ops(
                    &mut sub,
                    &stmts_c,
                    &ops,
                    &wd_c,
                    &seq_scope,
                    &rd_c,
                    &isw_c,
                    &wr_c,
                    &pfx,
                    has_cur_nxt,
                    &earg,
                )?;
                sub.indent -= 1;
                sub.line("}");
                sub.part_ctx = PartitionEmitMode::None;
                let lines = sub.out.lines().count();
                Ok(SplitMethod {
                    stable_id: sid,
                    code: sub.out,
                    lines,
                    affinity: aff,
                })
            }));
        }
    }
}

fn emit_frame_struct(
    em: &mut CppEmitter<'_>,
    name: &str,
    uninit_fields: &[FrameFieldInit],
    zero_fields: &[FrameFieldInit],
) {
    em.line(&format!("struct {name} {{"));
    em.indent += 1;
    if uninit_fields.is_empty() && zero_fields.is_empty() {
        em.line("uint8_t _dummy;");
    } else {
        for f in uninit_fields {
            em.line(&f.cpp_decl);
        }
        if !zero_fields.is_empty() {
            em.line("struct _Z {");
            em.indent += 1;
            for f in zero_fields {
                em.line(&f.cpp_decl);
            }
            em.indent -= 1;
            em.line("} _z;");
        }
    }
    em.indent -= 1;
    em.line("};");
}

fn strip_leading_noinline_and_qualify(code: &str, cls: &str) -> String {
    let mut out = String::with_capacity(code.len() + 32);
    for line in code.lines() {
        let trimmed = line.trim_start();
        let line_no_attr = trimmed.strip_prefix("[[gnu::noinline]] ").unwrap_or(trimmed);
        if let Some(rest) = line_no_attr.strip_prefix("void ")
            && !line.starts_with("  ")
        {
            let _ = writeln!(out, "void {cls}::{rest}");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn qualify_member_definitions(code: &str, cls: &str) -> String {
    let mut out = String::with_capacity(code.len() + 64);
    for line in code.lines() {
        if !line.starts_with(' ')
            && let Some(rest) = line.strip_prefix("void ")
        {
            let _ = writeln!(out, "void {cls}::{rest}");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_method(id: usize, name: &str, lines: usize, affinity: Option<&str>) -> SplitMethod {
        let mut code = format!("void Sim::{name}() noexcept {{\n");
        for _ in 0..lines {
            code.push_str("  // body line padding\n");
        }
        code.push_str("}\n");
        SplitMethod {
            stable_id: id,
            code,
            lines,
            affinity: affinity.map(str::to_string),
        }
    }

    #[test]
    fn pack_methods_lpt_splits_oversized_affinity_and_preserves_balanced() {
        // Case 1: K=2 partitions against max_units=8 compiler workers.
        // Oversized part_{k}_hot clusters (> 1.5 * total_weight / max_units) should split
        // so all 8 translation units stay populated alongside cold un-affined helpers.
        let mut methods = Vec::new();
        let mut id = 0usize;
        for k in 0..2 {
            let aff = format!("part_{k}_hot");
            for chunk in 0..5 {
                methods.push(mk_method(id, &format!("p{k}_m{chunk}"), 200, Some(&aff)));
                id += 1;
            }
        }
        methods.push(mk_method(id, "cold_gblk_0", 20, None));
        id += 1;
        methods.push(mk_method(id, "cold_sblk_0", 20, None));

        let units = pack_methods_lpt(methods, 8, "sim.hpp", "Sim");
        assert_eq!(units.len(), 8, "expected all 8 TUs populated for K=2");
        for k in 0..2 {
            for chunk in 0..5 {
                let needle = format!("Sim::p{k}_m{chunk}()");
                assert!(
                    units.iter().any(|u| u.source.contains(&needle)),
                    "missing {needle} in packed units"
                );
            }
        }
        assert!(units.iter().any(|u| u.source.contains("Sim::cold_gblk_0()")));
        assert!(units.iter().any(|u| u.source.contains("Sim::cold_sblk_0()")));

        // Case 2: Balanced K=4 partitions against max_units=4 compiler workers.
        // Each part_{k}_hot cluster is exactly 25% (< 1.5 * 25% = 37.5%), so its hot
        // methods stay co-located in the same translation unit.
        let mut bal = Vec::new();
        let mut bid = 0usize;
        for k in 0..4 {
            let aff = format!("part_{k}_hot");
            for chunk in 0..3 {
                bal.push(mk_method(bid, &format!("bal_{k}_{chunk}"), 100, Some(&aff)));
                bid += 1;
            }
        }
        let bal_units = pack_methods_lpt(bal, 4, "sim.hpp", "Sim");
        assert_eq!(bal_units.len(), 4);
        for k in 0..4 {
            let unit_idx = bal_units
                .iter()
                .position(|u| u.source.contains(&format!("Sim::bal_{k}_0()")))
                .expect("bal_k_0 present");
            for chunk in 1..3 {
                assert!(
                    bal_units[unit_idx]
                        .source
                        .contains(&format!("Sim::bal_{k}_{chunk}()")),
                    "expected part_{k}_hot methods to share one TU"
                );
            }
        }
    }
}
