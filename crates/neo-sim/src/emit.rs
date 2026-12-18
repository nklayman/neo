//! C++20 simulator code generator exploiting Neo's clock domains and verified pipelines.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, Expr, HwType, IrResetKind, LValue, PortDir, SignalKind, Stmt, UnaryOp,
};

use crate::SimError;
use crate::analysis::{
    AnalyzedDesign, BatchStrategy, ClockDomainAnalysis, CombNode, IslandResetPolicy,
    PipelineIsland, collect_expr_sigs, collect_seq_shadow_needs, collect_stmt_sig_io,
    visit_expr_sigs, visit_stmt_sig_io,
};
use crate::fast_hash::{FastMap, FastSet};
use crate::array_opt::{UnpackedArrayInfo, find_unpacked_array_regs};
use crate::comb_opt::{
    CaseSinkPlan, CombIdxExpr, PreSeqGuardPlan, SchedItem, SparseCombLoop,
    collect_comb_idx_expr_sigs, collect_comb_node_read_sigs, collect_comb_node_written,
    collect_positive_guard_sigs, find_case_sinks, find_sparse_comb_loops, plan_pre_seq_guards,
    schedule_comb_nodes_by_guard, schedule_items_by_guard,
};
use crate::flatten::{ClockId, FlatClock, FlatDesign, FlatMemory, FlatPort, FlatSigId};
use crate::patterns::{
    CombSliceMuxUpdate, PriorityKind, find_guaranteed_onehot_signals, match_bitreverse,
    match_comb_slice_mux_update, match_decoded_slice_writes, match_highest_one,
    match_priority_encode, match_select_onehot, match_strided_select,
};
use crate::seq_opt::{
    IndexedAction, IndexedExpr, IndexedGuard, IndexedStmt, MultiPortOneHotMatrix, OrMaskTerm,
    SeqMutTracker, SigSetRef, WireDefIndex, WireDefs, action_safe_at_pos,
    collect_action_written_sigs, collect_bitor_cond_leaves_with_wires,
    collect_indexed_action_extra_shadows, collect_indexed_action_extra_shadows_scoped,
    collect_indexed_expr_sigs, collect_seq_emitted_reads, collect_seq_emitted_reads_filtered,
    collect_seq_emitted_reads_filtered_scoped, match_indexed_seq_run_scoped,
    match_multiport_onehot_matrix, optimize_seq_stmts, parse_indexed_expr, parse_indexed_guard,
    parse_or_mask_terms,
};
use crate::gpu::{self, GpuSimOptions, WarpTileLayout};
use crate::mt::{self, ClockIndependenceInfo};
use crate::partition::{self, DomainPartitionPlan};
use crate::trace;

/// Options controlling simulator C++20 code generation.
#[derive(Debug, Clone)]
pub struct SimOptions {
    /// Fuse pure feed-forward pipeline islands (depth >= 2) into collapsed
    /// stateless kernels + compact output ring buffers and time-parallel SIMD batch loops.
    /// Set to `false` to emit a cycle-by-cycle reference simulator for differential testing.
    pub fuse_pipelines: bool,
    /// Optional override for the generated C++ class name (defaults to `<TopName>Sim`).
    pub class_name: Option<String>,
    /// Emit zero-dependency `.neowave` (rich typed) and `.vcd` waveform tracing hooks
    /// (`open_neowave`, `open_vcd`, `read_traced_hex`, and state snapshots).
    /// Disabled by default so untraced simulation has zero overhead.
    pub enable_trace: bool,
    /// Target CPU thread count (`<= 1` emits single-threaded code with zero threading overhead;
    /// `>= 2` enables `WorkerPool`, parallel open-loop batching, multi-clock parallel stepping,
    /// `<Top>Swarm`, and RepCut intra-cycle partitioning when profitable).
    pub threads: usize,
    /// Bypass the predicted-speedup and replication gate for intra-cycle RepCut partitioning
    /// (used for differential testing on small designs).
    pub force_partition: bool,
    /// Number of Rust worker threads used during C++20 code generation (`0` = auto up to 16,
    /// `1` = single-threaded). Does not affect generated simulator runtime behavior.
    pub codegen_threads: usize,
}

impl Default for SimOptions {
    fn default() -> Self {
        Self {
            fuse_pipelines: true,
            class_name: None,
            enable_trace: false,
            threads: 1,
            force_partition: false,
            codegen_threads: 1,
        }
    }
}

pub(crate) fn resolve_codegen_threads(requested: usize) -> usize {
    if requested == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 16)
    } else {
        requested.max(1)
    }
}

pub(crate) fn run_parallel<T, R, F>(
    items: Vec<T>,
    threads: usize,
    f: F,
) -> Result<Vec<R>, SimError>
where
    T: Send,
    R: Send,
    F: Fn(T) -> Result<R, SimError> + Sync,
{
    let len = items.len();
    if len == 0 {
        return Ok(Vec::new());
    }
    let n_threads = threads.max(1).min(len);
    if n_threads <= 1 {
        return items.into_iter().map(f).collect();
    }
    let slots: Vec<std::sync::Mutex<Option<T>>> = items
        .into_iter()
        .map(|it| std::sync::Mutex::new(Some(it)))
        .collect();
    let results: Vec<std::sync::Mutex<Option<Result<R, SimError>>>> =
        (0..len).map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..n_threads {
            s.spawn(|| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= len {
                    break;
                }
                let item = slots[idx].lock().unwrap().take().unwrap();
                let res = f(item);
                *results[idx].lock().unwrap() = Some(res);
            });
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().unwrap())
        .collect()
}

/// Emits a self-contained C++20 simulator header for `flat` + `analyzed`.
pub fn emit_cpp(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    options: &SimOptions,
) -> Result<String, SimError> {
    let clock_indep = mt::analyze_clock_independence(flat, analyzed);
    let partition_plans = if !options.enable_trace && options.threads > 1 {
        let unpacked = find_unpacked_array_regs(flat, analyzed);
        partition::plan_domain_partitions(flat, analyzed, &unpacked, options)
            .into_iter()
            .map(|(plan, _)| plan)
            .collect()
    } else {
        vec![None; analyzed.domains.len()]
    };
    emit_cpp_with_mt(flat, analyzed, options, &clock_indep, &partition_plans)
}

/// Emits a self-contained C++20 simulator header using precomputed multicore analysis.
pub(crate) fn emit_cpp_with_mt(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    options: &SimOptions,
    clock_indep: &ClockIndependenceInfo,
    partition_plans: &[Option<DomainPartitionPlan>],
) -> Result<String, SimError> {
    let shared = EmitShared::new_with_mt(
        flat,
        analyzed,
        options,
        None,
        clock_indep,
        partition_plans,
    );
    let mut em = CppEmitter::new(&shared);
    em.emit_all()?;
    Ok(em.out)
}

/// Emits CPU submodule template classes and `<ClassName>` without `#pragma once`,
/// `#include` preamble, or `neo_sim` runtime helpers (for embedding inside a namespace).
pub(crate) fn emit_cpp_class_only(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    options: &SimOptions,
) -> Result<String, SimError> {
    let empty_indep = ClockIndependenceInfo::empty(flat.clocks.len());
    let no_parts = vec![None; analyzed.domains.len()];
    let shared = EmitShared::new_with_mt(flat, analyzed, options, None, &empty_indep, &no_parts);
    let mut em = CppEmitter::new(&shared);
    em.out.reserve(16 * 1024);
    for tpl in &shared.flat.submodules {
        if tpl.instance_count == 0 {
            continue;
        }
        crate::submod::emit_cpu_submodule_template(tpl, None, &mut em.out)?;
    }
    em.emit_sim_class()?;
    Ok(em.out)
}

/// Emits a self-contained GPU warp-tiled C++20/CUDA/NVPTX simulator header.
pub(crate) fn emit_gpu_cpp(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    gpu_options: &GpuSimOptions,
    layout: &WarpTileLayout,
) -> Result<String, SimError> {
    let class_name = gpu_options
        .class_name
        .clone()
        .unwrap_or_else(|| format!("{}GpuSim", flat.top_name));
    let sim_options = SimOptions {
        fuse_pipelines: gpu_options.fuse_pipelines,
        class_name: Some(class_name),
        enable_trace: false,
        ..SimOptions::default()
    };
    let empty_indep = ClockIndependenceInfo::empty(flat.clocks.len());
    let no_parts = vec![None; analyzed.domains.len()];
    let shared = EmitShared::new_with_mt(
        flat,
        analyzed,
        &sim_options,
        Some(GpuContext {
            options: gpu_options,
            layout,
        }),
        &empty_indep,
        &no_parts,
    );
    let mut em = CppEmitter::new(&shared);
    em.emit_all()?;
    Ok(em.out)
}

pub(crate) struct GpuContext<'a> {
    pub(crate) options: &'a GpuSimOptions,
    pub(crate) layout: &'a WarpTileLayout,
}

/// How a signal reference is resolved in a given codegen scope.
#[derive(Clone)]
enum IndexedSkip {
    Single { hit: String, idx: String },
    Mask(String),
    AllowMask(String),
}

struct IndexedActionCtx<'a, 'b> {
    count: u32,
    read_scope: &'a ReadScope<'b>,
    dst_map: &'a HashMap<FlatSigId, String>,
    skips: &'a [IndexedSkip],
}

pub(crate) enum FoldedAssertionGroup {
    MultiPortPopcountLte1 {
        message: String,
        disabled_on_reset: bool,
        first_global_idx: usize,
        matrix: MultiPortOneHotMatrix,
        count: u32,
    },
    SingleIndexCombBlockAssert {
        message: String,
        disabled_on_reset: bool,
        first_global_idx: usize,
        count: u32,
        skip_invs: Vec<Expr>,
        skip_terms: Vec<OrMaskTerm>,
        idx_expr: Expr,
        inv_guards: Vec<Expr>,
        slot_guards: Vec<IndexedExpr>,
        body: IndexedExpr,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartitionEmitMode {
    None,
    Serial,
    ParallelStep { part_id: usize },
    ParallelPostOut { part_id: usize },
}

#[derive(Default)]
pub(crate) struct FoldedAssertionPlan {
    pub(crate) folded_predicates: HashSet<FlatSigId>,
    pub(crate) groups: Vec<FoldedAssertionGroup>,
}

pub(crate) struct AssertConePlan {
    pub(crate) live_nodes: Vec<CombNode>,
    pub(crate) guard_plan: PreSeqGuardPlan,
    pub(crate) external_uses: HashSet<FlatSigId>,
    pub(crate) assertion_plan: FoldedAssertionPlan,
}

pub(crate) enum ReadScope<'a> {
    /// Top-level / `eval_comb` / `step`: reads ports from `this->`, stateful regs from `r_`,
    /// ring outputs from `pipe_ring_k[pipe_head_k].o_slot`, comb wires from locals `w_`.
    Member {
        /// Optional override map for signals (e.g. old shadow regs, or explicit local bindings).
        overrides: &'a HashMap<FlatSigId, String>,
        /// Optional override for a fused island's current ring element expression (e.g. `pipe_ring_0[lane]`).
        ring_elem_overrides: &'a HashMap<usize, String>,
    },
    /// Inside pure `eval_pipe_k(...)` or `init_pipe_k(...)`: reads everything from local C++ vars.
    PureLocal {
        locals: &'a HashMap<FlatSigId, String>,
    },
}

pub(crate) struct GatedGroupPlan {
    pub(crate) root_en: FlatSigId,
    pub(crate) comb_nodes: Vec<CombNode>,
    pub(crate) memories: Vec<usize>,
    pub(crate) island_indices: Vec<usize>,
    pub(crate) seq_stmts: Vec<Stmt>,
    pub(crate) internal_shadows: Vec<FlatSigId>,
    pub(crate) ext_params: Vec<FlatSigId>,
    pub(crate) wire_defs_sigs: HashSet<FlatSigId>,
    pub(crate) writable_unshadowed: HashSet<FlatSigId>,
    pub(crate) initial_mutated: HashSet<FlatSigId>,
}

impl GatedGroupPlan {
    pub(crate) fn should_outline(&self) -> bool {
        self.ext_params.len() <= 112
            && (!self.memories.is_empty()
                || !self.island_indices.is_empty()
                || self.comb_nodes.len() + self.seq_stmts.len() >= 12)
    }
}

pub(crate) struct DomainSteadyPlan {
    pub(crate) guard_plan: PreSeqGuardPlan,
    pub(crate) assertion_plan: FoldedAssertionPlan,
    pub(crate) groups: Vec<GatedGroupPlan>,
    pub(crate) base_pre_nodes: Vec<CombNode>,
    pub(crate) base_written_wires: HashSet<FlatSigId>,
    pub(crate) base_written_outs: HashSet<FlatSigId>,
    pub(crate) base_memories: Vec<usize>,
    pub(crate) base_island_indices: Vec<usize>,
    pub(crate) base_seq_stmts: Vec<Stmt>,
    pub(crate) cross_shadows: Vec<FlatSigId>,
    pub(crate) base_shadows: Vec<FlatSigId>,
    pub(crate) base_writable_unshadowed: HashSet<FlatSigId>,
    pub(crate) base_initial_mutated: HashSet<FlatSigId>,
    /// Intersection of `step_<clk>()` runtime guards per cached `c_*` state wire, filtered to
    /// scalars/wires valid inside `eval_state_comb()`.
    pub(crate) cached_wire_guards: HashMap<FlatSigId, HashSet<FlatSigId>>,
}

pub(crate) struct PartitionSubset<'a> {
    pub(crate) part: &'a crate::partition::PartitionSpec,
    pub(crate) assert_set: HashSet<usize>,
    pub(crate) mem_set: HashSet<usize>,
    pub(crate) island_set: HashSet<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum PredDef<'a> {
    Assign(&'a Expr),
    CombBlock(&'a [Stmt]),
}

/// Precomputed domain-level reader/writer/predicate metadata shared across `step_<clk>()`,
/// `step_<clk>_reset()`, and all RepCut partitions `0..K-1`.
pub(crate) struct DomainAssertionIndex<'a> {
    pub(crate) non_assert_readers: FastSet<FlatSigId>,
    pub(crate) writer_counts: FastMap<FlatSigId, usize>,
    pub(crate) pred_defs: FastMap<FlatSigId, PredDef<'a>>,
    pub(crate) pred_assert_counts_steady: FastMap<FlatSigId, usize>,
    pub(crate) pred_assert_counts_reset: FastMap<FlatSigId, usize>,
}

impl<'a> DomainAssertionIndex<'a> {
    fn build_flat_base(
        flat: &'a FlatDesign,
    ) -> (
        FastSet<FlatSigId>,
        FastMap<FlatSigId, usize>,
        FastMap<FlatSigId, PredDef<'a>>,
    ) {
        let mut base_readers: FastSet<FlatSigId> = FastSet::default();
        let mut writer_counts: FastMap<FlatSigId, usize> = FastMap::default();
        let mut pred_defs: FastMap<FlatSigId, PredDef<'a>> = FastMap::default();

        for a in &flat.assigns {
            visit_expr_sigs(&a.rhs, |r| {
                base_readers.insert(r);
            });
            let s = FlatSigId(a.lhs.signal().0);
            *writer_counts.entry(s).or_insert(0) += 1;
            if let LValue::Whole { .. } = a.lhs {
                pred_defs.insert(s, PredDef::Assign(&a.rhs));
            }
        }

        let mut ws: FastSet<FlatSigId> = FastSet::default();
        for cb in &flat.comb_blocks {
            ws.clear();
            visit_stmt_sig_io(
                &cb.stmts,
                &mut |w| {
                    ws.insert(w);
                },
                &mut |r| {
                    base_readers.insert(r);
                },
            );
            for &w in &ws {
                *writer_counts.entry(w).or_insert(0) += 1;
            }
            if ws.len() == 1
                && let Some(&w) = ws.iter().next()
            {
                pred_defs.insert(w, PredDef::CombBlock(&cb.stmts));
            }
        }

        (base_readers, writer_counts, pred_defs)
    }

    fn from_flat_base(
        flat: &'a FlatDesign,
        dom: &ClockDomainAnalysis,
        mut non_assert_readers: FastSet<FlatSigId>,
        writer_counts: FastMap<FlatSigId, usize>,
        pred_defs: FastMap<FlatSigId, PredDef<'a>>,
    ) -> Self {
        for stm in [
            &dom.stateful_reset_seq_stmts,
            &dom.stateful_unreset_seq_stmts,
            &dom.stateful_reset_stmts,
        ] {
            visit_stmt_sig_io(
                stm,
                &mut |_| {},
                &mut |r| {
                    non_assert_readers.insert(r);
                },
            );
        }
        for ram in &flat.memories {
            if ram.clock == dom.clock {
                if let Some(en) = ram.enable {
                    non_assert_readers.insert(en);
                }
                non_assert_readers.extend([ram.waddr, ram.wdata, ram.wmask]);
            }
            if ram.synchronous && ram.read_clock == dom.clock {
                if let Some(en) = ram.read_enable {
                    non_assert_readers.insert(en);
                }
                non_assert_readers.insert(ram.raddr);
            }
        }
        for isl in &dom.fused_islands {
            non_assert_readers.extend(isl.input_signals.iter().copied());
            if let Some(gate) = &isl.gate {
                visit_expr_sigs(gate, |r| {
                    non_assert_readers.insert(r);
                });
            }
        }

        let mut pred_assert_counts_steady: FastMap<FlatSigId, usize> = FastMap::default();
        let mut pred_assert_counts_reset: FastMap<FlatSigId, usize> = FastMap::default();
        for c in &flat.assertions {
            if c.clock == dom.clock {
                *pred_assert_counts_steady.entry(c.predicate).or_insert(0) += 1;
                if !c.disabled_on_reset {
                    *pred_assert_counts_reset.entry(c.predicate).or_insert(0) += 1;
                }
            }
        }

        Self {
            non_assert_readers,
            writer_counts,
            pred_defs,
            pred_assert_counts_steady,
            pred_assert_counts_reset,
        }
    }

    pub(crate) fn build_single(flat: &'a FlatDesign, dom: &ClockDomainAnalysis) -> Self {
        let (base_readers, writer_counts, pred_defs) = Self::build_flat_base(flat);
        Self::from_flat_base(flat, dom, base_readers, writer_counts, pred_defs)
    }

    pub(crate) fn build_for_domains(
        flat: &'a FlatDesign,
        domains: &[ClockDomainAnalysis],
        enable_trace: bool,
    ) -> FastMap<ClockId, Self> {
        if enable_trace || flat.assertions.is_empty() || domains.is_empty() {
            return FastMap::default();
        }
        let active_domains: Vec<&ClockDomainAnalysis> = domains
            .iter()
            .filter(|dom| flat.assertions.iter().any(|c| c.clock == dom.clock))
            .collect();
        if active_domains.is_empty() {
            return FastMap::default();
        }

        let (base_readers, writer_counts, pred_defs) = Self::build_flat_base(flat);
        let mut base_readers = Some(base_readers);
        let mut writer_counts = Some(writer_counts);
        let mut pred_defs = Some(pred_defs);

        let mut out = FastMap::default();
        let last = active_domains.len() - 1;
        for (i, dom) in active_domains.into_iter().enumerate() {
            let (nr, wc, pd) = if i == last {
                (
                    base_readers.take().unwrap(),
                    writer_counts.take().unwrap(),
                    pred_defs.take().unwrap(),
                )
            } else {
                (
                    base_readers.as_ref().unwrap().clone(),
                    writer_counts.as_ref().unwrap().clone(),
                    pred_defs.as_ref().unwrap().clone(),
                )
            };
            out.insert(
                dom.clock,
                Self::from_flat_base(flat, dom, nr, wc, pd),
            );
        }
        out
    }
}

pub(crate) struct EmitShared<'a> {
    pub(crate) flat: &'a FlatDesign,
    pub(crate) analyzed: &'a AnalyzedDesign,
    pub(crate) options: &'a SimOptions,
    pub(crate) clock_indep: &'a ClockIndependenceInfo,
    pub(crate) active_partition_plan: Option<&'a DomainPartitionPlan>,
    pub(crate) class_name: String,
    /// All non-clock, non-reset input ports (width > 0).
    pub(crate) data_inputs: Vec<&'a FlatPort>,
    /// All output ports (width > 0).
    pub(crate) data_outputs: Vec<&'a FlatPort>,
    /// Map island_id -> &PipelineIsland.
    pub(crate) islands: HashMap<usize, &'a PipelineIsland>,
    /// Map signal -> sanitized member/local base name.
    pub(crate) sig_names: Vec<String>,
    /// Ordered list of signals traced when `options.enable_trace` is true.
    pub(crate) traced_signals: Vec<FlatSigId>,
    /// Set of combinational wire signals mirrored onto `tw_<name>` members for tracing.
    pub(crate) traced_wires: HashSet<FlatSigId>,
    /// Signals statically guaranteed to be at-most-one-hot (`firstOne` / `oneHot`).
    pub(crate) guaranteed_onehot: HashSet<FlatSigId>,
    /// Whether state-only combinational splitting (`eval_state_comb` + `c_*` cache) is enabled.
    pub(crate) use_state_cache: bool,
    /// Nodes already computed by `eval_state_comb()` (skipped in `pre_seq_comb_nodes`).
    pub(crate) state_output_comb_set: HashSet<CombNode>,
    /// Internal wire signals cached in `c_<name>` members by `eval_state_comb()`.
    pub(crate) cached_state_wire_set: HashSet<FlatSigId>,
    /// Output port signals computed by `eval_state_comb()` (already up to date before `step_clk()`).
    pub(crate) cached_state_output_set: HashSet<FlatSigId>,
    /// Stateful `HwType::Array` registers unpacked to `std::array<storage_t<ElemW>, Count>`.
    pub(crate) unpacked_arrays: HashMap<FlatSigId, UnpackedArrayInfo>,
    /// Optional GPU emission context (`None` = standard CPU simulator).
    pub(crate) gpu: Option<GpuContext<'a>>,
    /// Input port signals that act as clock domain reset pins (remain fields on `<Class>`).
    pub(crate) reset_port_sigs: HashSet<FlatSigId>,
    /// Precomputed single-writer whole-assign wire definitions for fast O(N) filtering.
    pub(crate) wire_def_index: WireDefIndex<'a>,
    /// Precomputed per-domain assertion metadata (empty when tracing or no assertions exist).
    pub(crate) domain_assertion_indices: FastMap<ClockId, DomainAssertionIndex<'a>>,
}

pub(crate) struct CppEmitter<'a> {
    pub(crate) shared: &'a EmitShared<'a>,
    pub(crate) out: String,
    pub(crate) indent: usize,
    /// Counter for unique local temporary names inside compressed seq blocks.
    pub(crate) tmp_id: usize,
    /// When set, a captured assertion failure leaves the step body with `goto <label>;`
    /// instead of `return;` (used inside the fused `run_<clk>()` driver loop).
    pub(crate) assert_exit_label: Option<String>,
    /// Set once an assertion exit `goto` has been emitted for `assert_exit_label`.
    pub(crate) assert_exit_used: bool,
    /// When true, a captured assertion failure emits `if (neo_capture_assertions) return true;`.
    pub(crate) assert_return_bool: bool,
    /// When true on GPU, non-reset `PortInput` reads use `_in.<name>` and `PortOutput`
    /// reads/writes use `_out.<name>`. False inside `run_<clk>()` where locals shadow them.
    pub(crate) gpu_port_prefix: bool,
    /// When true on GPU (inside `run_<clk>()`), cached state wires live in local `c_*` vars
    /// rather than `_tile->c_*`.
    pub(crate) c_wires_are_locals: bool,
    /// Sequential assertion ID counter used by GPU assertion capture.
    pub(crate) next_assert_id: u32,
    /// Current RepCut emission context (`None` when not emitting partitioned single-clock state).
    pub(crate) part_ctx: PartitionEmitMode,
    /// Global assertion index currently being lowered (for deterministic worker capture).
    pub(crate) cur_assert_idx: usize,
    /// When true, `PortInput` reads emit `p_<ident>` and `PortOutput` writes emit `o_<ident>`.
    pub(crate) submod_port_prefix: bool,
}

impl<'a> std::ops::Deref for CppEmitter<'a> {
    type Target = EmitShared<'a>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.shared
    }
}

impl<'a> EmitShared<'a> {
    pub(crate) fn new_with_mt(
        flat: &'a FlatDesign,
        analyzed: &'a AnalyzedDesign,
        options: &'a SimOptions,
        gpu: Option<GpuContext<'a>>,
        clock_indep: &'a ClockIndependenceInfo,
        partition_plans: &'a [Option<DomainPartitionPlan>],
    ) -> Self {
        Self::new_with_mt_inner(
            flat,
            analyzed,
            options,
            gpu,
            clock_indep,
            partition_plans,
            false,
        )
    }

    pub(crate) fn for_submodule(
        flat: &'a FlatDesign,
        analyzed: &'a AnalyzedDesign,
        options: &'a SimOptions,
        gpu: Option<GpuContext<'a>>,
        clock_indep: &'a ClockIndependenceInfo,
        partition_plans: &'a [Option<DomainPartitionPlan>],
    ) -> Self {
        Self::new_with_mt_inner(
            flat,
            analyzed,
            options,
            gpu,
            clock_indep,
            partition_plans,
            true,
        )
    }

    fn new_with_mt_inner(
        flat: &'a FlatDesign,
        analyzed: &'a AnalyzedDesign,
        options: &'a SimOptions,
        gpu: Option<GpuContext<'a>>,
        clock_indep: &'a ClockIndependenceInfo,
        partition_plans: &'a [Option<DomainPartitionPlan>],
        force_disable_state_cache: bool,
    ) -> Self {
        let mut reset_port_sigs: HashSet<FlatSigId> = flat
            .ports
            .iter()
            .filter(|p| p.dir == PortDir::Input && p.is_reset)
            .map(|p| p.signal)
            .collect();
        for clk in &flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                for p in &flat.ports {
                    if p.dir == PortDir::Input && p.name == *rname {
                        reset_port_sigs.insert(p.signal);
                    }
                }
            }
        }
        let class_name = options
            .class_name
            .clone()
            .unwrap_or_else(|| format!("{}Sim", flat.top_name));

        let data_inputs: Vec<&FlatPort> = flat
            .ports
            .iter()
            .filter(|p| p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0)
            .collect();
        let data_outputs: Vec<&FlatPort> = flat
            .ports
            .iter()
            .filter(|p| p.dir == PortDir::Output && p.width > 0)
            .collect();

        let mut islands = HashMap::new();
        let mut owned_comb = HashSet::new();
        for dom in &analyzed.domains {
            for isl in &dom.fused_islands {
                islands.insert(isl.id, isl);
                owned_comb.extend(isl.owned_comb_nodes.iter().copied());
            }
        }

        let mut owned_wires = HashSet::new();
        for &cnode in &owned_comb {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, flat, &mut ws);
            owned_wires.extend(ws);
        }

        let mut emitted_ports: HashSet<&str> = HashSet::new();
        for p in &data_inputs {
            emitted_ports.insert(p.name.as_str());
        }
        for p in &data_outputs {
            emitted_ports.insert(p.name.as_str());
        }
        for clk in &flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                emitted_ports.insert(rname.as_str());
            }
        }
        let mut stateful_reg_set: HashSet<FlatSigId> = HashSet::new();
        for dom in &analyzed.domains {
            stateful_reg_set.extend(dom.stateful_regs.iter().copied());
        }

        let mut traced_signals = Vec::new();
        let mut traced_wires = HashSet::new();
        if options.enable_trace {
            let clock_sigs: HashSet<FlatSigId> = flat.clocks.iter().map(|c| c.signal).collect();
            for sig in &flat.signals {
                if sig.width == 0
                    || matches!(sig.hw_type, HwType::Clock)
                    || clock_sigs.contains(&sig.id)
                    || analyzed.eliminated_regs.contains(&sig.id)
                {
                    continue;
                }
                match sig.kind {
                    SignalKind::PortInput | SignalKind::PortOutput => {
                        if !emitted_ports.contains(sig.name.as_str()) {
                            continue;
                        }
                    }
                    SignalKind::Reg => {
                        if !stateful_reg_set.contains(&sig.id)
                            && !analyzed.ring_output_regs.contains_key(&sig.id)
                        {
                            continue;
                        }
                    }
                    SignalKind::Wire => {
                        if owned_wires.contains(&sig.id) {
                            continue;
                        }
                        traced_wires.insert(sig.id);
                    }
                }
                traced_signals.push(sig.id);
            }
        }

        let sig_names = flat.signals.iter().map(|s| cpp_ident(&s.name)).collect();

        let active_partition_plan = if gpu.is_none()
            && !options.enable_trace
            && options.threads > 1
            && flat.clocks.len() == 1
            && flat.submodule_insts.is_empty()
        {
            partition_plans.first().and_then(|p| p.as_ref())
        } else {
            None
        };
        let guaranteed_onehot = find_guaranteed_onehot_signals(flat);
        let has_domain_soa = flat.clocks.len() > 1
            && analyzed
                .domains
                .iter()
                .any(|d| matches!(d.batch_strategy, BatchStrategy::OpenLoopVectorized { .. }));
        let disable_cache_for_mt = gpu.is_none()
            && ((options.threads > 1 && clock_indep.all_independent)
                || active_partition_plan.is_some());
        let use_state_cache = !force_disable_state_cache
            && !options.enable_trace
            && !analyzed.state_output_comb_nodes.is_empty()
            && !has_domain_soa
            && !disable_cache_for_mt;
        let state_output_comb_set: HashSet<CombNode> = if use_state_cache {
            analyzed.state_output_comb_nodes.iter().copied().collect()
        } else {
            HashSet::new()
        };
        let cached_state_wire_set: HashSet<FlatSigId> = if use_state_cache {
            analyzed.cached_state_wires.iter().copied().collect()
        } else {
            HashSet::new()
        };
        let mut cached_state_output_set: HashSet<FlatSigId> = HashSet::new();
        if use_state_cache {
            let mut state_written = Vec::new();
            for &cnode in &analyzed.state_output_comb_nodes {
                collect_comb_node_written_sigs(cnode, flat, &mut state_written);
            }
            for sig in state_written {
                if flat.signal(sig).kind == SignalKind::PortOutput {
                    cached_state_output_set.insert(sig);
                }
            }
        }
        let unpacked_arrays = if options.enable_trace {
            HashMap::new()
        } else {
            find_unpacked_array_regs(flat, analyzed)
        };
        let wire_def_index = WireDefIndex::build(flat);
        let domain_assertion_indices = DomainAssertionIndex::build_for_domains(
            flat,
            &analyzed.domains,
            options.enable_trace,
        );
        Self {
            flat,
            analyzed,
            options,
            clock_indep,
            active_partition_plan,
            class_name,
            data_inputs,
            data_outputs,
            islands,
            sig_names,
            traced_signals,
            traced_wires,
            guaranteed_onehot,
            use_state_cache,
            state_output_comb_set,
            cached_state_wire_set,
            cached_state_output_set,
            unpacked_arrays,
            gpu,
            reset_port_sigs,
            wire_def_index,
            domain_assertion_indices,
        }
    }
}

impl<'a> CppEmitter<'a> {
    pub(crate) fn new(shared: &'a EmitShared<'a>) -> Self {
        Self::sub(shared, 0)
    }

    pub(crate) fn sub(shared: &'a EmitShared<'a>, indent: usize) -> Self {
        Self {
            shared,
            out: String::new(),
            indent,
            tmp_id: 0,
            assert_exit_label: None,
            assert_exit_used: false,
            assert_return_bool: false,
            gpu_port_prefix: false,
            c_wires_are_locals: false,
            next_assert_id: 0,
            part_ctx: PartitionEmitMode::None,
            cur_assert_idx: 0,
            submod_port_prefix: false,
        }
    }

    #[inline]
    pub(crate) fn is_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    #[inline]
    fn bitvec_limb_bits(&self) -> u32 {
        if self.gpu.as_ref().is_some_and(|g| g.options.limbs_32bit) {
            32
        } else {
            64
        }
    }

    #[inline]
    pub(crate) fn is_mt(&self) -> bool {
        !self.is_gpu() && self.options.threads > 1
    }

    #[inline]
    fn hd_prefix(&self) -> &'static str {
        if self.is_gpu() { "NEO_GPU_HD " } else { "" }
    }

    #[inline]
    fn inline_prefix(&self) -> &'static str {
        if self.is_gpu() {
            "NEO_GPU_HD NEO_GPU_INLINE "
        } else {
            "[[gnu::always_inline]] inline "
        }
    }

    #[inline]
    pub(crate) fn noinline_prefix(&self) -> &'static str {
        if self.is_gpu() {
            "NEO_GPU_HD NEO_GPU_NOINLINE "
        } else {
            "[[gnu::noinline]] "
        }
    }

    pub(crate) fn reg_lvalue_expr(&self, sig: FlatSigId) -> String {
        let name = &self.sig_names[sig.0 as usize];
        if self.is_gpu() {
            if self.unpacked_arrays.contains_key(&sig) {
                format!("_tile->r_{name}.view(_lane)")
            } else if self.flat.signal(sig).width <= 64 {
                format!("_tile->r_{name}.v[_lane]")
            } else {
                format!("_tile->r_{name}.at(_lane)")
            }
        } else if self.part_ctx != PartitionEmitMode::None
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.reg_owner.get(&sig)
        {
            if pp.boundary_regs.contains(&sig) {
                return match self.part_ctx {
                    PartitionEmitMode::Serial => format!("boundary_[parity_].p{k}.r_{name}"),
                    PartitionEmitMode::ParallelStep { .. } => {
                        format!("boundary_[_nxt].p{k}.r_{name}")
                    }
                    PartitionEmitMode::ParallelPostOut { .. } | PartitionEmitMode::None => {
                        unreachable!()
                    }
                };
            }
            format!("part_{k}_.r_{name}")
        } else {
            format!("r_{name}")
        }
    }

    pub(crate) fn reg_read_expr(&self, sig: FlatSigId) -> String {
        let name = &self.sig_names[sig.0 as usize];
        if self.is_gpu() {
            if self.unpacked_arrays.contains_key(&sig) {
                format!("_tile->r_{name}.view(_lane)")
            } else if self.flat.signal(sig).width <= 64 {
                format!("_tile->r_{name}.v[_lane]")
            } else {
                format!("_tile->r_{name}.at(_lane).read()")
            }
        } else if self.part_ctx != PartitionEmitMode::None
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.reg_owner.get(&sig)
        {
            if pp.boundary_regs.contains(&sig) {
                return match self.part_ctx {
                    PartitionEmitMode::Serial => format!("boundary_[parity_].p{k}.r_{name}"),
                    PartitionEmitMode::ParallelStep { .. } => {
                        format!("boundary_[_cur].p{k}.r_{name}")
                    }
                    PartitionEmitMode::ParallelPostOut { .. } => {
                        format!("boundary_[_nxt].p{k}.r_{name}")
                    }
                    PartitionEmitMode::None => unreachable!(),
                };
            }
            format!("part_{k}_.r_{name}")
        } else {
            format!("r_{name}")
        }
    }

    pub(crate) fn is_gpu_tile_backed_cached_wire(&self, sig: FlatSigId) -> bool {
        self.is_gpu()
            && self.use_state_cache
            && self.cached_state_wire_set.contains(&sig)
            && self.flat.signal(sig).width > gpu::GPU_LOCAL_CACHED_WIRE_MAX_W
    }

    pub(crate) fn cached_wire_is_local(&self, sig: FlatSigId) -> bool {
        self.c_wires_are_locals
            && (!self.is_gpu() || self.flat.signal(sig).width <= gpu::GPU_LOCAL_CACHED_WIRE_MAX_W)
    }

    pub(crate) fn cached_wire_lvalue_expr(&self, sig: FlatSigId) -> String {
        let name = &self.sig_names[sig.0 as usize];
        if self.is_gpu() && !self.cached_wire_is_local(sig) {
            if self.flat.signal(sig).width <= 64 {
                format!("_tile->c_{name}.v[_lane]")
            } else {
                format!("_tile->c_{name}.at(_lane)")
            }
        } else {
            format!("c_{name}")
        }
    }

    pub(crate) fn cached_wire_read_expr(&self, sig: FlatSigId) -> String {
        let name = &self.sig_names[sig.0 as usize];
        if self.is_gpu() && !self.cached_wire_is_local(sig) {
            if self.flat.signal(sig).width <= 64 {
                format!("_tile->c_{name}.v[_lane]")
            } else {
                format!("_tile->c_{name}.at(_lane).read()")
            }
        } else {
            format!("c_{name}")
        }
    }

    pub(crate) fn port_input_expr(&self, sig: FlatSigId) -> String {
        let ident = cpp_ident(&self.flat.signal(sig).name);
        if self.submod_port_prefix {
            format!("p_{ident}")
        } else if self.is_gpu() && self.gpu_port_prefix && !self.reset_port_sigs.contains(&sig) {
            format!("_in.{ident}")
        } else {
            ident
        }
    }

    pub(crate) fn port_output_expr(&self, sig: FlatSigId) -> String {
        let ident = cpp_ident(&self.flat.signal(sig).name);
        if self.submod_port_prefix {
            format!("o_{ident}")
        } else if self.is_gpu() && self.gpu_port_prefix {
            format!("_out.{ident}")
        } else if !self.is_gpu()
            && let PartitionEmitMode::ParallelPostOut { part_id } = self.part_ctx
        {
            format!("part_out_{part_id}_.{ident}")
        } else {
            ident
        }
    }

    pub(crate) fn ram_words_expr(&self, i: usize) -> String {
        if !self.is_gpu()
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.mem_owner.get(&i)
        {
            return format!("part_{k}_.ram_{i}.words");
        }
        format!("ram_{i}.words")
    }

    pub(crate) fn ram_q_read_expr(&self, i: usize, port: u32) -> String {
        if !self.is_gpu()
            && self.part_ctx != PartitionEmitMode::None
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.mem_owner.get(&i)
        {
            if pp.boundary_sync_rams.contains(&i) {
                let bank = match self.part_ctx {
                    PartitionEmitMode::Serial => "parity_",
                    PartitionEmitMode::ParallelStep { .. } => "_cur",
                    PartitionEmitMode::ParallelPostOut { .. } => "_nxt",
                    PartitionEmitMode::None => unreachable!(),
                };
                return format!("boundary_[{bank}].p{k}.ram_q_{i}[{port}]");
            }
            return format!("part_{k}_.ram_{i}.q[{port}]");
        }
        format!("ram_{i}.q[{port}]")
    }

    pub(crate) fn ram_q_write_expr(&self, i: usize, port: u32) -> String {
        if !self.is_gpu()
            && self.part_ctx != PartitionEmitMode::None
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.mem_owner.get(&i)
        {
            if pp.boundary_sync_rams.contains(&i) {
                let bank = match self.part_ctx {
                    PartitionEmitMode::Serial => "parity_",
                    PartitionEmitMode::ParallelStep { .. } => "_nxt",
                    PartitionEmitMode::ParallelPostOut { .. } | PartitionEmitMode::None => {
                        unreachable!()
                    }
                };
                return format!("boundary_[{bank}].p{k}.ram_q_{i}[{port}]");
            }
            return format!("part_{k}_.ram_{i}.q[{port}]");
        }
        format!("ram_{i}.q[{port}]")
    }

    pub(crate) fn pipe_ring_expr(&self, id: usize) -> String {
        if !self.is_gpu()
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.island_owner.get(&id)
        {
            return format!("part_{k}_.pipe_ring_{id}");
        }
        format!("pipe_ring_{id}")
    }

    pub(crate) fn pipe_head_expr(&self, id: usize) -> String {
        if !self.is_gpu()
            && let Some(pp) = self.active_partition_plan
            && let Some(&k) = pp.island_owner.get(&id)
        {
            return format!("part_{k}_.pipe_head_{id}");
        }
        format!("pipe_head_{id}")
    }

    pub(crate) fn line(&mut self, s: &str) {
        for _ in 0..self.indent {
            self.out.push_str("  ");
        }
        self.out.push_str(s);
        self.out.push('\n');
    }

    pub(crate) fn blank(&mut self) {
        self.out.push('\n');
    }

    pub(crate) fn unique_reset_ports(&self) -> Vec<(String, bool)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for clk in &self.flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                let ident = cpp_ident(rname);
                if seen.insert(ident.clone()) {
                    out.push((ident, clk.reset_active_low));
                }
            }
        }
        out
    }

    fn emit_all(&mut self) -> Result<(), SimError> {
        self.out.reserve(16 * 1024);
        let shared = self.shared;
        if let Some(gpu) = shared.gpu.as_ref() {
            let warp_size = gpu.options.warp_size;
            let limbs_32bit = gpu.options.limbs_32bit;
            let emit_host_driver = gpu.options.emit_host_driver;
            let layout = gpu.layout;
            self.line("// Generated by neo-sim (--format sim-gpu, warp-tiled CUDA/NVPTX simulator)");
            gpu::emit_gpu_prelude(&mut self.out, warp_size, limbs_32bit);
            gpu::emit_gpu_runtime_helpers(&mut self.out);
            gpu::emit_gpu_warptile_helpers(&mut self.out);
            for (tid, tpl) in shared.flat.submodules.iter().enumerate() {
                if tpl.instance_count == 0 {
                    continue;
                }
                let sub_layout = layout
                    .submod_fields
                    .iter()
                    .find(|sf| sf.template_id == tid)
                    .map(|sf| &sf.sub_layout);
                crate::submod::emit_gpu_submodule_template(
                    tpl,
                    sub_layout,
                    gpu.options,
                    &mut self.out,
                )?;
            }
            gpu::emit_warp_tile_struct(
                &mut self.out,
                &shared.class_name,
                layout,
                gpu.options.warp_size,
                true,
            );
            self.emit_sim_class()?;
            self.blank();
            let fused_run_eligible = self.fused_run_eligible();
            let unique_resets = self.unique_reset_ports();
            gpu::emit_gpu_kernels(
                &mut self.out,
                &shared.class_name,
                shared.flat,
                shared.analyzed,
                layout,
                shared.use_state_cache,
                !shared.analyzed.input_output_comb_nodes.is_empty(),
                fused_run_eligible,
                &unique_resets,
            );
            if emit_host_driver {
                self.blank();
                gpu::emit_gpu_host_driver(&mut self.out, &shared.class_name, shared.flat);
            }
            return Ok(());
        }

        self.emit_cpu_preamble();
        self.blank();
        for tpl in &shared.flat.submodules {
            if tpl.instance_count == 0 {
                continue;
            }
            crate::submod::emit_cpu_submodule_template(tpl, None, &mut self.out)?;
        }
        self.emit_sim_class()?;
        if self.is_mt() && !shared.options.enable_trace {
            self.blank();
            let fused_run = self.fused_run_eligible();
            mt::emit_cpu_swarm_class(
                &mut self.out,
                &shared.class_name,
                shared.flat,
                shared.analyzed,
                fused_run,
            );
        }
        Ok(())
    }

    pub(crate) fn emit_cpu_preamble(&mut self) {
        self.line("// Generated by neo-sim (Neo-native compiled C++20 hardware simulator)");
        self.line("// Uses compile-time clock domains and structurally verified pipeline fusion.");
        self.line("#pragma once");
        self.blank();
        self.line("#include <array>");
        self.line("#include <bit>");
        self.line("#include <cstddef>");
        self.line("#include <cstdint>");
        self.line("#include <cstring>");
        self.line("#include <type_traits>");
        let has_any_asserts = !self.flat.assertions.is_empty()
            || self
                .flat
                .submodules
                .iter()
                .any(|s| s.instance_count > 0 && !s.flat.assertions.is_empty());
        let has_any_memories = !self.flat.memories.is_empty()
            || self
                .flat
                .submodules
                .iter()
                .any(|s| s.instance_count > 0 && !s.flat.memories.is_empty());
        if has_any_asserts {
            self.line("#include <cstdlib>");
        }
        if self.options.enable_trace || has_any_asserts || self.is_mt() {
            self.line("#include <cstdio>");
        }
        if self.options.enable_trace || has_any_memories || self.is_mt() {
            self.line("#include <vector>");
        }
        if self.options.enable_trace {
            self.line("#include <string>");
        }
        if self.is_mt() {
            self.line("#include <algorithm>");
            self.line("#include <atomic>");
            self.line("#include <memory>");
            self.line("#include <thread>");
            self.line("#include <utility>");
            self.line("#ifdef __linux__");
            self.line("#include <pthread.h>");
            self.line("#include <sched.h>");
            self.line("#endif");
            self.line("#if defined(_MSC_VER) && (defined(_M_X64) || defined(_M_IX86))");
            self.line("#include <immintrin.h>");
            self.line("#endif");
        }
        self.blank();

        self.emit_runtime_helpers();
        if self.is_mt() {
            self.blank();
            mt::emit_mt_runtime(&mut self.out);
        }
    }

    fn emit_runtime_helpers(&mut self) {
        self.out.push_str(CPP_RUNTIME_HELPERS);
        if self.options.enable_trace {
            self.out.push_str(CPP_TRACE_HELPERS);
        }
    }

    pub(crate) fn sorted_islands(&self) -> Vec<&'a PipelineIsland> {
        let mut all_islands: Vec<&PipelineIsland> = self.islands.values().copied().collect();
        all_islands.sort_by_key(|isl| isl.id);
        all_islands
    }

    pub(crate) fn emit_class_header_open(&mut self) {
        let total_fused: usize = self
            .analyzed
            .domains
            .iter()
            .map(|d| d.fused_islands.len())
            .sum();
        self.line(&format!(
            "// Top: {}, clocks: {}, fused_islands: {}, eliminated_regs: {}, fuse_pipelines: {}",
            self.flat.top_name,
            self.flat.clocks.len(),
            total_fused,
            self.analyzed.eliminated_regs.len(),
            self.options.fuse_pipelines,
        ));
        self.line(&format!("class {} {{", self.class_name));
        self.line("public:");
        self.indent += 1;
        if self.is_mt() {
            self.line(&format!(
                "static constexpr uint32_t kDefaultThreads = {}u;",
                self.options.threads.max(1)
            ));
            self.blank();
        }

        // 1. Public I/O port fields (data inputs, reset pins, data outputs) or thin GPU handle.
        if self.is_gpu() {
            self.line(&format!("using WarpTile = {}WarpTile;", self.class_name));
            self.line("WarpTile* NEO_GPU_RESTRICT _tile = nullptr;");
            self.line("uint32_t _lane = 0u;");
            self.line("uint32_t neo_assert_id = 0u;");
            self.line("uint8_t neo_assert_failed = 0u;");
            for (ident, active_low) in self.unique_reset_ports() {
                let init = if active_low { "1" } else { "0" };
                self.line(&format!("uint8_t {ident} = {init};"));
            }
        } else if self.is_mt() && self.clock_indep.all_independent {
            let mut rst_counts: HashMap<String, usize> = HashMap::new();
            for clk in &self.flat.clocks {
                if let Some(ref rname) = clk.reset_port_name {
                    *rst_counts.entry(cpp_ident(rname)).or_insert(0) += 1;
                }
            }
            for p in self.data_inputs.clone() {
                if !self.clock_indep.port_owner.contains_key(&p.signal) {
                    let ty = cpp_type(p.width);
                    self.line(&format!("{ty} {} = {{}};", cpp_ident(&p.name)));
                }
            }
            for (ident, active_low) in self.unique_reset_ports() {
                if rst_counts.get(&ident).copied().unwrap_or(0) > 1 {
                    let init = if active_low { "1" } else { "0" };
                    self.line(&format!("uint8_t {ident} = {init};"));
                }
            }
            for p in self.data_outputs.clone() {
                if !self.clock_indep.port_owner.contains_key(&p.signal) {
                    let ty = cpp_type(p.width);
                    self.line(&format!("{ty} {} = {{}};", cpp_ident(&p.name)));
                }
            }
            for (di, clk) in self.flat.clocks.iter().enumerate() {
                self.line(&format!("// --- Clock domain `{}` ports ---", clk.name));
                let mut dom_lines: Vec<String> = Vec::new();
                for p in &self.data_inputs {
                    if self.clock_indep.port_owner.get(&p.signal) == Some(&di) {
                        let ty = cpp_type(p.width);
                        dom_lines.push(format!("{ty} {} = {{}};", cpp_ident(&p.name)));
                    }
                }
                if let Some(ref rname) = clk.reset_port_name {
                    let ident = cpp_ident(rname);
                    if rst_counts.get(&ident).copied().unwrap_or(0) == 1 {
                        let init = if clk.reset_active_low { "1" } else { "0" };
                        dom_lines.push(format!("uint8_t {ident} = {init};"));
                    }
                }
                for p in &self.data_outputs {
                    if self.clock_indep.port_owner.get(&p.signal) == Some(&di) {
                        let ty = cpp_type(p.width);
                        dom_lines.push(format!("{ty} {} = {{}};", cpp_ident(&p.name)));
                    }
                }
                for (idx, line) in dom_lines.into_iter().enumerate() {
                    if idx == 0 {
                        self.line(&format!("alignas(64) {line}"));
                    } else {
                        self.line(&line);
                    }
                }
            }
        } else {
            for p in self.data_inputs.clone() {
                let ty = cpp_type(p.width);
                self.line(&format!("{ty} {} = {{}};", cpp_ident(&p.name)));
            }
            for (ident, active_low) in self.unique_reset_ports() {
                let init = if active_low { "1" } else { "0" };
                self.line(&format!("uint8_t {ident} = {init};"));
            }
            for p in self.data_outputs.clone() {
                let ty = cpp_type(p.width);
                self.line(&format!("{ty} {} = {{}};", cpp_ident(&p.name)));
            }
        }
        self.blank();

        // 2. Public AoS Inputs / Outputs structs for ergonomic batch stepping.
        self.line("struct Inputs {");
        self.indent += 1;
        for p in self.data_inputs.clone() {
            self.line(&format!(
                "{} {} = {{}};",
                cpp_type(p.width),
                cpp_ident(&p.name)
            ));
        }
        if self.data_inputs.is_empty() {
            self.line("uint8_t _dummy = 0;");
        }
        self.indent -= 1;
        self.line("};");
        self.blank();

        self.line("struct Outputs {");
        self.indent += 1;
        for p in self.data_outputs.clone() {
            self.line(&format!(
                "{} {} = {{}};",
                cpp_type(p.width),
                cpp_ident(&p.name)
            ));
        }
        if self.data_outputs.is_empty() {
            self.line("uint8_t _dummy = 0;");
        }
        self.indent -= 1;
        self.line("};");
        self.blank();

        // 3. Fused pipeline output structs & ring buffers (private state below, structs here).
        let all_islands = self.sorted_islands();
        for isl in &all_islands {
            let timing = match self.flat.signal(isl.output_regs[0]).timing {
                Some(crate::FlatTiming::Dynamic { .. }) => "Dynamic",
                _ => "SingleCycle",
            };
            self.line(&format!(
                "// Fused {timing} pipeline island #{}: depth={}, eliminated_regs={}",
                isl.id,
                isl.depth,
                isl.internal_regs.len()
            ));
            self.line(&format!("struct PipeOut_{} {{", isl.id));
            self.indent += 1;
            for (slot, &oreg) in isl.output_regs.iter().enumerate() {
                let w = self.flat.signal(oreg).width;
                self.line(&format!("{} o{slot} = {{}};", cpp_type(w)));
            }
            self.indent -= 1;
            self.line("};");
            self.blank();
        }

        if !self.is_gpu() {
            // Embedded hosts capture diagnostics instead of exiting their process.
            self.line("bool neo_capture_assertions = false;");
            self.line("const char* neo_assertion_failure = nullptr;");
            for (i, ram) in self.flat.memories.iter().enumerate() {
                let ty = cpp_type(ram.width);
                let in_boundary = self
                    .active_partition_plan
                    .is_some_and(|pp| pp.boundary_sync_rams.contains(&i));
                self.line(&format!("struct Memory_{i} {{"));
                if ram_is_inline(ram) {
                    self.line(&format!("  std::array<{ty}, {}> words{{}};", ram.depth));
                } else {
                    self.line(&format!("  std::vector<{ty}> words;"));
                }
                if ram.synchronous && !in_boundary {
                    self.line(&format!("  std::array<{ty}, {}> q{{}};", ram.reads));
                }
                self.line("};");
            }
        }
    }

    pub(crate) fn emit_cpu_ctor_body(&mut self, all_islands: &[&PipelineIsland]) {
        if self.active_partition_plan.is_some() {
            self.part_ctx = PartitionEmitMode::Serial;
        }
        for (i, ram) in self.flat.memories.iter().enumerate() {
            let init = ram
                .initial
                .as_ref()
                .map(emit_const)
                .unwrap_or_else(|| format!("{}{{}}", cpp_type(ram.width)));
            let words = self.ram_words_expr(i);
            if ram_is_inline(ram) {
                self.line(&format!("{words}.fill({init});"));
            } else {
                self.line(&format!("{words}.assign({}, {init});", ram.depth));
            }
        }
        for isl in all_islands {
            self.line(&format!("init_pipe_{}(false);", isl.id));
        }
        self.emit_call_post_state_comb();
        self.part_ctx = PartitionEmitMode::None;
    }

    pub(crate) fn emit_cpu_dtor_and_mt_api(&mut self) {
        if self.options.enable_trace {
            self.line(&format!(
                "~{}() {{ close_neowave(); close_vcd(); }}",
                self.class_name
            ));
            self.line(&format!(
                "{}(const {}&) = delete; {}& operator=(const {}&) = delete;",
                self.class_name, self.class_name, self.class_name, self.class_name
            ));
        } else if self.is_mt() {
            self.line(&format!(
                "{}(const {}&) = delete; {}& operator=(const {}&) = delete;",
                self.class_name, self.class_name, self.class_name, self.class_name
            ));
            self.line(&format!(
                "{}({}&&) noexcept = default; {}& operator=({}&&) noexcept = default;",
                self.class_name, self.class_name, self.class_name, self.class_name
            ));
        }
        if self.is_mt() {
            self.line("void set_threads(uint32_t t) noexcept {");
            self.line("  const uint32_t nt = (t < 1u) ? 1u : t;");
            self.line("  if (nt != mt_threads_) { mt_threads_ = nt; mt_pool_.reset(); }");
            self.line("}");
            self.line("uint32_t threads() const noexcept { return mt_threads_; }");
        }
    }

    pub(crate) fn emit_single_clock_convenience_aliases(&mut self) {
        if self.flat.clocks.len() == 1 {
            let clk = &self.flat.clocks[0];
            let dom = &self.analyzed.domains[0];
            let cname = cpp_ident(&clk.name);
            if self.is_gpu() {
                self.line(&format!(
                    "NEO_GPU_HD NEO_GPU_INLINE void step(const Inputs& _in, Outputs& _out) noexcept {{ step_{cname}(_in, _out); }}"
                ));
                if clk.reset_port_name.is_some() {
                    self.line(&format!(
                        "NEO_GPU_HD NEO_GPU_INLINE void step_reset(const Inputs& _in, Outputs& _out) noexcept {{ step_{cname}_reset(_in, _out); }}"
                    ));
                    self.line(&format!(
                        "NEO_GPU_HD NEO_GPU_INLINE void step_checked(const Inputs& _in, Outputs& _out) noexcept {{ step_{cname}_checked(_in, _out); }}"
                    ));
                    if self.has_async_reset(clk, dom) {
                        self.line(&format!(
                            "NEO_GPU_HD NEO_GPU_INLINE void apply_async_reset(Outputs& _out) noexcept {{ apply_async_reset_{cname}(_out); }}"
                        ));
                    }
                } else {
                    self.line(&format!(
                        "NEO_GPU_HD NEO_GPU_INLINE void step_checked(const Inputs& _in, Outputs& _out) noexcept {{ step_{cname}(_in, _out); }}"
                    ));
                }
                if self.fused_run_eligible() {
                    self.line(&format!(
                        "template <class IO> NEO_GPU_HD NEO_GPU_INLINE uint64_t run(Inputs _in, Outputs& _out, IO&& io, uint64_t n) noexcept {{ return run_{cname}(_in, _out, io, n); }}"
                    ));
                }
                self.blank();
            } else {
                self.line(&format!(
                    "inline void step() noexcept {{ step_{cname}(); }}"
                ));
                if clk.reset_port_name.is_some() {
                    self.line(&format!(
                        "inline void step_reset() noexcept {{ step_{cname}_reset(); }}"
                    ));
                    self.line(&format!(
                        "inline void step_checked() noexcept {{ step_{cname}_checked(); }}"
                    ));
                    if self.has_async_reset(clk, dom) {
                        self.line(&format!(
                            "inline void apply_async_reset() noexcept {{ apply_async_reset_{cname}(); }}"
                        ));
                    }
                } else {
                    self.line(&format!(
                        "inline void step_checked() noexcept {{ step_{cname}(); }}"
                    ));
                }
                self.line(&format!(
                    "inline void step_batch(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{ step_batch_{cname}(in, out, n); }}"
                ));
                if self.fused_run_eligible() {
                    self.line(&format!(
                        "template <class IO> [[gnu::always_inline]] inline uint64_t run(IO&& io, uint64_t n) noexcept {{ return run_{cname}(io, n); }}"
                    ));
                }
                let soa_params = self.soa_param_list();
                let soa_args = self.soa_arg_list();
                self.line(&format!(
                    "inline void step_batch_soa({soa_params}) noexcept {{ step_batch_{cname}_soa({soa_args}); }}"
                ));
                self.blank();
            }
        }
    }

    pub(crate) fn emit_private_state_fields(&mut self, domains: &[ClockDomainAnalysis]) {
        if let Some(pp) = self.active_partition_plan {
            let dom = &domains[0];
            self.line("// --- RepCut partitioned intra-cycle state ---");
            for part in &pp.partitions {
                let k = part.id;
                self.line(&format!("struct alignas(64) PartState_{k} {{"));
                self.indent += 1;
                let mut has_fields = false;
                for &mi in &part.memories {
                    has_fields = true;
                    self.line(&format!("Memory_{mi} ram_{mi};"));
                }
                for &r in &part.private_regs {
                    has_fields = true;
                    let rname = &self.sig_names[r.0 as usize];
                    if let Some(&ua) = self.unpacked_arrays.get(&r) {
                        self.line(&format!(
                            "std::array<{}, {}> r_{rname} = {{}};",
                            cpp_type(ua.elem_w),
                            ua.count
                        ));
                    } else {
                        let w = self.flat.signal(r).width;
                        self.line(&format!("{} r_{rname} = {{}};", cpp_type(w)));
                    }
                }
                for &ii in &part.islands {
                    has_fields = true;
                    let isl = &dom.fused_islands[ii];
                    self.line(&format!(
                        "PipeOut_{} pipe_ring_{}[{}] = {{}};",
                        isl.id, isl.id, isl.depth
                    ));
                    self.line(&format!("uint32_t pipe_head_{} = 0;", isl.id));
                }
                if !part.assertions.is_empty() {
                    has_fields = true;
                    self.line("const char* assert_fail = nullptr;");
                    self.line("uint32_t assert_idx = ~0u;");
                }
                if !has_fields {
                    self.line("uint8_t _dummy = 0;");
                }
                self.indent -= 1;
                self.line(&format!("}} part_{k}_;"));
                if !part.owned_outputs.is_empty() {
                    self.line(&format!("struct alignas(64) PartOut_{k} {{"));
                    self.indent += 1;
                    for &osig in &part.owned_outputs {
                        let fs = self.flat.signal(osig);
                        self.line(&format!(
                            "{} {} = {{}};",
                            cpp_type(fs.width),
                            cpp_ident(&fs.name)
                        ));
                    }
                    self.indent -= 1;
                    self.line(&format!("}} part_out_{k}_;"));
                }
            }
            self.line("struct BoundaryBank {");
            self.indent += 1;
            let mut any_owner = false;
            for part in &pp.partitions {
                let k = part.id;
                let b_mems: Vec<usize> = part
                    .memories
                    .iter()
                    .copied()
                    .filter(|mi| pp.boundary_sync_rams.contains(mi))
                    .collect();
                let b_isls: Vec<&PipelineIsland> = part
                    .islands
                    .iter()
                    .map(|&ii| &dom.fused_islands[ii])
                    .filter(|isl| pp.boundary_islands.contains(&isl.id))
                    .collect();
                if part.boundary_regs.is_empty() && b_mems.is_empty() && b_isls.is_empty() {
                    continue;
                }
                any_owner = true;
                self.line(&format!("struct alignas(64) Owner{k} {{"));
                self.indent += 1;
                for &r in &part.boundary_regs {
                    let rname = &self.sig_names[r.0 as usize];
                    if let Some(&ua) = self.unpacked_arrays.get(&r) {
                        self.line(&format!(
                            "std::array<{}, {}> r_{rname} = {{}};",
                            cpp_type(ua.elem_w),
                            ua.count
                        ));
                    } else {
                        let w = self.flat.signal(r).width;
                        self.line(&format!("{} r_{rname} = {{}};", cpp_type(w)));
                    }
                }
                for mi in b_mems {
                    let ram = &self.flat.memories[mi];
                    self.line(&format!(
                        "std::array<{}, {}> ram_q_{mi}{{}};",
                        cpp_type(ram.width),
                        ram.reads
                    ));
                }
                for isl in b_isls {
                    self.line(&format!("PipeOut_{} pipe_out_{}{{}};", isl.id, isl.id));
                }
                self.indent -= 1;
                self.line(&format!("}} p{k};"));
            }
            if !any_owner {
                self.line("uint8_t _dummy = 0;");
            }
            self.indent -= 1;
            self.line("};");
            self.line("BoundaryBank boundary_[2];");
            self.line("uint32_t parity_ = 0;");
        } else {
            let align_domains = self.is_mt() && self.clock_indep.all_independent;
            for tpl in &self.flat.submodules {
                if tpl.has_clock && tpl.instance_count > 0 {
                    self.line(&format!(
                        "{} sub_{}_[{}];",
                        tpl.cpp_name, tpl.id, tpl.instance_count
                    ));
                }
            }
            for i in 0..self.flat.memories.len() {
                if align_domains {
                    self.line(&format!("alignas(64) Memory_{i} ram_{i};"));
                } else {
                    self.line(&format!("Memory_{i} ram_{i};"));
                }
            }
            for dom in domains {
                let clk = &self.flat.clocks[dom.clock.0 as usize];
                self.line(&format!("// --- Clock domain `{}` state ---", clk.name));
                let mut need_dom_align = align_domains;
                for &r in &dom.stateful_regs {
                    let rname = &self.sig_names[r.0 as usize];
                    let align_pfx = if need_dom_align {
                        need_dom_align = false;
                        "alignas(64) "
                    } else {
                        ""
                    };
                    if let Some(&ua) = self.unpacked_arrays.get(&r) {
                        self.line(&format!(
                            "{align_pfx}std::array<{}, {}> r_{rname} = {{}};",
                            cpp_type(ua.elem_w),
                            ua.count
                        ));
                    } else {
                        let w = self.flat.signal(r).width;
                        self.line(&format!("{align_pfx}{} r_{rname} = {{}};", cpp_type(w)));
                    }
                }
                for isl in &dom.fused_islands {
                    self.line(&format!(
                        "alignas(64) PipeOut_{} pipe_ring_{}[{}] = {{}};",
                        isl.id, isl.id, isl.depth
                    ));
                    self.line(&format!("uint32_t pipe_head_{} = 0;", isl.id));
                }
            }
        }
        if self.use_state_cache && !self.analyzed.cached_state_wires.is_empty() {
            self.line("// --- Cached state-only combinational wires ---");
            for &wsig in &self.analyzed.cached_state_wires {
                let w = self.flat.signal(wsig).width;
                self.line(&format!(
                    "{} c_{} = {{}};",
                    cpp_type(w),
                    self.sig_names[wsig.0 as usize]
                ));
            }
        }
        if self.options.enable_trace {
            self.line("// --- Waveform trace mirror wires & file handles ---");
            let mut tw_list: Vec<FlatSigId> = self.traced_wires.iter().copied().collect();
            tw_list.sort();
            for wsig in tw_list {
                let w = self.flat.signal(wsig).width;
                self.line(&format!(
                    "{} tw_{} = {{}};",
                    cpp_type(w),
                    self.sig_names[wsig.0 as usize]
                ));
            }
            self.line("std::FILE* nw_fp_ = nullptr;");
            self.line("std::FILE* vcd_fp_ = nullptr;");
            self.line("std::vector<std::string> last_nw_hex_;");
            self.line("std::vector<std::string> cur_nw_hex_;");
            self.line("std::vector<std::string> last_vcd_bin_;");
            self.line("std::vector<std::string> cur_vcd_bin_;");
        }
        if self.is_mt() {
            let has_open_loop = self
                .analyzed
                .domains
                .iter()
                .any(|d| matches!(d.batch_strategy, BatchStrategy::OpenLoopVectorized { .. }));
            let pool_threads_expr = if !has_open_loop
                && let Some(pp) = self.active_partition_plan
            {
                format!("std::min(mt_threads_, {}u)", pp.partitions.len())
            } else {
                "mt_threads_".to_string()
            };
            self.line("// --- Multicore WorkerPool runtime ---");
            self.line("neo_sim::WorkerPool* ensure_pool() const noexcept {");
            self.line(&format!(
                "  if (!mt_pool_) mt_pool_ = std::make_unique<neo_sim::WorkerPool>({pool_threads_expr});"
            ));
            self.line("  return mt_pool_.get();");
            self.line("}");
            self.line("uint32_t mt_threads_ = kDefaultThreads;");
            self.line("mutable std::unique_ptr<neo_sim::WorkerPool> mt_pool_;");
        }
    }

    fn emit_sim_class(&mut self) -> Result<(), SimError> {
        self.emit_class_header_open();
        let all_islands = self.sorted_islands();

        // 4. Constructor: zero-init + prefill all fused rings + eval_comb (or thin handle ctors on GPU).
        if self.is_gpu() {
            self.line(&format!(
                "NEO_GPU_HD {}() noexcept = default;",
                self.class_name
            ));
            self.line(&format!(
                "NEO_GPU_HD {}(WarpTile* tile, uint32_t lane) noexcept : _tile(tile), _lane(lane) {{}}",
                self.class_name
            ));
            self.blank();
            self.line("NEO_GPU_HD void init_all_pipes() noexcept {");
            self.indent += 1;
            for isl in &all_islands {
                self.line(&format!("init_pipe_{}(false);", isl.id));
            }
            self.indent -= 1;
            self.line("}");
        } else {
            self.line(&format!("{}() noexcept {{", self.class_name));
            self.indent += 1;
            self.emit_cpu_ctor_body(&all_islands);
            self.indent -= 1;
            self.line("}");
            self.emit_cpu_dtor_and_mt_api();
        }
        self.blank();

        // 5. Pure stateless fused pipeline evaluators `eval_pipe_k(...)`.
        let cg_threads = resolve_codegen_threads(self.options.codegen_threads);
        let island_outputs = run_parallel(all_islands, cg_threads, |isl| {
            let mut sub = CppEmitter::sub(self.shared, self.indent);
            if sub.is_gpu() {
                let id = isl.id;
                sub.line(&format!(
                    "NEO_GPU_HD NEO_GPU_INLINE PipeOut_{id} load_pipe_ring_{id}(uint32_t idx) const noexcept {{"
                ));
                sub.indent += 1;
                sub.line(&format!("PipeOut_{id} _po{{}};"));
                for (slot, _) in isl.output_regs.iter().enumerate() {
                    sub.line(&format!(
                        "_po.o{slot} = _tile->pipe_ring_{id}.get_o{slot}(idx, _lane);"
                    ));
                }
                sub.line("return _po;");
                sub.indent -= 1;
                sub.line("}");
                sub.blank();

                sub.line(&format!(
                    "NEO_GPU_HD NEO_GPU_INLINE static void store_pipe_ring_{id}(WarpTile* NEO_GPU_RESTRICT _tile, uint32_t _lane, uint32_t idx, const PipeOut_{id}& _po) noexcept {{"
                ));
                sub.indent += 1;
                for (slot, _) in isl.output_regs.iter().enumerate() {
                    sub.line(&format!(
                        "_tile->pipe_ring_{id}.set_o{slot}(idx, _lane, _po.o{slot});"
                    ));
                }
                sub.indent -= 1;
                sub.line("}");
                sub.line(&format!(
                    "NEO_GPU_HD NEO_GPU_INLINE void store_pipe_ring_{id}(uint32_t idx, const PipeOut_{id}& _po) noexcept {{"
                ));
                sub.indent += 1;
                sub.line(&format!("store_pipe_ring_{id}(_tile, _lane, idx, _po);"));
                sub.indent -= 1;
                sub.line("}");
                sub.blank();
            }
            sub.emit_eval_pipe(isl)?;
            sub.blank();
            sub.emit_init_pipe(isl)?;
            sub.blank();
            Ok(sub.out)
        })?;
        for out in island_outputs {
            self.out.push_str(&out);
        }

        let domains = self.analyzed.domains.clone();
        if self.is_gpu()
            && let Some((isl_id, _)) = gpu::is_open_loop_gpu_eligible(self.flat, self.analyzed)
            && let Some(isl) = domains[0].fused_islands.iter().find(|i| i.id == isl_id)
        {
            self.emit_pipe_out_to_outputs_helper(isl, &domains[0])?;
            self.blank();
        }
        let steady_plans: Vec<Option<DomainSteadyPlan>> =
            run_parallel(domains.iter().collect(), cg_threads, |dom| {
                if self
                    .active_partition_plan
                    .is_some_and(|pp| pp.clock == dom.clock)
                {
                    return Ok(None);
                }
                let sub = CppEmitter::sub(self.shared, 0);
                Ok(Some(sub.plan_domain_steady_state(dom)))
            })?;

        // 6. `eval_state_comb()` (if caching enabled) and `eval_comb()`.
        if self.is_gpu() {
            self.gpu_port_prefix = true;
        }
        if self.use_state_cache {
            let shared_c_guards = self.compute_eval_state_cached_guards(&domains, &steady_plans);
            self.emit_eval_state_comb(shared_c_guards.as_ref())?;
            self.blank();
        }
        self.emit_eval_comb()?;
        self.blank();

        // 7. Per-clock stepping methods: `step_<clk>()`, `step_<clk>_reset()`, `step_<clk>_checked()`,
        //    `apply_async_reset_<clk>()`, `step_batch_<clk>()`, `step_batch_<clk>_soa()`.
        if !self.is_gpu() && domains.len() >= 2 && cg_threads > 1 {
            let dom_count = domains.len();
            let inner_threads = (cg_threads / dom_count).max(1);
            let dom_items: Vec<(usize, &ClockDomainAnalysis, &Option<DomainSteadyPlan>)> = domains
                .iter()
                .zip(steady_plans.iter())
                .enumerate()
                .map(|(di, (d, sp))| (di, d, sp))
                .collect();
            let dom_outputs = run_parallel(dom_items, cg_threads, |(dom_idx, dom, steady_plan)| {
                let clk = &self.flat.clocks[dom.clock.0 as usize];
                let mut sub = CppEmitter::sub(self.shared, self.indent);
                sub.emit_clock_methods_with_threads(
                    dom_idx,
                    clk,
                    dom,
                    steady_plan,
                    inner_threads,
                )?;
                sub.blank();
                Ok(sub.out)
            })?;
            for out in dom_outputs {
                self.out.push_str(&out);
            }
        } else {
            for (dom_idx, (dom, steady_plan)) in domains.iter().zip(steady_plans.iter()).enumerate() {
                let clk = &self.flat.clocks[dom.clock.0 as usize];
                self.emit_clock_methods_with_threads(dom_idx, clk, dom, steady_plan, cg_threads)?;
                self.blank();
            }
        }
        if self.is_mt() && self.clock_indep.all_independent {
            self.emit_multi_clock_parallel_methods(&domains)?;
            self.blank();
        }

        // 8. Convenience un-suffixed aliases when there is a single clock domain.
        self.emit_single_clock_convenience_aliases();
        self.gpu_port_prefix = false;

        // 8b. Waveform tracing & state snapshot API (only when `enable_trace` is set).
        if self.options.enable_trace {
            self.emit_trace_methods(&domains)?;
            self.blank();
        }

        // 9. Private state: per-clock-domain registers and fused pipeline output ring buffers (CPU only; GPU state lives in WarpTile).
        if self.is_gpu() {
            self.indent -= 1;
            self.line("};");
            return Ok(());
        }

        // 9. Private state: per-clock-domain registers and fused pipeline output ring buffers.
        self.indent -= 1;
        self.line("private:");
        self.indent += 1;
        self.emit_private_state_fields(&domains);

        self.indent -= 1;
        self.line("};");
        Ok(())
    }

    pub(crate) fn eval_pipe_param_list(&self, isl: &PipelineIsland) -> String {
        let params: Vec<String> = isl
            .input_signals
            .iter()
            .enumerate()
            .map(|(i, &sig)| {
                let w = self.flat.signal(sig).width;
                if self.is_gpu() {
                    format!("{} in_{i}", cpp_type(w))
                } else {
                    format!("neo_sim::param_t<{w}> in_{i}")
                }
            })
            .collect();
        params.join(", ")
    }

    pub(crate) fn emit_eval_pipe_body(&mut self, isl: &PipelineIsland) -> Result<(), SimError> {
        let mut locals: HashMap<FlatSigId, String> = HashMap::new();
        for (i, &sig) in isl.input_signals.iter().enumerate() {
            locals.insert(sig, format!("in_{i}"));
        }

        // Emit stages 0 .. depth - 1 sequentially using local C++ registers!
        for (s_idx, stage) in isl.stages.iter().enumerate() {
            self.line(&format!("// Stage {s_idx} (offset {})", stage.offset));
            // Declare local wires driven by this stage's comb_nodes (if not already declared).
            let mut stage_comb_wires = Vec::new();
            for &cnode in &stage.comb_nodes {
                collect_comb_node_written_sigs(cnode, self.flat, &mut stage_comb_wires);
            }
            stage_comb_wires.sort();
            stage_comb_wires.dedup();
            for wsig in stage_comb_wires {
                if let std::collections::hash_map::Entry::Vacant(slot) = locals.entry(wsig) {
                    let w = self.flat.signal(wsig).width;
                    let vname = format!("s{s_idx}_w_{}", self.sig_names[wsig.0 as usize]);
                    self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                    slot.insert(vname);
                }
            }
            // Emit this stage's comb_nodes.
            for &cnode in &stage.comb_nodes {
                let scope = ReadScope::PureLocal { locals: &locals };
                self.emit_comb_node(cnode, &scope, &locals)?;
            }

            // Declare local register outputs for this stage (computed from previous stage's locals!).
            let mut next_stage_reg_vars: HashMap<FlatSigId, String> = HashMap::new();
            for &reg in &stage.regs {
                let w = self.flat.signal(reg).width;
                let vname = format!("s{s_idx}_r_{}", self.sig_names[reg.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                next_stage_reg_vars.insert(reg, vname);
            }
            // Emit this stage's seq_stmts writing into `next_stage_reg_vars` while reading `locals`.
            let read_scope = ReadScope::PureLocal { locals: &locals };
            self.emit_stmts(&stage.seq_stmts, &read_scope, &next_stage_reg_vars)?;

            // Expose this stage's regs to stage `s_idx + 1`.
            for (reg, vname) in next_stage_reg_vars {
                locals.insert(reg, vname);
            }
        }

        // Pack final stage registers into `PipeOut_k`.
        self.line(&format!("PipeOut_{} _ret{{}};", isl.id));
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            let vname = &locals[&oreg];
            self.line(&format!("_ret.o{slot} = {vname};"));
        }
        self.line("return _ret;");
        Ok(())
    }

    pub(crate) fn emit_eval_pipe_invalid_guard_header(
        &mut self,
        isl: &PipelineIsland,
        guard: &crate::analysis::InvalidGuard,
        param_str: &str,
    ) {
        self.line(&format!(
            "// Statically proved valid-guard: in_{}[{}:0] == {} => constant output (skips all {} stages!)",
            guard.input_idx,
            guard.tag_width - 1,
            guard.invalid_tag,
            isl.depth
        ));
        let hd_pfx = self.hd_prefix();
        self.line(&format!(
            "{hd_pfx}static constexpr PipeOut_{} invalid_pipe_out_{}() noexcept {{",
            isl.id, isl.id
        ));
        self.indent += 1;
        self.line(&format!("PipeOut_{} _inv{{}};", isl.id));
        for (slot, c) in guard.output_consts.iter().enumerate() {
            self.line(&format!("_inv.o{slot} = {};", emit_const(c)));
        }
        self.line("return _inv;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        let in_w = self.flat.signal(guard.input_sig).width;
        let call_args: Vec<String> = (0..isl.input_signals.len())
            .map(|i| format!("in_{i}"))
            .collect();
        let inline_pfx = self.inline_prefix();
        if self.is_gpu() {
            self.line(&format!(
                "{inline_pfx}static PipeOut_{} eval_pipe_{}({param_str}) noexcept {{",
                isl.id, isl.id
            ));
        } else {
            self.line(&format!(
                "{inline_pfx}PipeOut_{} eval_pipe_{}({param_str}) const noexcept {{",
                isl.id, isl.id
            ));
        }
        self.indent += 1;
        self.line(&format!(
            "if (neo_sim::slice<{in_w}, {}, 0>(in_{}) == {}ULL) return invalid_pipe_out_{}();",
            guard.tag_width - 1,
            guard.input_idx,
            guard.invalid_tag,
            isl.id
        ));
        self.line(&format!(
            "return eval_pipe_{}_raw({});",
            isl.id,
            call_args.join(", ")
        ));
        self.indent -= 1;
        self.line("}");
    }

    pub(crate) fn emit_eval_pipe(&mut self, isl: &PipelineIsland) -> Result<(), SimError> {
        let param_str = self.eval_pipe_param_list(isl);
        let raw_name = if isl.invalid_guard.is_some() {
            format!("eval_pipe_{}_raw", isl.id)
        } else {
            format!("eval_pipe_{}", isl.id)
        };
        let inline_pfx = self.inline_prefix();
        if self.is_gpu() {
            self.line(&format!(
                "{inline_pfx}static PipeOut_{} {raw_name}({param_str}) noexcept {{",
                isl.id,
            ));
        } else {
            self.line(&format!(
                "{inline_pfx}PipeOut_{} {raw_name}({param_str}) const noexcept {{",
                isl.id,
            ));
        }
        self.indent += 1;
        self.emit_eval_pipe_body(isl)?;
        self.indent -= 1;
        self.line("}");

        // If an Option(T)/union InvalidGuard was statically proved, emit the constant
        // invalid output helper + short-circuiting wrapper `eval_pipe_k(...)`!
        if let Some(ref guard) = isl.invalid_guard {
            self.blank();
            self.emit_eval_pipe_invalid_guard_header(isl, guard, &param_str);
        }
        Ok(())
    }

    pub(crate) fn emit_init_pipe_body(&mut self, isl: &PipelineIsland) -> Result<(), SimError> {
        self.line("(void)from_reset;");

        // Declare local stage register state `s_k` initialized to 0 (or reset constants).
        let mut reg_vars: HashMap<FlatSigId, String> = HashMap::new();
        for (s_idx, stage) in isl.stages.iter().enumerate() {
            for &reg in &stage.regs {
                let w = self.flat.signal(reg).width;
                let vname = format!("st{s_idx}_{}", self.sig_names[reg.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                reg_vars.insert(reg, vname);
            }
        }
        if isl.reset_policy == IslandResetPolicy::AllConstReset {
            self.line("if (from_reset) {");
            self.indent += 1;
            let empty = HashMap::new();
            let scope = ReadScope::PureLocal { locals: &empty };
            for stage in &isl.stages {
                self.emit_stmts(&stage.reset_stmts, &scope, &reg_vars)?;
            }
            self.indent -= 1;
            self.line("}");
        }

        // Slot 0 = initial/reset value of final stage.
        let ring_expr = self.pipe_ring_expr(isl.id);
        let head_expr = self.pipe_head_expr(isl.id);
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            if self.is_gpu() {
                self.line(&format!(
                    "_tile->pipe_ring_{}.set_o{slot}(0u, _lane, {});",
                    isl.id, reg_vars[&oreg]
                ));
            } else {
                self.line(&format!("{ring_expr}[0].o{slot} = {};", reg_vars[&oreg]));
            }
        }

        // For age = 1 .. depth - 1: advance stages depth-1 down to 1 in reverse order.
        // Depth 2 emits one unrolled warmup block; depth >= 3 loops to avoid O(L^2) code bloat.
        if isl.depth == 2 {
            self.line("// Warmup cycle 1");
            self.line("{");
            self.indent += 1;
            self.emit_init_pipe_warmup_step(isl, &reg_vars, "1u", "1", &ring_expr)?;
            self.indent -= 1;
            self.line("}");
        } else if isl.depth >= 3 {
            self.line(&format!(
                "for (uint32_t _age = 1u; _age < {}u; ++_age) {{",
                isl.depth
            ));
            self.indent += 1;
            self.emit_init_pipe_warmup_step(isl, &reg_vars, "_age", "_age", &ring_expr)?;
            self.indent -= 1;
            self.line("}");
        }

        if self.is_gpu() {
            self.line(&format!("_tile->pipe_head_{}.v[_lane] = 0u;", isl.id));
        } else {
            self.line(&format!("{head_expr} = 0;"));
            if let Some(pp) = self.active_partition_plan
                && pp.boundary_islands.contains(&isl.id)
                && let Some(&k) = pp.island_owner.get(&isl.id)
            {
                self.line(&format!(
                    "boundary_[parity_].p{k}.pipe_out_{} = {ring_expr}[0];",
                    isl.id
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn emit_init_pipe(&mut self, isl: &PipelineIsland) -> Result<(), SimError> {
        let hd_pfx = self.hd_prefix();
        self.line(&format!(
            "{hd_pfx}void init_pipe_{}(bool from_reset) noexcept {{",
            isl.id
        ));
        self.indent += 1;
        self.emit_init_pipe_body(isl)?;
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_init_pipe_warmup_step(
        &mut self,
        isl: &PipelineIsland,
        reg_vars: &HashMap<FlatSigId, String>,
        gpu_age_expr: &str,
        cpu_age_expr: &str,
        ring_expr: &str,
    ) -> Result<(), SimError> {
        for s_idx in (1..isl.depth).rev() {
            let stage = &isl.stages[s_idx];
            // Compute comb_nodes for stage `s_idx` into fresh locals.
            let mut locals = reg_vars.clone();
            let mut stage_wires = Vec::new();
            for &cnode in &stage.comb_nodes {
                collect_comb_node_written_sigs(cnode, self.flat, &mut stage_wires);
            }
            stage_wires.sort();
            stage_wires.dedup();
            for wsig in stage_wires {
                if let std::collections::hash_map::Entry::Vacant(slot) = locals.entry(wsig) {
                    let w = self.flat.signal(wsig).width;
                    let vname = format!("w_{s_idx}_{}", self.sig_names[wsig.0 as usize]);
                    self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                    slot.insert(vname);
                }
            }
            for &cnode in &stage.comb_nodes {
                let scope = ReadScope::PureLocal { locals: &locals };
                self.emit_comb_node(cnode, &scope, &locals)?;
            }
            let read_scope = ReadScope::PureLocal { locals: &locals };
            self.emit_stmts(&stage.seq_stmts, &read_scope, reg_vars)?;
        }
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            if self.is_gpu() {
                self.line(&format!(
                    "_tile->pipe_ring_{}.set_o{slot}({gpu_age_expr}, _lane, {});",
                    isl.id, reg_vars[&oreg]
                ));
            } else {
                self.line(&format!(
                    "{ring_expr}[{cpu_age_expr}].o{slot} = {};",
                    reg_vars[&oreg]
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn emit_call_post_state_comb(&mut self) {
        if self.is_gpu() {
            if self.use_state_cache {
                self.line("eval_state_comb(_tile, _lane, _out);");
                if !self.analyzed.input_output_comb_nodes.is_empty() {
                    self.line("eval_comb(_in, _out);");
                }
            } else {
                self.line("eval_comb(_in, _out);");
            }
        } else if self.use_state_cache {
            self.line("eval_state_comb();");
            if !self.analyzed.input_output_comb_nodes.is_empty() {
                self.line("eval_comb();");
            }
        } else {
            self.line("eval_comb();");
        }
    }

    fn emit_eval_state_comb(
        &mut self,
        cached_wire_guards: Option<&HashMap<FlatSigId, HashSet<FlatSigId>>>,
    ) -> Result<(), SimError> {
        if self.is_gpu() {
            self.line("NEO_GPU_HD static void eval_state_comb(WarpTile* NEO_GPU_RESTRICT _tile, uint32_t _lane, Outputs& _out) noexcept {");
        } else {
            self.line("void eval_state_comb() noexcept {");
        }
        self.indent += 1;
        self.emit_eval_state_comb_body(false, cached_wire_guards)?;
        self.indent -= 1;
        self.line("}");
        if self.is_gpu() {
            self.line("NEO_GPU_HD NEO_GPU_INLINE void eval_state_comb(Outputs& _out) noexcept {");
            self.indent += 1;
            self.line("eval_state_comb(_tile, _lane, _out);");
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    pub(crate) fn compute_eval_state_cached_guards(
        &self,
        domains: &[ClockDomainAnalysis],
        steady_plans: &[Option<DomainSteadyPlan>],
    ) -> Option<HashMap<FlatSigId, HashSet<FlatSigId>>> {
        if !self.use_state_cache
            || !self.analyzed.input_output_comb_nodes.is_empty()
            || self.flat.clocks.len() != 1
            || domains.is_empty()
        {
            return None;
        }
        let dom = &domains[0];
        let trivial_delay_in_large_domain = dom.stateful_regs.len() >= 8
            && !dom.fused_islands.iter().any(island_has_comb_work);
        if matches!(dom.batch_strategy, BatchStrategy::ClosedLoopSuperStep { .. })
            && !trivial_delay_in_large_domain
        {
            return None;
        }
        let steady_plan0 = steady_plans[0].as_ref()?;
        let mut shared = steady_plan0.cached_wire_guards.clone();
        if self.flat.clocks[0].reset_port_name.is_some() {
            let (
                _pre_nodes,
                avail_w,
                _avail_o,
                _opt_rst,
                opt_unrst,
                _uncond,
                _extra,
                reset_gp,
                wire_defs,
                _eff_shadows,
                _reset_assert_plan,
            ) = self.prepare_domain_step_plan(dom, true);
            let mut reset_seq_reads = HashSet::new();
            let empty_regs = HashSet::new();
            let mut reset_tracker = SeqMutTracker::new(&empty_regs, &empty_regs);
            collect_seq_emitted_reads(
                &opt_unrst,
                &wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                &avail_w,
                &mut reset_tracker,
                &mut reset_seq_reads,
            );
            let reset_wire_closure = self.collect_wire_def_closure(&reset_seq_reads, &wire_defs);
            shared.retain(|sig, gs| {
                if let Some(rgs) = reset_gp.external_sig_guards.get(sig) {
                    gs.retain(|g| rgs.contains(g));
                    !gs.is_empty()
                } else {
                    !reset_wire_closure.contains(sig)
                }
            });
        }
        Some(shared)
    }

    /// Emits the statements of `eval_state_comb()`. With `as_locals`, output ports and cached
    /// `c_*` wires are declared as block-local variables that shadow the members of the same
    /// name, so the fused `run_<clk>()` loop keeps them in registers and drops unread outputs.
    pub(crate) fn emit_eval_state_comb_body(
        &mut self,
        as_locals: bool,
        cached_wire_guards: Option<&HashMap<FlatSigId, HashSet<FlatSigId>>>,
    ) -> Result<(), SimError> {
        #[derive(Copy, Clone)]
        enum EvalItem {
            Node(CombNode),
            Loop(usize),
            SliceMux(usize),
        }

        let nodes = self.analyzed.state_output_comb_nodes.clone();
        let mut external_live: HashSet<FlatSigId> = self.cached_state_wire_set.clone();
        for p in &self.data_outputs {
            external_live.insert(p.signal);
        }
        let sparse_loops = find_sparse_comb_loops(&nodes, &external_live, self.flat);
        let mut all_absorbed: HashSet<CombNode> = HashSet::new();
        for lp in &sparse_loops {
            all_absorbed.extend(lp.absorbed_nodes.iter().copied());
        }
        let remaining_nodes: Vec<CombNode> = nodes
            .iter()
            .copied()
            .filter(|n| !all_absorbed.contains(n))
            .collect();

        // Build demand-driven read seeds from data outputs, sparse loops, and cached `c_*` guards.
        let mut unconditional_reads: HashSet<FlatSigId> = HashSet::new();
        let mut extra_guarded_reads: Vec<(FlatSigId, HashSet<FlatSigId>)> = Vec::new();
        for p in &self.data_outputs {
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
        for &sig in &self.cached_state_wire_set {
            if let Some(gs) = cached_wire_guards.and_then(|m| m.get(&sig))
                && !gs.is_empty()
            {
                extra_guarded_reads.push((sig, gs.clone()));
            } else {
                unconditional_reads.insert(sig);
            }
        }

        let empty_wire_defs: WireDefs<'_> = WireDefs::default();
        let empty_set: HashSet<FlatSigId> = HashSet::new();
        let non_scalar_regs: HashSet<FlatSigId> = self.unpacked_arrays.keys().copied().collect();
        let guard_plan = plan_pre_seq_guards(
            &remaining_nodes,
            &[],
            &empty_wire_defs,
            &self.guaranteed_onehot,
            &unconditional_reads,
            &extra_guarded_reads,
            &empty_set,
            &empty_set,
            &non_scalar_regs,
            &empty_set,
            &empty_set,
            self.flat,
        );

        let live_set: HashSet<CombNode> = remaining_nodes
            .into_iter()
            .filter(|cnode| {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(*cnode, self.flat, &mut ws);
                ws.is_empty()
                    || ws.iter().any(|s| {
                        !guard_plan.dead_sigs.contains(s)
                            || external_live.contains(s)
                            || unconditional_reads.contains(s)
                    })
            })
            .collect();

        // Preserve original topological order when interleaving `SparseCombLoop`s with live nodes.
        let mut loops_at: HashMap<usize, Vec<usize>> = HashMap::new();
        for (li, lp) in sparse_loops.iter().enumerate() {
            loops_at.entry(lp.emit_at_index).or_default().push(li);
        }
        let mut items: Vec<EvalItem> = Vec::with_capacity(live_set.len() + sparse_loops.len());
        let mut sched_storage: Vec<(HashSet<FlatSigId>, Vec<FlatSigId>, &[FlatSigId])> =
            Vec::with_capacity(live_set.len() + sparse_loops.len());
        for (pos, &cnode) in nodes.iter().enumerate() {
            if live_set.contains(&cnode) {
                let mut reads = HashSet::new();
                collect_comb_node_read_sigs(cnode, self.flat, &mut reads);
                let mut writes = Vec::new();
                collect_comb_node_written(cnode, self.flat, &mut writes);
                let guards = guard_plan
                    .node_guards
                    .get(&cnode)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                items.push(EvalItem::Node(cnode));
                sched_storage.push((reads, writes, guards));
            }
            if let Some(lis) = loops_at.get(&pos) {
                for &li in lis {
                    let lp = &sparse_loops[li];
                    let writes: Vec<FlatSigId> = lp.targets.iter().map(|t| t.dst_sig).collect();
                    items.push(EvalItem::Loop(li));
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
        let scheduled_items: Vec<EvalItem> = scheduled_order.iter().map(|&i| items[i]).collect();

        let scheduled_nodes: Vec<CombNode> = scheduled_items
            .iter()
            .filter_map(|it| match *it {
                EvalItem::Node(n) => Some(n),
                EvalItem::Loop(_) | EvalItem::SliceMux(_) => None,
            })
            .collect();
        let mut case_ext_uses = external_live.clone();
        case_ext_uses.extend(unconditional_reads.iter().copied());
        case_ext_uses.extend(sparse_target_sigs.iter().copied());
        for lp in &sparse_loops {
            case_ext_uses.extend(lp.reads.iter().copied());
        }
        for gs in guard_plan.node_guards.values() {
            case_ext_uses.extend(gs.iter().copied());
        }
        let empty_skip = HashSet::new();
        let case_sinks =
            find_case_sinks(&scheduled_nodes, &case_ext_uses, &empty_skip, self.flat);

        let raw_visible_items: Vec<EvalItem> = scheduled_items
            .into_iter()
            .filter(|it| match *it {
                EvalItem::Node(n) => !case_sinks.sunk_nodes.contains(&n),
                EvalItem::Loop(_) | EvalItem::SliceMux(_) => true,
            })
            .collect();
        let raw_guards_per_pos: Vec<&[FlatSigId]> = raw_visible_items
            .iter()
            .map(|it| match *it {
                EvalItem::Node(n) => guard_plan
                    .node_guards
                    .get(&n)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                EvalItem::Loop(_) | EvalItem::SliceMux(_) => &[],
            })
            .collect();
        let case_children = build_case_children(&case_sinks);
        let (visible_items, guards_per_pos, slice_mux_updates) = collapse_comb_slice_mux_items(
            raw_visible_items,
            raw_guards_per_pos,
            |it| match it {
                EvalItem::Node(n) => Some(n),
                _ => None,
            },
            EvalItem::SliceMux,
            &case_children,
            self.flat,
            &self.unpacked_arrays,
        );

        let mut sig_positions: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut all_written_sigs: Vec<FlatSigId> = Vec::new();
        for (pos, &it) in visible_items.iter().enumerate() {
            match it {
                EvalItem::Node(cnode) => {
                    collect_case_subtree_positions(
                        cnode,
                        pos,
                        &case_children,
                        self.flat,
                        &HashMap::new(),
                        &HashMap::new(),
                        &mut sig_positions,
                        &mut all_written_sigs,
                    );
                }
                EvalItem::Loop(li) => {
                    let lp = &sparse_loops[li];
                    for &r in &lp.reads {
                        sig_positions.entry(r).or_default().push(pos);
                    }
                    for t in &lp.targets {
                        sig_positions.entry(t.dst_sig).or_default().push(pos);
                        all_written_sigs.push(t.dst_sig);
                    }
                }
                EvalItem::SliceMux(si) => {
                    collect_slice_mux_positions(
                        &slice_mux_updates[si],
                        pos,
                        &HashMap::new(),
                        &HashMap::new(),
                        &mut sig_positions,
                        &mut all_written_sigs,
                    );
                }
            }
        }
        all_written_sigs.sort();
        all_written_sigs.dedup();
        all_written_sigs.retain(|s| self.flat.signal(*s).width > 0);

        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut anchored_wire_decls: BTreeMap<(usize, usize), Vec<FlatSigId>> = BTreeMap::new();
        let mut anchored_c_zero_inits: BTreeMap<(usize, usize), Vec<FlatSigId>> = BTreeMap::new();

        let mut alias_nodes: HashSet<CombNode> = HashSet::new();
        let mut alias_exprs: HashMap<FlatSigId, String> = HashMap::new();
        let guard_span = GuardSpanIndex::build(&guards_per_pos);
        if self.is_gpu() || !self.options.enable_trace {
            let depth0_set: HashSet<FlatSigId> = all_written_sigs
                .iter()
                .copied()
                .filter(|&sig| {
                    let fs = self.flat.signal(sig);
                    fs.kind == SignalKind::Wire
                        && !self.cached_state_wire_set.contains(&sig)
                        && !sparse_target_sigs.contains(&sig)
                        && (case_ext_uses.contains(&sig)
                            || guard_span.span_lcp(sig_positions.get(&sig)).is_none())
                })
                .collect();
            let item_nodes: Vec<Option<CombNode>> = visible_items
                .iter()
                .map(|it| match *it {
                    EvalItem::Node(n) => Some(n),
                    EvalItem::Loop(_) | EvalItem::SliceMux(_) => None,
                })
                .collect();
            let mut extra_writes: HashMap<usize, Vec<FlatSigId>> = HashMap::new();
            for (pos, &it) in visible_items.iter().enumerate() {
                match it {
                    EvalItem::Loop(li) => {
                        extra_writes.insert(
                            pos,
                            sparse_loops[li].targets.iter().map(|t| t.dst_sig).collect(),
                        );
                    }
                    EvalItem::SliceMux(si) => {
                        extra_writes.insert(pos, vec![slice_mux_updates[si].dst_sig]);
                    }
                    EvalItem::Node(_) => {}
                }
            }
            let empty_overrides = HashMap::new();
            let alias_plan = self.plan_gpu_wide_wire_aliases(
                &item_nodes,
                &extra_writes,
                &guards_per_pos,
                &case_children,
                &sig_positions,
                &depth0_set,
                &sparse_target_sigs,
                as_locals,
                &empty_overrides,
                false,
                false,
            );
            alias_nodes = alias_plan.alias_nodes;
            alias_exprs = alias_plan.alias_exprs;
            all_written_sigs.retain(|s| !alias_exprs.contains_key(s));
        }

        let first_access = build_first_access_map(&sig_positions, &guards_per_pos);
        let mut gpu_depth0_wires: Vec<FlatSigId> = Vec::new();
        for &sig in &all_written_sigs {
            let fs = self.flat.signal(sig);
            let decl_ty = if as_locals {
                format!("{} ", cpp_type(fs.width))
            } else {
                String::new()
            };
            if fs.kind == SignalKind::PortOutput {
                let ident = if as_locals {
                    cpp_ident(&fs.name)
                } else {
                    self.port_output_expr(sig)
                };
                dst_map.insert(sig, ident.clone());
                self.line(&format!("{decl_ty}{ident} = {{}};"));
            } else if self.cached_state_wire_set.contains(&sig) {
                let use_tile_c = self.is_gpu()
                    && (!as_locals || fs.width > gpu::GPU_LOCAL_CACHED_WIRE_MAX_W);
                let mut lazy_pos: Option<(usize, usize)> = None;
                if (use_tile_c || as_locals)
                    && fs.kind == SignalKind::Wire
                    && fs.width > 64
                    && !unconditional_reads.contains(&sig)
                    && !sparse_target_sigs.contains(&sig)
                    && let Some(req_gs) = cached_wire_guards.and_then(|m| m.get(&sig))
                    && !req_gs.is_empty()
                    && let Some((open_pos, depth)) =
                        guard_span.span_open_and_depth(sig_positions.get(&sig))
                {
                    let span_lcp = &guards_per_pos[open_pos][..depth];
                    let mut req_enriched = req_gs.clone();
                    for (&pg, zs) in &guard_plan.zero_when_guard_false {
                        if req_gs.iter().any(|s| zs.contains(s)) {
                            req_enriched.insert(pg);
                        }
                    }
                    if span_lcp.iter().all(|g| req_enriched.contains(g)) {
                        lazy_pos = Some((open_pos, depth));
                    }
                }
                if use_tile_c {
                    let name = &self.sig_names[sig.0 as usize];
                    let lval = self.cached_wire_lvalue_expr(sig);
                    let rval = self.cached_wire_read_expr(sig);
                    local_wires.insert(sig, rval);
                    dst_map.insert(sig, lval);

                    let skip_zero = !sparse_target_sigs.contains(&sig)
                        && first_access.get(&sig).copied().is_some_and(|first_pos| {
                            guards_per_pos[first_pos].is_empty()
                                && matches!(
                                    visible_items[first_pos],
                                    EvalItem::Node(cnode @ CombNode::Assign(ai))
                                        if !case_children.contains_key(&cnode)
                                            && !alias_nodes.contains(&cnode)
                                            && {
                                                let a = &self.flat.assigns[ai];
                                                let whole = match a.lhs {
                                                    LValue::Whole { .. } => true,
                                                    LValue::Slice { lo: 0, width, .. } => {
                                                        width == fs.width
                                                    }
                                                    LValue::Slice { .. } => false,
                                                };
                                                let mut rhs_reads = HashSet::new();
                                                collect_expr_sigs(&a.rhs, &mut rhs_reads);
                                                FlatSigId(a.lhs.signal().0) == sig
                                                    && whole
                                                    && !rhs_reads.contains(&sig)
                                            }
                                )
                        });
                    if skip_zero {
                        // First access unconditionally assigns all bits without reading `sig`.
                    } else if let Some(pos_key) = lazy_pos {
                        anchored_c_zero_inits.entry(pos_key).or_default().push(sig);
                    } else if fs.width <= 64 {
                        self.line(&format!("_tile->c_{name}.v[_lane] = {{}};"));
                    } else {
                        self.line(&format!("_tile->c_{name}.zero_lane(_lane);"));
                    }
                } else {
                    let cname = format!("c_{}", self.sig_names[sig.0 as usize]);
                    local_wires.insert(sig, cname.clone());
                    dst_map.insert(sig, cname.clone());

                    if as_locals && let Some(pos_key) = lazy_pos {
                        self.line(&format!("{} {cname};", cpp_type(fs.width)));
                        anchored_c_zero_inits.entry(pos_key).or_default().push(sig);
                    } else {
                        self.line(&format!("{decl_ty}{cname} = {{}};"));
                    }
                }
            } else {
                let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
                local_wires.insert(sig, vname.clone());
                dst_map.insert(sig, vname.clone());
                if !case_ext_uses.contains(&sig)
                    && let Some((open_pos, depth)) =
                        guard_span.span_open_and_depth(sig_positions.get(&sig))
                {
                    anchored_wire_decls
                        .entry((open_pos, depth))
                        .or_default()
                        .push(sig);
                } else {
                    gpu_depth0_wires.push(sig);
                }
            }
        }
        for (dst, ex) in alias_exprs {
            local_wires.insert(dst, ex);
        }

        let deferred_plan = self.plan_gpu_deferred_depth0(
            &sig_positions,
            &guards_per_pos,
            &guard_span,
            &gpu_depth0_wires,
            |pos| match visible_items[pos] {
                EvalItem::Node(n) => Some(n),
                EvalItem::Loop(_) | EvalItem::SliceMux(_) => None,
            },
            &case_children,
            &alias_nodes,
            &dst_map,
        );
        let open_inner_scope = self.is_gpu()
            && as_locals
            && (!deferred_plan.top_decls.is_empty()
                || !deferred_plan.deferred_decls.is_empty()
                || !deferred_plan.inline_init_pos.is_empty());
        if open_inner_scope {
            self.line("{");
            self.indent += 1;
        }
        for sig in &deferred_plan.top_decls {
            let width = self.flat.signal(*sig).width;
            let vname = &local_wires[sig];
            self.line(&format!("{} {vname} = {{}};", cpp_type(width)));
        }

        let empty_ring = HashMap::new();
        let gscope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &empty_ring,
        };
        let mut active_guards: Vec<FlatSigId> = Vec::new();
        for (pos, &it) in visible_items.iter().enumerate() {
            let desired_guards = guards_per_pos[pos];
            let mut ran_d0 = false;
            self.transition_guard_stack(
                &mut active_guards,
                desired_guards,
                &gscope,
                |this| {
                    ran_d0 = true;
                    if let Some(decls) = deferred_plan.deferred_decls.get(&pos) {
                        for &sig in decls {
                            let width = this.flat.signal(sig).width;
                            let vname = &local_wires[&sig];
                            this.line(&format!("{} {vname} = {{}};", cpp_type(width)));
                        }
                    }
                },
                |this, depth| {
                    if let Some(czs) = anchored_c_zero_inits.get(&(pos, depth)) {
                        for &sig in czs {
                            if this.is_gpu()
                                && (!as_locals
                                    || this.flat.signal(sig).width > gpu::GPU_LOCAL_CACHED_WIRE_MAX_W)
                            {
                                let w = this.flat.signal(sig).width;
                                let name = &this.sig_names[sig.0 as usize];
                                if w <= 64 {
                                    this.line(&format!("_tile->c_{name}.v[_lane] = {{}};"));
                                } else {
                                    this.line(&format!("_tile->c_{name}.zero_lane(_lane);"));
                                }
                            } else {
                                let cname = &local_wires[&sig];
                                this.line(&format!("{cname} = {{}};"));
                            }
                        }
                    }
                    if let Some(decls) = anchored_wire_decls.get(&(pos, depth)) {
                        for &sig in decls {
                            let width = this.flat.signal(sig).width;
                            let vname = &local_wires[&sig];
                            this.line(&format!("{} {vname} = {{}};", cpp_type(width)));
                        }
                    }
                },
            );
            debug_assert!(
                ran_d0 || !deferred_plan.deferred_decls.contains_key(&pos),
                "deferred depth-0 decl reached inside active guard at pos {pos}"
            );
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &empty_ring,
            };
            match it {
                EvalItem::Node(cnode) => {
                    if alias_nodes.contains(&cnode) {
                        continue;
                    }
                    if let Some(&sig) = deferred_plan.inline_init_pos.get(&pos) {
                        self.emit_inline_gpu_whole_assign(sig, cnode, &scope, &dst_map)?;
                    } else {
                        self.emit_comb_node_with_sinks(cnode, &scope, &dst_map, &case_sinks)?;
                    }
                }
                EvalItem::Loop(li) => {
                    self.emit_sparse_comb_loop(&sparse_loops[li], &scope, &dst_map)?;
                }
                EvalItem::SliceMux(si) => {
                    self.emit_comb_slice_mux_update(&slice_mux_updates[si], &scope, &dst_map)?;
                }
            }
        }
        self.close_guard_stack(&mut active_guards);
        if open_inner_scope {
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    pub(crate) fn transition_guard_stack(
        &mut self,
        active_guards: &mut Vec<FlatSigId>,
        desired_guards: &[FlatSigId],
        gscope: &ReadScope<'_>,
        mut on_depth0: impl FnMut(&mut Self),
        mut on_open: impl FnMut(&mut Self, usize),
    ) {
        let common_len = active_guards
            .iter()
            .zip(desired_guards.iter())
            .take_while(|(a, b)| a == b)
            .count();
        while active_guards.len() > common_len {
            active_guards.pop();
            self.indent -= 1;
            self.line("}");
        }
        if active_guards.is_empty() {
            on_depth0(self);
        }
        for &g in &desired_guards[common_len..] {
            let gs = self.read_sig(g, gscope);
            self.line(&format!("if (({gs}) != 0) {{"));
            self.indent += 1;
            active_guards.push(g);
            on_open(self, active_guards.len());
        }
    }

    pub(crate) fn close_guard_stack(&mut self, active_guards: &mut Vec<FlatSigId>) {
        while active_guards.pop().is_some() {
            self.indent -= 1;
            self.line("}");
        }
    }

    pub(crate) fn emit_comb_idx_expr(
        &self,
        e: &CombIdxExpr,
        idx_var: &str,
        count: u32,
        scope: &ReadScope<'_>,
    ) -> Result<String, SimError> {
        match e {
            CombIdxExpr::Invariant(expr) => self.emit_expr(expr, scope),
            CombIdxExpr::LoopIndex { width } => {
                Ok(format!("static_cast<{}>({idx_var})", cpp_type(*width)))
            }
            CombIdxExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride,
                elem_w,
            } => {
                let base_s = self.read_sig(*sig, scope);
                if let Some(&ua) = self.unpacked_arrays.get(sig) {
                    Ok(format!(
                        "neo_sim::select_array<{}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})",
                        ua.elem_w
                    ))
                } else {
                    Ok(format!(
                        "neo_sim::select_strided<{base_w}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})"
                    ))
                }
            }
            CombIdxExpr::DynamicSelect {
                sig,
                base_w,
                base_lo,
                stride,
                elem_w,
                count: sel_count,
                default_zero,
                exact_pow2,
                index,
            } => {
                let base_s = self.read_sig(*sig, scope);
                let idx_s = self.emit_comb_idx_expr(index, idx_var, count, scope)?;
                if let Some(&ua) = self.unpacked_arrays.get(sig) {
                    Ok(format!(
                        "neo_sim::select_array<{}, {base_lo}, {stride}, {elem_w}, {sel_count}, {default_zero}, {exact_pow2}>({base_s}, static_cast<uint64_t>({idx_s}))",
                        ua.elem_w
                    ))
                } else {
                    Ok(format!(
                        "neo_sim::select_strided<{base_w}, {base_lo}, {stride}, {elem_w}, {sel_count}, {default_zero}, {exact_pow2}>({base_s}, static_cast<uint64_t>({idx_s}))"
                    ))
                }
            }
            CombIdxExpr::Unary { op, operand, width } => {
                let ow = operand.width();
                let a = self.emit_comb_idx_expr(operand, idx_var, count, scope)?;
                Ok(match op {
                    UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                    UnaryOp::LogNot => format!("neo_sim::log_not<{ow}>({a})"),
                    UnaryOp::RedAnd => format!("neo_sim::red_and<{ow}>({a})"),
                    UnaryOp::RedOr => format!("neo_sim::red_or<{ow}>({a})"),
                    UnaryOp::RedXor => format!("neo_sim::red_xor<{ow}>({a})"),
                })
            }
            CombIdxExpr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                let l = self.emit_comb_idx_expr(lhs, idx_var, count, scope)?;
                let r = self.emit_comb_idx_expr(rhs, idx_var, count, scope)?;
                Ok(match op {
                    BinaryOp::Eq => format!("uint8_t(({l}) == ({r}))"),
                    BinaryOp::Neq => format!("uint8_t(({l}) != ({r}))"),
                    BinaryOp::ULt => format!("uint8_t(({l}) < ({r}))"),
                    BinaryOp::ULte => format!("uint8_t(({l}) <= ({r}))"),
                    BinaryOp::UGt => format!("uint8_t(({l}) > ({r}))"),
                    BinaryOp::UGte => format!("uint8_t(({l}) >= ({r}))"),
                    BinaryOp::BitAnd => format!("neo_sim::bit_and<{width}>({l}, {r})"),
                    BinaryOp::BitOr => format!("neo_sim::bit_or<{width}>({l}, {r})"),
                    BinaryOp::BitXor => format!("neo_sim::bit_xor<{width}>({l}, {r})"),
                    BinaryOp::Add => format!("neo_sim::add<{width}>({l}, {r})"),
                    BinaryOp::Sub => format!("neo_sim::sub<{width}>({l}, {r})"),
                    BinaryOp::Mul => format!("neo_sim::mul<{width}>({l}, {r})"),
                    _ => return Err(SimError::new(format!("unsupported comb idx binary op {op:?}"))),
                })
            }
        }
    }

    pub(crate) fn emit_sparse_comb_loop(
        &mut self,
        lp: &SparseCombLoop,
        scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let has_inv = !lp.inv_guards.is_empty();
        if has_inv {
            let mut parts = Vec::with_capacity(lp.inv_guards.len());
            for g in &lp.inv_guards {
                let gs = self.emit_expr(g, scope)?;
                parts.push(to_bool_expr(&gs, g.width()));
            }
            self.line(&format!("if ({}) {{", parts.join(" && ")));
            self.indent += 1;
        }
        let mv = self.fresh_tmp("cm");
        let iv = self.fresh_tmp("ci");
        let mask_sl = self.read_packed_slice(lp.mask_sig, lp.mask_w, lp.mask_lo, lp.count, scope);
        self.line(&format!("uint64_t {mv} = static_cast<uint64_t>({mask_sl});"));
        for &(sig, w, lo) in &lp.extra_pos_masks {
            let sl = self.read_packed_slice(sig, w, lo, lp.count, scope);
            self.line(&format!("{mv} &= static_cast<uint64_t>({sl});"));
        }
        for &(sig, w, lo) in &lp.neg_masks {
            let sl = self.read_packed_slice(sig, w, lo, lp.count, scope);
            self.line(&format!("{mv} &= ~static_cast<uint64_t>({sl});"));
        }
        self.line(&format!("while ({mv}) {{"));
        self.indent += 1;
        self.line(&format!(
            "const uint64_t {iv} = static_cast<uint64_t>(std::countr_zero({mv}));"
        ));
        self.line(&format!("{mv} &= ({mv} - 1ULL);"));
        let all_small_dst = lp
            .targets
            .iter()
            .all(|t| self.flat.signal(t.dst_sig).width <= 128);
        let has_common = !lp.common_slot_guards.is_empty();
        if all_small_dst {
            // Branchless bit-accumulate inside the sparse active-bit scan to avoid
            // data-dependent branch mispredictions on wakeup/ready predicates.
            let cg_var = if has_common {
                let cv = self.fresh_tmp("cg");
                let mut parts = Vec::with_capacity(lp.common_slot_guards.len());
                for cg in &lp.common_slot_guards {
                    let s = self.emit_comb_idx_expr(cg, &iv, lp.count, scope)?;
                    parts.push(format!("uint8_t(({s}) != 0)"));
                }
                self.line(&format!("const uint8_t {cv} = static_cast<uint8_t>({});", parts.join(" & ")));
                Some(cv)
            } else {
                None
            };
            for t in &lp.targets {
                let dst = dst_map[&t.dst_sig].clone();
                let dst_w = self.flat.signal(t.dst_sig).width;
                let ty = cpp_type(dst_w);
                let mut cond_parts = Vec::new();
                if let Some(cv) = &cg_var {
                    cond_parts.push(cv.clone());
                }
                for ec in &t.extra_conds {
                    let s = self.emit_comb_idx_expr(ec, &iv, lp.count, scope)?;
                    cond_parts.push(format!("uint8_t(({s}) != 0)"));
                }
                let bit_val = if cond_parts.is_empty() {
                    format!("static_cast<{ty}>(1)")
                } else {
                    format!("static_cast<{ty}>({})", cond_parts.join(" & "))
                };
                if t.dst_base_lo == 0 {
                    self.line(&format!("{dst} = static_cast<{ty}>({dst} | ({bit_val} << {iv}));"));
                } else {
                    self.line(&format!(
                        "{dst} = static_cast<{ty}>({dst} | ({bit_val} << ({} + {iv})));",
                        t.dst_base_lo
                    ));
                }
            }
        } else {
            if has_common {
                let mut parts = Vec::with_capacity(lp.common_slot_guards.len());
                for cg in &lp.common_slot_guards {
                    let s = self.emit_comb_idx_expr(cg, &iv, lp.count, scope)?;
                    parts.push(format!("(({s}) != 0)"));
                }
                self.line(&format!("if ({}) {{", parts.join(" && ")));
                self.indent += 1;
            }
            for t in &lp.targets {
                let dst = dst_map[&t.dst_sig].clone();
                let dst_w = self.flat.signal(t.dst_sig).width;
                let set_stmt = if dst_w <= 128 {
                    let ty = cpp_type(dst_w);
                    if t.dst_base_lo == 0 {
                        format!("{dst} = static_cast<{ty}>({dst} | (static_cast<{ty}>(1) << {iv}));")
                    } else {
                        format!(
                            "{dst} = static_cast<{ty}>({dst} | (static_cast<{ty}>(1) << ({} + {iv})));",
                            t.dst_base_lo
                        )
                    }
                } else {
                    format!(
                        "neo_sim::set_slice_strided<{dst_w}, {}, 1, 1, {}>({dst}, {iv}, static_cast<uint8_t>(1ULL));",
                        t.dst_base_lo, lp.count
                    )
                };
                if t.extra_conds.is_empty() {
                    self.line(&set_stmt);
                } else {
                    let mut parts = Vec::with_capacity(t.extra_conds.len());
                    for ec in &t.extra_conds {
                        let s = self.emit_comb_idx_expr(ec, &iv, lp.count, scope)?;
                        parts.push(format!("(({s}) != 0)"));
                    }
                    self.line(&format!("if ({}) {set_stmt}", parts.join(" && ")));
                }
            }
            if has_common {
                self.indent -= 1;
                self.line("}");
            }
        }
        self.indent -= 1;
        self.line("}");
        if has_inv {
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    pub(crate) fn emit_comb_nodes_into_outputs(
        &mut self,
        nodes: &[CombNode],
        emit_trace_wires: bool,
    ) -> Result<(), SimError> {
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        for &sig in &written {
            let fs = self.flat.signal(sig);
            if fs.kind == SignalKind::PortOutput {
                let dst = self.port_output_expr(sig);
                dst_map.insert(sig, dst.clone());
                // Zero-init output if only partially slice-assigned (safe & cheap).
                self.line(&format!("{dst} = {{}};"));
            } else {
                let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
                local_wires.insert(sig, vname.clone());
                dst_map.insert(sig, vname);
            }
        }
        let empty_ring = HashMap::new();
        for &cnode in nodes {
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &empty_ring,
            };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
        }
        if emit_trace_wires {
            for &sig in &written {
                if self.traced_wires.contains(&sig) {
                    let sname = &self.sig_names[sig.0 as usize];
                    self.line(&format!("tw_{sname} = w_{sname};"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn emit_eval_comb(&mut self) -> Result<(), SimError> {
        if self.use_state_cache && self.analyzed.input_output_comb_nodes.is_empty() {
            if self.is_gpu() {
                self.line("NEO_GPU_HD NEO_GPU_INLINE void eval_comb(const Inputs&, Outputs&) noexcept {}");
            } else {
                self.line("inline void eval_comb() noexcept {}");
            }
            return Ok(());
        }
        if self.is_gpu() {
            self.line("NEO_GPU_HD void eval_comb(const Inputs& _in, Outputs& _out) noexcept {");
        } else {
            self.line("void eval_comb() noexcept {");
        }
        self.indent += 1;

        // When tracing is enabled, evaluate all non-owned combinational nodes so every traced
        // internal wire reflects the current cycle's exact value.
        let nodes: Vec<CombNode> = if self.options.enable_trace {
            let mut owned = HashSet::new();
            for dom in &self.analyzed.domains {
                for isl in &dom.fused_islands {
                    owned.extend(isl.owned_comb_nodes.iter().copied());
                }
            }
            self.analyzed
                .comb_topo
                .iter()
                .copied()
                .filter(|n| !owned.contains(n))
                .collect()
        } else if self.use_state_cache {
            self.analyzed.input_output_comb_nodes.clone()
        } else {
            self.analyzed.output_comb_nodes.clone()
        };

        let prev_part_ctx = self.part_ctx;
        if !self.is_gpu() && self.active_partition_plan.is_some() {
            self.part_ctx = PartitionEmitMode::Serial;
        }
        self.emit_comb_nodes_into_outputs(&nodes, self.options.enable_trace)?;
        self.part_ctx = prev_part_ctx;

        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_clock_methods_with_threads(
        &mut self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &ClockDomainAnalysis,
        steady_plan: &Option<DomainSteadyPlan>,
        cg_threads: usize,
    ) -> Result<(), SimError> {
        let cname = cpp_ident(&clk.name);

        // Emit cold outlined gated-domain step helpers once, shared by `step_<clk>()` and `run_<clk>()`.
        if self
            .active_partition_plan
            .is_some_and(|pp| pp.clock == dom.clock)
        {
            return self.emit_partitioned_clock_methods_with_threads(
                dom_idx,
                clk,
                dom,
                cg_threads,
            );
        }
        let steady_plan = steady_plan
            .as_ref()
            .expect("missing steady_plan for non-partitioned domain");
        let outlined_indices: Vec<usize> = steady_plan
            .groups
            .iter()
            .enumerate()
            .filter_map(|(g_idx, grp)| grp.should_outline().then_some(g_idx))
            .collect();
        let gated_outputs = run_parallel(outlined_indices, cg_threads, |g_idx| {
            let grp = &steady_plan.groups[g_idx];
            let mut sub = CppEmitter::sub(self.shared, self.indent);
            sub.emit_outlined_gated_group(&cname, g_idx, dom, steady_plan, grp, None)?;
            sub.blank();
            Ok(sub.out)
        })?;
        for out in gated_outputs {
            self.out.push_str(&out);
        }

        // --- 1. Steady-state `step_<clk>()` (zero reset branches!) ---
        if self.is_gpu() {
            self.line(&format!(
                "NEO_GPU_HD void step_{cname}(const Inputs& _in, Outputs& _out) noexcept {{"
            ));
        } else {
            self.line(&format!("void step_{cname}() noexcept {{"));
        }
        self.indent += 1;
        self.emit_domain_steady_body(dom, steady_plan)?;
        self.emit_call_post_state_comb();
        if self.options.enable_trace {
            self.line(&format!(
                "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", false);"
            ));
        }
        self.indent -= 1;
        self.line("}");
        self.blank();

        if self.is_mt() && self.clock_indep.all_independent {
            let dom_nodes = self.clock_indep.domain_output_comb_nodes[dom_idx].clone();
            self.line(&format!("void eval_domain_comb_{cname}() noexcept {{"));
            self.indent += 1;
            self.emit_comb_nodes_into_outputs(&dom_nodes, false)?;
            self.indent -= 1;
            self.line("}");
            self.blank();

            self.line(&format!("void step_domain_{cname}() noexcept {{"));
            self.indent += 1;
            self.emit_domain_steady_body(dom, steady_plan)?;
            self.line(&format!("eval_domain_comb_{cname}();"));
            self.indent -= 1;
            self.line("}");
            self.blank();
        }

        if self.fused_run_eligible() {
            self.emit_fused_run(&cname, dom, steady_plan)?;
            self.blank();
        }

        self.emit_reset_and_batch_methods(dom_idx, clk, dom)?;
        Ok(())
    }

    fn emit_reset_and_batch_methods(
        &mut self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &ClockDomainAnalysis,
    ) -> Result<(), SimError> {
        let cname = cpp_ident(&clk.name);
        // --- 2. Reset step `step_<clk>_reset()` + `step_<clk>_checked()` ---
        if let Some(rst_port_name) = &clk.reset_port_name {
            let rident = cpp_ident(rst_port_name);
            if self.has_async_reset(clk, dom) {
                if self.is_gpu() {
                    self.line(&format!(
                        "NEO_GPU_HD void apply_async_reset_{cname}(Outputs& _out) noexcept {{"
                    ));
                } else {
                    self.line(&format!("void apply_async_reset_{cname}() noexcept {{"));
                }
                self.indent += 1;
                let empty = HashMap::new();
                let scope = ReadScope::PureLocal { locals: &empty };
                if clk.reset_kind == Some(IrResetKind::Async) {
                    let reg_dsts = self.stateful_reg_member_map(dom);
                    self.emit_stmts(&dom.stateful_reset_stmts, &scope, &reg_dsts)?;
                    for isl in &dom.fused_islands {
                        if isl.reset_policy == IslandResetPolicy::AllConstReset {
                            self.line(&format!("init_pipe_{}(true);", isl.id));
                        }
                    }
                }
                if !dom.cascaded_async_reset_stmts.is_empty() {
                    let all_reg_dsts = self.all_reg_member_map();
                    self.emit_stmts(&dom.cascaded_async_reset_stmts, &scope, &all_reg_dsts)?;
                }
                if clk.reset_kind == Some(IrResetKind::Async) {
                    self.emit_submodule_async_resets(clk.id);
                }
                if self.is_gpu()
                    && (!self.use_state_cache || !self.analyzed.input_output_comb_nodes.is_empty())
                {
                    self.line("const Inputs _in{};");
                }
                self.emit_call_post_state_comb();
                if self.options.enable_trace {
                    self.line(&format!(
                        "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", true);"
                    ));
                }
                self.indent -= 1;
                self.line("}");
                self.blank();
            }

            if self.is_gpu() {
                self.line(&format!(
                    "NEO_GPU_HD void step_{cname}_reset(const Inputs& _in, Outputs& _out) noexcept {{"
                ));
            } else {
                self.line(&format!("void step_{cname}_reset() noexcept {{"));
            }
            self.indent += 1;
            self.emit_domain_step_body(dom, true)?;
            self.emit_call_post_state_comb();
            if self.options.enable_trace {
                self.line(&format!(
                    "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", true);"
                ));
            }
            self.indent -= 1;
            self.line("}");
            self.blank();

            let active_cond = if clk.reset_active_low {
                format!("({rident} == 0)")
            } else {
                format!("({rident} != 0)")
            };
            if self.is_gpu() {
                self.line(&format!(
                    "NEO_GPU_HD NEO_GPU_INLINE void step_{cname}_checked(const Inputs& _in, Outputs& _out) noexcept {{"
                ));
                self.indent += 1;
                self.line(&format!(
                    "if (__builtin_expect({active_cond}, 0)) {{ step_{cname}_reset(_in, _out); }} else {{ step_{cname}(_in, _out); }}"
                ));
            } else {
                self.line(&format!("inline void step_{cname}_checked() noexcept {{"));
                self.indent += 1;
                self.line(&format!(
                    "if (__builtin_expect({active_cond}, 0)) {{ step_{cname}_reset(); }} else {{ step_{cname}(); }}"
                ));
            }
            self.indent -= 1;
            self.line("}");
            self.blank();
        }

        // --- 3. `step_batch_<clk>` and `step_batch_<clk>_soa` (CPU only) ---
        if !self.is_gpu() {
            self.emit_batch_methods(dom_idx, clk, dom)?;
        }

        Ok(())
    }

    pub(crate) fn emit_eval_post_barrier_outputs_method(
        &mut self,
        pp: &DomainPartitionPlan,
        qualify_cls: Option<&str>,
        inline_kw: bool,
    ) -> Result<(), SimError> {
        let prev_part_ctx = self.part_ctx;
        self.part_ctx = PartitionEmitMode::Serial;
        let pfx = if inline_kw { "inline " } else { "" };
        let sig = match qualify_cls {
            Some(cls) => format!("{pfx}void {cls}::eval_post_barrier_outputs() noexcept {{"),
            None => format!("{pfx}void eval_post_barrier_outputs() noexcept {{"),
        };
        self.line(&sig);
        self.indent += 1;
        for part in &pp.partitions {
            let k = part.id;
            for &osig in &part.owned_outputs {
                let pname = cpp_ident(&self.flat.signal(osig).name);
                self.line(&format!("{pname} = part_out_{k}_.{pname};"));
            }
        }
        if !pp.post_barrier_output_comb_nodes.is_empty() {
            self.emit_comb_nodes_into_outputs(&pp.post_barrier_output_comb_nodes, false)?;
        }
        self.indent -= 1;
        self.line("}");
        self.part_ctx = prev_part_ctx;
        Ok(())
    }

    pub(crate) fn emit_partition_switch(&mut self, pp: &DomainPartitionPlan, idx_var: &str) {
        self.line(&format!("switch ({idx_var}) {{"));
        for part in &pp.partitions {
            let k = part.id;
            self.line(&format!("  case {k}u: step_part_{k}(_cur, _nxt); break;"));
        }
        self.line("  default: break;");
        self.line("}");
    }

    pub(crate) fn emit_partition_assert_check(&mut self, pp: &DomainPartitionPlan) {
        if !self.flat.assertions.iter().any(|a| a.clock == pp.clock) {
            return;
        }
        let assert_parts: Vec<usize> = pp
            .partitions
            .iter()
            .filter(|p| !p.assertions.is_empty())
            .map(|p| p.id)
            .collect();
        if assert_parts.is_empty() {
            return;
        }
        self.line("const char* _best_msg = nullptr;");
        self.line("uint32_t _best_idx = ~0u;");
        for k in assert_parts {
            self.line(&format!(
                "if (part_{k}_.assert_fail != nullptr && part_{k}_.assert_idx < _best_idx) {{"
            ));
            self.line(&format!(
                "  _best_idx = part_{k}_.assert_idx; _best_msg = part_{k}_.assert_fail;"
            ));
            self.line("}");
        }
        self.line("if (__builtin_expect(_best_msg != nullptr, 0)) {");
        self.indent += 1;
        self.line("neo_assertion_failure = _best_msg;");
        self.line("std::fprintf(stderr, \"%s\\n\", neo_assertion_failure);");
        self.line("std::exit(EXIT_FAILURE);");
        self.indent -= 1;
        self.line("}");
    }

    pub(crate) fn emit_partitioned_parallel_dispatch_methods(
        &mut self,
        cname: &str,
        pp: &DomainPartitionPlan,
        qualify_cls: Option<&str>,
    ) {
        let k_total = pp.partitions.len();
        let pfx = match qualify_cls {
            Some(cls) => format!("{cls}::"),
            None => String::new(),
        };
        self.line(&format!(
            "void {pfx}step_{cname}_parallel_dispatch_pool(neo_sim::WorkerPool* _pool, uint32_t _active) noexcept {{"
        ));
        self.indent += 1;
        self.line("const uint32_t _cur = parity_;");
        self.line("const uint32_t _nxt = _cur ^ 1u;");
        self.line("if (_active <= 1u) {");
        self.indent += 1;
        for part in &pp.partitions {
            self.line(&format!("step_part_{}(_cur, _nxt);", part.id));
        }
        self.indent -= 1;
        self.line("} else {");
        self.indent += 1;
        self.line(
            "_pool->run_slots(_active, [this, _cur, _nxt, _active](uint32_t _tid) noexcept {",
        );
        self.indent += 1;
        self.line(&format!(
            "for (uint32_t _p = _tid; _p < {k_total}u; _p += _active) {{"
        ));
        self.indent += 1;
        self.emit_partition_switch(pp, "_p");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("});");
        self.indent -= 1;
        self.line("}");
        self.emit_partition_assert_check(pp);
        self.line("parity_ = _nxt;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line(&format!(
            "void {pfx}step_{cname}_parallel_dispatch() noexcept {{"
        ));
        self.indent += 1;
        self.line(&format!(
            "const uint32_t _active = (mt_threads_ < {k_total}u) ? mt_threads_ : {k_total}u;"
        ));
        self.line(&format!(
            "step_{cname}_parallel_dispatch_pool((_active > 1u) ? ensure_pool() : nullptr, _active);"
        ));
        self.indent -= 1;
        self.line("}");
    }

    pub(crate) fn emit_partitioned_run_method(&mut self, cname: &str, pp: &DomainPartitionPlan) {
        let k_total = pp.partitions.len();
        debug_assert!(pp.partitions.iter().enumerate().all(|(i, p)| p.id == i));
        let has_dom_asserts = self.flat.assertions.iter().any(|a| a.clock == pp.clock);
        let outs: Vec<String> = self
            .data_outputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        let ins: Vec<String> = self
            .data_inputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();

        self.line("template <class IO>");
        self.line(&format!(
            "[[gnu::always_inline]] inline uint64_t run_{cname}(IO&& io, uint64_t n) noexcept {{"
        ));
        self.indent += 1;
        self.line(&format!("Inputs _in{{{}}};", ins.join(", ")));
        self.line(&format!(
            "const uint32_t _active = (mt_threads_ < {k_total}u) ? mt_threads_ : {k_total}u;"
        ));
        self.line("neo_sim::WorkerPool* const _pool = (_active > 1u) ? ensure_pool() : nullptr;");
        self.line("uint64_t _it = 0;");
        self.line("for (; _it < n; ++_it) {");
        self.indent += 1;
        self.line(&format!("const Outputs _o{{{}}};", outs.join(", ")));
        self.line("if (!io(_o, _in)) break;");
        for name in &ins {
            self.line(&format!("{name} = _in.{name};"));
        }
        if has_dom_asserts {
            self.line("if (__builtin_expect(neo_capture_assertions, 0)) {");
            self.line(&format!("  if (check_{cname}_assertions()) break;"));
            self.line("}");
        }
        self.line(&format!(
            "step_{cname}_parallel_dispatch_pool(_pool, _active);"
        ));
        self.line("eval_post_barrier_outputs();");
        self.indent -= 1;
        self.line("}");
        for name in &ins {
            self.line(&format!("{name} = _in.{name};"));
        }
        self.line("return _it;");
        self.indent -= 1;
        self.line("}");
        self.blank();
    }

    fn emit_partitioned_clock_methods_with_threads(
        &mut self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &ClockDomainAnalysis,
        cg_threads: usize,
    ) -> Result<(), SimError> {
        let pp = self
            .shared
            .active_partition_plan
            .expect("emit_partitioned_clock_methods called without active_partition_plan");
        let cname = cpp_ident(&clk.name);
        let k_total = pp.partitions.len();

        // 1. Per-partition outlined gated helpers and `step_part_k(_cur, _nxt)` methods.
        let part_indices: Vec<usize> = (0..pp.partitions.len()).collect();
        let part_outputs = run_parallel(part_indices, cg_threads, |idx| {
            let part = &pp.partitions[idx];
            let k = part.id;
            let subset = PartitionSubset {
                part,
                assert_set: part.assertions.iter().copied().collect(),
                mem_set: part.memories.iter().copied().collect(),
                island_set: part.islands.iter().copied().collect(),
            };
            let mut sub = CppEmitter::sub(self.shared, self.indent);
            let part_plan = sub.plan_steady_for_subset(dom, Some(&subset));

            sub.part_ctx = PartitionEmitMode::ParallelStep { part_id: k };
            for (g_idx, grp) in part_plan.groups.iter().enumerate() {
                if grp.should_outline() {
                    sub.emit_outlined_gated_group(&cname, g_idx, dom, &part_plan, grp, Some(k))?;
                    sub.blank();
                }
            }

            sub.line(&format!(
                "[[gnu::noinline]] void step_part_{k}(uint32_t _cur, uint32_t _nxt) noexcept {{"
            ));
            sub.indent += 1;
            if k_total > 0 {
                sub.line("(void)_cur; (void)_nxt;");
            }
            if !part.assertions.is_empty() {
                sub.line(&format!("part_{k}_.assert_fail = nullptr;"));
                sub.line(&format!("part_{k}_.assert_idx = ~0u;"));
            }

            sub.emit_steady_plan_body(dom, &part_plan, Some(&subset))?;

            if !part.owned_outputs.is_empty() {
                sub.part_ctx = PartitionEmitMode::ParallelPostOut { part_id: k };
                sub.line("{");
                sub.indent += 1;
                sub.emit_comb_nodes_into_outputs(&part.owned_output_comb_nodes, false)?;
                sub.indent -= 1;
                sub.line("}");
            }

            sub.part_ctx = PartitionEmitMode::None;
            sub.indent -= 1;
            sub.line("}");
            sub.blank();
            Ok(sub.out)
        })?;
        for out in part_outputs {
            self.out.push_str(&out);
        }

        // 2. Post-barrier output materialization (`eval_post_barrier_outputs()`).
        self.emit_eval_post_barrier_outputs_method(pp, None, true)?;
        self.blank();

        // 3. `step_<clk>_parallel_dispatch_pool(_pool, _active)` & `step_<clk>_parallel_dispatch()`.
        self.emit_partitioned_parallel_dispatch_methods(&cname, pp, None);
        self.blank();

        // 4. Cold `check_<clk>_assertions()` when capturing assertions (`neo_capture_assertions`).
        let has_dom_asserts = self.flat.assertions.iter().any(|a| a.clock == dom.clock);
        if has_dom_asserts {
            let assert_plan = self.plan_assert_cone(dom);
            self.part_ctx = PartitionEmitMode::Serial;
            self.assert_return_bool = true;
            self.line(&format!(
                "[[gnu::cold]] [[gnu::noinline]] bool check_{cname}_assertions() noexcept {{"
            ));
            self.indent += 1;
            let body_res = self.emit_check_assertions_body(dom, &assert_plan);
            self.indent -= 1;
            self.line("}");
            self.assert_return_bool = false;
            self.part_ctx = PartitionEmitMode::None;
            body_res?;
            self.blank();
        }

        // 5. Public `step_<clk>()`
        self.line(&format!("void step_{cname}() noexcept {{"));
        self.indent += 1;
        if has_dom_asserts {
            self.line(&format!(
                "if (__builtin_expect(neo_capture_assertions, 0)) {{ if (check_{cname}_assertions()) return; }}"
            ));
        }
        self.line(&format!("step_{cname}_parallel_dispatch();"));
        self.line("eval_post_barrier_outputs();");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // 6. Partitioned `run_<clk>(io, n)` when outputs depend on state alone.
        if self.fused_run_eligible() {
            self.emit_partitioned_run_method(&cname, pp);
        }

        // 7. Reset & batch methods emitted in `Serial` mode.
        self.part_ctx = PartitionEmitMode::Serial;
        let res = self.emit_reset_and_batch_methods(dom_idx, clk, dom);
        self.part_ctx = PartitionEmitMode::None;
        res
    }

    /// The fused driver needs every output to be a function of state alone, so that `io` can
    /// read this cycle's outputs before it supplies the inputs for the edge.
    pub(crate) fn fused_run_eligible(&self) -> bool {
        (self.use_state_cache
            || (self.active_partition_plan.is_some()
                && !self.analyzed.state_output_comb_nodes.is_empty()))
            && self.analyzed.input_output_comb_nodes.is_empty()
            && !self.options.enable_trace
            && self.flat.clocks.len() == 1
    }

    /// Emits `run_<clk>(io, n)`: `n` steady-state cycles of `step_<clk>()` in one inlined loop.
    /// Each iteration computes the state-only combinational logic into locals (shadowing the
    /// `c_*` cache and output members), hands the outputs to `io(const Outputs&, Inputs&)`,
    /// copies the inputs it wrote into the input members, and runs the clock edge. The cache
    /// members are refreshed once when the loop ends.
    fn emit_fused_run(
        &mut self,
        cname: &str,
        dom: &ClockDomainAnalysis,
        steady_plan: &DomainSteadyPlan,
    ) -> Result<(), SimError> {
        let label = format!("_run_exit_{cname}");
        self.line(
            "// Runs up to `n` steady-state cycles without sampling reset. Before each edge,",
        );
        self.line(
            "// `io(const Outputs&, Inputs&) -> bool` sees the outputs of the current state and",
        );
        self.line(
            "// sets the inputs; returning false stops before that edge. Returns cycles stepped.",
        );
        self.line("template <class IO>");
        if self.is_gpu() {
            self.line(&format!(
                "NEO_GPU_HD NEO_GPU_INLINE uint64_t run_{cname}(Inputs _in, Outputs& _out, IO&& io, uint64_t n) noexcept {{"
            ));
        } else {
            self.line(&format!(
                "[[gnu::always_inline]] inline uint64_t run_{cname}(IO&& io, uint64_t n) noexcept {{"
            ));
        }
        self.indent += 1;
        let outs: Vec<String> = self
            .data_outputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        let ins: Vec<String> = self
            .data_inputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        if !self.is_gpu() {
            self.line(&format!("Inputs _in{{{}}};", ins.join(", ")));
        }
        let mut undriven_outputs: Vec<(u32, String)> = Vec::new();
        if self.is_gpu() {
            let mut driven_outs = HashSet::new();
            let mut ws = Vec::new();
            for &cnode in &self.analyzed.state_output_comb_nodes {
                ws.clear();
                collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
                for s in &ws {
                    if self.flat.signal(*s).kind == SignalKind::PortOutput {
                        driven_outs.insert(*s);
                    }
                }
            }
            for p in &self.data_outputs {
                if !driven_outs.contains(&p.signal) {
                    undriven_outputs.push((p.width, cpp_ident(&p.name)));
                }
            }
        }
        self.line("uint64_t _it = 0;");
        self.line("for (; _it < n; ++_it) {");
        self.indent += 1;
        let prev_port_prefix = self.gpu_port_prefix;
        let prev_c_locals = self.c_wires_are_locals;
        if self.is_gpu() {
            self.gpu_port_prefix = false;
            self.c_wires_are_locals = true;
            for (ow, oname) in &undriven_outputs {
                self.line(&format!("const {} {oname} = {{}};", cpp_type(*ow)));
            }
        }
        let comb_res =
            self.emit_eval_state_comb_body(true, Some(&steady_plan.cached_wire_guards));
        if let Err(e) = comb_res {
            self.gpu_port_prefix = prev_port_prefix;
            self.c_wires_are_locals = prev_c_locals;
            return Err(e);
        }
        self.line(&format!("const Outputs _o{{{}}};", outs.join(", ")));
        self.line("if (!io(_o, _in)) break;");
        self.assert_exit_label = Some(label.clone());
        self.assert_exit_used = false;
        self.line("{");
        self.indent += 1;
        for name in &ins {
            self.line(&format!("const auto& {name} = _in.{name};"));
        }
        let body = self.emit_domain_steady_body(dom, steady_plan);
        self.indent -= 1;
        self.assert_exit_label = None;
        self.gpu_port_prefix = prev_port_prefix;
        self.c_wires_are_locals = prev_c_locals;
        body?;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        if self.assert_exit_used {
            self.line(&format!("{label}:"));
        }
        if self.is_gpu() {
            self.line("eval_state_comb(_tile, _lane, _out);");
        } else {
            for name in &ins {
                self.line(&format!("{name} = _in.{name};"));
            }
            self.line("eval_state_comb();");
        }
        self.line("return _it;");
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    pub(crate) fn collect_folded_assertion_group_reads(
        grp: &FoldedAssertionGroup,
        out: &mut HashSet<FlatSigId>,
    ) {
        match grp {
            FoldedAssertionGroup::MultiPortPopcountLte1 { matrix, .. } => {
                for p in &matrix.ports {
                    collect_expr_sigs(&p.en, out);
                    collect_expr_sigs(&p.dst, out);
                }
            }
            FoldedAssertionGroup::SingleIndexCombBlockAssert {
                skip_invs,
                skip_terms,
                idx_expr,
                inv_guards,
                slot_guards,
                body,
                ..
            } => {
                for e in skip_invs {
                    collect_expr_sigs(e, out);
                }
                for term in skip_terms {
                    match term {
                        OrMaskTerm::MaskSlice {
                            sig, inv_guards, ..
                        } => {
                            out.insert(*sig);
                            for g in inv_guards {
                                collect_expr_sigs(g, out);
                            }
                        }
                        OrMaskTerm::SingleIndexEq {
                            idx_expr,
                            inv_guards,
                        } => {
                            collect_expr_sigs(idx_expr, out);
                            for g in inv_guards {
                                collect_expr_sigs(g, out);
                            }
                        }
                    }
                }
                collect_expr_sigs(idx_expr, out);
                for g in inv_guards {
                    collect_expr_sigs(g, out);
                }
                for sg in slot_guards {
                    collect_indexed_expr_sigs(sg, out);
                }
                collect_indexed_expr_sigs(body, out);
            }
        }
    }

    pub(crate) fn collect_assertion_reads_for_dom(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        assertion_plan: &FoldedAssertionPlan,
        out: &mut HashSet<FlatSigId>,
    ) {
        self.collect_assertion_reads_for_subset(dom, reset_active, None, assertion_plan, out);
    }

    pub(crate) fn collect_assertion_reads_for_subset(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        allowed_asserts: Option<&HashSet<usize>>,
        assertion_plan: &FoldedAssertionPlan,
        out: &mut HashSet<FlatSigId>,
    ) {
        for (ai, check) in self.flat.assertions.iter().enumerate() {
            if check.clock == dom.clock
                && !(reset_active && check.disabled_on_reset)
                && allowed_asserts.is_none_or(|s| s.contains(&ai))
                && !assertion_plan.folded_predicates.contains(&check.predicate)
            {
                out.insert(check.predicate);
            }
        }
        for grp in &assertion_plan.groups {
            Self::collect_folded_assertion_group_reads(grp, out);
        }
    }

    fn peel_zero_extend(mut expr: &Expr) -> &Expr {
        while let Expr::ZeroExtend { operand, .. } = expr {
            expr = operand.as_ref();
        }
        expr
    }

    fn extract_popcount_hit_sig(expr: &Expr) -> Option<FlatSigId> {
        let Expr::Binary {
            op: BinaryOp::ULte,
            lhs,
            rhs,
            width: 1,
        } = expr
        else {
            return None;
        };
        let Expr::Const(c) = rhs.as_ref() else {
            return None;
        };
        if c.as_u128() != Some(1) {
            return None;
        }
        let sum_w = lhs.width();
        fn collect_add_leaves<'b>(e: &'b Expr, sum_w: u32, out: &mut Vec<&'b Expr>) {
            if let Expr::Binary {
                op: BinaryOp::Add,
                lhs,
                rhs,
                width,
            } = e
                && *width == sum_w
            {
                collect_add_leaves(lhs, sum_w, out);
                collect_add_leaves(rhs, sum_w, out);
            } else {
                out.push(e);
            }
        }
        let mut leaves = Vec::new();
        collect_add_leaves(lhs.as_ref(), sum_w, &mut leaves);
        if leaves.len() < 2 || leaves.len() > 64 {
            return None;
        }
        let p_count = leaves.len() as u32;
        if sum_w < 7 && (1u64 << sum_w) <= u64::from(p_count) {
            return None;
        }
        let mut found_hit: Option<FlatSigId> = None;
        let mut seen_bits = 0u64;
        for leaf in leaves {
            let inner = Self::peel_zero_extend(leaf);
            let Expr::Slice { operand, hi, lo } = inner else {
                return None;
            };
            if hi != lo || *lo >= p_count {
                return None;
            }
            let Expr::Signal { id, width } = operand.as_ref() else {
                return None;
            };
            if *width != p_count {
                return None;
            }
            let sig = FlatSigId(id.0);
            if let Some(prev) = found_hit {
                if prev != sig {
                    return None;
                }
            } else {
                found_hit = Some(sig);
            }
            seen_bits |= 1u64 << *lo;
        }
        let expected_mask = if p_count == 64 {
            u64::MAX
        } else {
            (1u64 << p_count) - 1
        };
        if seen_bits == expected_mask {
            found_hit
        } else {
            None
        }
    }

    pub(crate) fn plan_folded_assertions(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        available_wires: &HashSet<FlatSigId>,
        available_outputs: &HashSet<FlatSigId>,
    ) -> FoldedAssertionPlan {
        self.plan_folded_assertions_subset(
            dom,
            reset_active,
            None,
            available_wires,
            available_outputs,
            self.domain_assertion_indices.get(&dom.clock),
        )
    }

    pub(crate) fn plan_folded_assertions_subset(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        allowed_asserts: Option<&HashSet<usize>>,
        available_wires: &HashSet<FlatSigId>,
        available_outputs: &HashSet<FlatSigId>,
        precomputed: Option<&DomainAssertionIndex<'a>>,
    ) -> FoldedAssertionPlan {
        if self.options.enable_trace || self.flat.assertions.is_empty() {
            return FoldedAssertionPlan::default();
        }

        let active_checks: Vec<(usize, &crate::flatten::FlatAssertion)> = self
            .flat
            .assertions
            .iter()
            .enumerate()
            .filter(|(ai, c)| {
                c.clock == dom.clock
                    && !(reset_active && c.disabled_on_reset)
                    && allowed_asserts.is_none_or(|s| s.contains(ai))
            })
            .collect();
        if active_checks.len() < 2 {
            return FoldedAssertionPlan::default();
        }

        let local_index;
        let assert_idx = if let Some(idx) = precomputed.or_else(|| self.domain_assertion_indices.get(&dom.clock)) {
            idx
        } else {
            local_index = DomainAssertionIndex::build_single(self.flat, dom);
            &local_index
        };
        let non_assert_readers = &assert_idx.non_assert_readers;
        let writer_counts = &assert_idx.writer_counts;
        let pred_defs = &assert_idx.pred_defs;
        let pred_assert_counts = if reset_active {
            &assert_idx.pred_assert_counts_reset
        } else {
            &assert_idx.pred_assert_counts_steady
        };

        let mut assert_wire_defs = WireDefs::default();
        let mut assert_wire_visited: FastSet<FlatSigId> = FastSet::default();
        let empty_unshadowed = HashSet::new();

        let is_eligible_pred = |pred: FlatSigId| -> bool {
            let info = self.flat.signal(pred);
            info.kind == SignalKind::Wire
                && info.width == 1
                && !non_assert_readers.contains(&pred)
                && pred_assert_counts.get(&pred) == Some(&1)
                && writer_counts.get(&pred) == Some(&1)
        };

        let mut plan = FoldedAssertionPlan::default();
        let mut idx = 0usize;
        while idx < active_checks.len() {
            let (first_global_idx, c0) = active_checks[idx];
            let mut end = idx + 1;
            while end < active_checks.len()
                && active_checks[end].1.disabled_on_reset == c0.disabled_on_reset
                && active_checks[end].1.message == c0.message
            {
                end += 1;
            }
            let run = &active_checks[idx..end];
            idx = end;

            if run.len() < 2 || !run.iter().all(|&(_, c)| is_eligible_pred(c.predicate)) {
                continue;
            }

            // Try MultiPortPopcountLte1 across all elements in `run`.
            let mut hit_sigs = Vec::with_capacity(run.len());
            let mut all_popcount = true;
            for &(_, c) in run {
                let expr = match pred_defs.get(&c.predicate) {
                    Some(PredDef::Assign(e)) => Some(*e),
                    Some(PredDef::CombBlock(stmts)) => match stmts {
                        [Stmt::Assign {
                            lhs: LValue::Whole { .. },
                            rhs: e,
                        }] => Some(e),
                        [Stmt::Assign {
                            lhs: LValue::Whole { .. },
                            rhs: Expr::Const(init),
                        }, Stmt::Assign {
                            lhs: LValue::Whole { .. },
                            rhs: e,
                        }] if init.as_u128() == Some(1) => Some(e),
                        _ => None,
                    },
                    None => None,
                };
                if let Some(e) = expr
                    && let Some(hs) = Self::extract_popcount_hit_sig(e)
                {
                    hit_sigs.push(hs);
                } else {
                    all_popcount = false;
                    break;
                }
            }
            if all_popcount
                && let Some(matrix) =
                    match_multiport_onehot_matrix(&hit_sigs, self.flat, available_wires)
            {
                for &(_, c) in run {
                    plan.folded_predicates.insert(c.predicate);
                }
                plan.groups
                    .push(FoldedAssertionGroup::MultiPortPopcountLte1 {
                        message: c0.message.clone(),
                        disabled_on_reset: c0.disabled_on_reset,
                        first_global_idx,
                        matrix,
                        count: run.len() as u32,
                    });
                continue;
            }

            // Try SingleIndexCombBlockAssert (2..=64 elements).
            if run.len() <= 64 {
                let mut skip_conds: Vec<Option<&Expr>> = Vec::with_capacity(run.len());
                let mut enq_conds: Vec<&Expr> = Vec::with_capacity(run.len());
                let mut body_exprs: Vec<&Expr> = Vec::with_capacity(run.len());
                let mut ok = true;
                for &(_, c) in run {
                    let Some(PredDef::CombBlock(stmts)) = pred_defs.get(&c.predicate) else {
                        ok = false;
                        break;
                    };
                    let [
                        Stmt::Assign {
                            lhs: LValue::Whole { .. },
                            rhs: Expr::Const(init),
                        },
                        outer_if,
                    ] = stmts
                    else {
                        ok = false;
                        break;
                    };
                    if init.as_u128() != Some(1) {
                        ok = false;
                        break;
                    }
                    let (skip_opt, inner_stmt) = match outer_if {
                        Stmt::If {
                            cond: skip_c,
                            then_stmts,
                            else_stmts,
                        } if then_stmts.is_empty() && else_stmts.len() == 1 => {
                            (Some(skip_c), &else_stmts[0])
                        }
                        Stmt::If {
                            cond:
                                Expr::Unary {
                                    op: UnaryOp::LogNot | UnaryOp::BitNot,
                                    operand: skip_c,
                                    width: 1,
                                },
                            then_stmts,
                            else_stmts,
                        } if else_stmts.is_empty()
                            && then_stmts.len() == 1
                            && matches!(&then_stmts[0], Stmt::If { .. }) =>
                        {
                            (Some(skip_c.as_ref()), &then_stmts[0])
                        }
                        other => (None, other),
                    };
                    let Stmt::If {
                        cond: enq_c,
                        then_stmts: inner_then,
                        else_stmts: inner_else,
                    } = inner_stmt
                    else {
                        ok = false;
                        break;
                    };
                    if !inner_else.is_empty() || inner_then.len() != 1 {
                        ok = false;
                        break;
                    }
                    let Stmt::Assign {
                        lhs: LValue::Whole { signal, .. },
                        rhs: body_e,
                    } = &inner_then[0]
                    else {
                        ok = false;
                        break;
                    };
                    if FlatSigId(signal.0) != c.predicate {
                        ok = false;
                        break;
                    }
                    skip_conds.push(skip_opt);
                    enq_conds.push(enq_c);
                    body_exprs.push(body_e);
                }
                if ok {
                    let mut cone_exprs: Vec<&Expr> = Vec::with_capacity(enq_conds.len() * 2);
                    cone_exprs.extend(enq_conds.iter().copied());
                    cone_exprs.extend(skip_conds.iter().flatten().copied());
                    self.wire_def_index.extend_safe_for_exprs(
                        self.flat,
                        &cone_exprs,
                        &empty_unshadowed,
                        &[available_wires],
                        &[available_outputs],
                        None,
                        &mut assert_wire_visited,
                        &mut assert_wire_defs,
                    );
                }
                if ok
                    && let Some(IndexedGuard::SingleIndex {
                        idx_expr,
                        inv_guards,
                        slot_guards,
                    }) = parse_indexed_guard(&enq_conds, &assert_wire_defs, &self.guaranteed_onehot)
                    && let Some(body) = parse_indexed_expr(&body_exprs)
                {
                    let mut parsed_skip: Option<(Vec<Expr>, Vec<OrMaskTerm>)> = None;
                    if skip_conds.iter().all(|s| s.is_none()) {
                        parsed_skip = Some((Vec::new(), Vec::new()));
                    } else if skip_conds.iter().all(|s| s.is_some()) {
                        let mut leaf_lists: Vec<Vec<&Expr>> = Vec::with_capacity(run.len());
                        for sc in skip_conds.iter().flatten() {
                            let mut leaves = Vec::new();
                            collect_bitor_cond_leaves_with_wires(
                                sc,
                                &assert_wire_defs,
                                0,
                                &mut leaves,
                            );
                            leaf_lists.push(leaves);
                        }
                        let m_leaves = leaf_lists[0].len();
                        if m_leaves > 0 && leaf_lists.iter().all(|ls| ls.len() == m_leaves) {
                            let mut skip_invs = Vec::new();
                            let mut var_conds: Vec<Option<Expr>> = vec![None; run.len()];
                            for col_i in 0..m_leaves {
                                let col: Vec<&Expr> =
                                    leaf_lists.iter().map(|ls| ls[col_i]).collect();
                                if col.iter().all(|e| *e == col[0]) {
                                    skip_invs.push(col[0].clone());
                                } else {
                                    for (slot_i, &e) in col.iter().enumerate() {
                                        var_conds[slot_i] = Some(match &var_conds[slot_i] {
                                            None => e.clone(),
                                            Some(prev) => Expr::Binary {
                                                op: BinaryOp::BitOr,
                                                lhs: Box::new(prev.clone()),
                                                rhs: Box::new(e.clone()),
                                                width: 1,
                                            },
                                        });
                                    }
                                }
                            }
                            if var_conds.iter().all(|v| v.is_none()) {
                                parsed_skip = Some((skip_invs, Vec::new()));
                            } else if var_conds.iter().all(|v| v.is_some()) {
                                let refs: Vec<&Expr> = var_conds.iter().flatten().collect();
                                if let Some(terms) = parse_or_mask_terms(&refs, &assert_wire_defs)
                                {
                                    parsed_skip = Some((skip_invs, terms));
                                }
                            }
                        }
                    }

                    if let Some((skip_invs, skip_terms)) = parsed_skip {
                        // Verify all expressions read only in-scope wires, outputs, inputs, or regs.
                        let mut all_reads = HashSet::new();
                        for e in &skip_invs {
                            collect_expr_sigs(e, &mut all_reads);
                        }
                        for t in &skip_terms {
                            match t {
                                OrMaskTerm::MaskSlice {
                                    sig, inv_guards, ..
                                } => {
                                    all_reads.insert(*sig);
                                    for g in inv_guards {
                                        collect_expr_sigs(g, &mut all_reads);
                                    }
                                }
                                OrMaskTerm::SingleIndexEq {
                                    idx_expr,
                                    inv_guards,
                                } => {
                                    collect_expr_sigs(idx_expr, &mut all_reads);
                                    for g in inv_guards {
                                        collect_expr_sigs(g, &mut all_reads);
                                    }
                                }
                            }
                        }
                        collect_expr_sigs(&idx_expr, &mut all_reads);
                        for g in &inv_guards {
                            collect_expr_sigs(g, &mut all_reads);
                        }
                        for sg in &slot_guards {
                            collect_indexed_expr_sigs(sg, &mut all_reads);
                        }
                        collect_indexed_expr_sigs(&body, &mut all_reads);
                        let all_in_scope = all_reads.iter().all(|s| match self.flat.signal(*s).kind {
                            SignalKind::Wire => available_wires.contains(s),
                            SignalKind::PortOutput => available_outputs.contains(s),
                            SignalKind::PortInput | SignalKind::Reg => true,
                        });
                        if all_in_scope {
                            for &(_, c) in run {
                                plan.folded_predicates.insert(c.predicate);
                            }
                            plan.groups
                                .push(FoldedAssertionGroup::SingleIndexCombBlockAssert {
                                    message: c0.message.clone(),
                                    disabled_on_reset: c0.disabled_on_reset,
                                    first_global_idx,
                                    count: run.len() as u32,
                                    skip_invs,
                                    skip_terms,
                                    idx_expr,
                                    inv_guards,
                                    slot_guards,
                                    body,
                                });
                        }
                    }
                }
            }
        }

        plan
    }

    pub(crate) fn emit_assertion_failure(&mut self, dom: &ClockDomainAnalysis, message: &str) {
        if self.is_gpu() {
            let aid = self.next_assert_id;
            self.next_assert_id += 1;
            self.line("neo_assert_failed = 1u;");
            self.line(&format!("neo_assert_id = {aid}u;"));
            if let Some(label) = self.assert_exit_label.clone() {
                self.line(&format!("goto {label};"));
                self.assert_exit_used = true;
            } else {
                self.line("return;");
            }
            return;
        }
        let msg = escape_c_str(message);
        if let PartitionEmitMode::ParallelStep { part_id } = self.part_ctx {
            let idx = self.cur_assert_idx;
            self.line(&format!("if ({idx}u < part_{part_id}_.assert_idx) {{"));
            self.indent += 1;
            self.line(&format!("part_{part_id}_.assert_idx = {idx}u;"));
            self.line(&format!("part_{part_id}_.assert_fail = \"{msg}\";"));
            self.indent -= 1;
            self.line("}");
            return;
        }
        self.line(&format!("neo_assertion_failure = \"{msg}\";"));
        if self.options.enable_trace {
            let cname = cpp_ident(&self.flat.clocks[dom.clock.0 as usize].name);
            self.line(&format!(
                "if (trace_enabled && (nw_fp_ || vcd_fp_)) {{ eval_comb(); trace_record(\"{cname}\", false); }}"
            ));
        }
        if let Some(label) = self.assert_exit_label.clone() {
            self.line(&format!("if (neo_capture_assertions) goto {label};"));
            self.assert_exit_used = true;
        } else if self.assert_return_bool {
            self.line("if (neo_capture_assertions) return true;");
        } else {
            self.line("if (neo_capture_assertions) return;");
        }
        self.line("std::fprintf(stderr, \"%s\\n\", neo_assertion_failure);");
        self.line("std::exit(EXIT_FAILURE);");
    }

    pub(crate) fn emit_assertions_only(
        &mut self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        assertion_plan: &FoldedAssertionPlan,
        scope: &ReadScope<'_>,
    ) {
        self.emit_assertions_only_subset(dom, reset_active, None, assertion_plan, scope);
    }

    pub(crate) fn emit_assertions_only_subset(
        &mut self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        allowed_asserts: Option<&HashSet<usize>>,
        assertion_plan: &FoldedAssertionPlan,
        scope: &ReadScope<'_>,
    ) {
        for grp in &assertion_plan.groups {
            match grp {
                FoldedAssertionGroup::MultiPortPopcountLte1 {
                    message,
                    disabled_on_reset,
                    first_global_idx,
                    matrix,
                    count,
                } => {
                    if reset_active && *disabled_on_reset {
                        continue;
                    }
                    let p_cnt = matrix.ports.len();
                    let base_slot = matrix.base_slot;
                    let end_slot = base_slot + *count;
                    let mut aa_vars = Vec::with_capacity(p_cnt);
                    let mut ad_vars = Vec::with_capacity(p_cnt);
                    for port in &matrix.ports {
                        let pe = self.fresh_tmp("ae");
                        let pd = self.fresh_tmp("ad");
                        let pa = self.fresh_tmp("aa");
                        let en_s = self
                            .emit_expr(&port.en, scope)
                            .expect("folded assert en_expr");
                        let dst_s = self
                            .emit_expr(&port.dst, scope)
                            .expect("folded assert dst_expr");
                        let en_bool = to_bool_expr(&en_s, port.en.width());
                        self.line(&format!("const bool {pe} = {en_bool};"));
                        self.line(&format!(
                            "const uint64_t {pd} = {pe} ? static_cast<uint64_t>({dst_s}) : 0ULL;"
                        ));
                        let exact_pow2 = port.dst.width() < 32
                            && end_slot == (1u32 << port.dst.width())
                            && base_slot == 0;
                        let range_cond = if exact_pow2 {
                            String::new()
                        } else if base_slot == 0 {
                            format!(" && ({pd} < {end_slot}ULL)")
                        } else if port.dst.width() < 32
                            && end_slot == (1u32 << port.dst.width())
                        {
                            format!(" && ({pd} >= {base_slot}ULL)")
                        } else {
                            format!(" && ({pd} >= {base_slot}ULL) && ({pd} < {end_slot}ULL)")
                        };
                        self.line(&format!("const bool {pa} = {pe}{range_cond};"));
                        aa_vars.push(pa);
                        ad_vars.push(pd);
                    }
                    let mut pair_parts = Vec::new();
                    for p in 0..p_cnt {
                        let mut inner = Vec::new();
                        for q in (p + 1)..p_cnt {
                            inner.push(format!("({} && ({} == {}))", aa_vars[q], ad_vars[p], ad_vars[q]));
                        }
                        if !inner.is_empty() {
                            pair_parts.push(format!("({} && ({}))", aa_vars[p], inner.join(" || ")));
                        }
                    }
                    if !pair_parts.is_empty() {
                        self.line(&format!(
                            "if (__builtin_expect({}, 0)) {{",
                            pair_parts.join(" || ")
                        ));
                        self.indent += 1;
                        self.cur_assert_idx = *first_global_idx;
                        self.emit_assertion_failure(dom, message);
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                FoldedAssertionGroup::SingleIndexCombBlockAssert {
                    message,
                    disabled_on_reset,
                    first_global_idx,
                    count,
                    skip_invs,
                    skip_terms,
                    idx_expr,
                    inv_guards,
                    slot_guards,
                    body,
                } => {
                    if reset_active && *disabled_on_reset {
                        continue;
                    }
                    let mut pre_conds = Vec::new();
                    for si in skip_invs {
                        let ss = self.emit_expr(si, scope).expect("folded assert skip_inv");
                        pre_conds.push(format!("!{}", to_bool_expr(&ss, si.width())));
                    }
                    for ig in inv_guards {
                        let gs = self.emit_expr(ig, scope).expect("folded assert inv_guard");
                        pre_conds.push(to_bool_expr(&gs, ig.width()));
                    }
                    let has_pre = !pre_conds.is_empty();
                    if has_pre {
                        self.line(&format!("if ({}) {{", pre_conds.join(" && ")));
                        self.indent += 1;
                    }
                    let iv = self.fresh_tmp("ai");
                    let idx_s = self
                        .emit_expr(idx_expr, scope)
                        .expect("folded assert idx_expr");
                    self.line(&format!("const uint64_t {iv} = static_cast<uint64_t>({idx_s});"));
                    let mut check_conds = Vec::new();
                    let exact_pow2 = idx_expr.width() < 32 && *count == (1u32 << idx_expr.width());
                    if !exact_pow2 {
                        check_conds.push(format!("({iv} < {count}ULL)"));
                    }
                    if !skip_terms.is_empty() {
                        let sm = self
                            .emit_or_terms_mask(skip_terms, *count, scope)
                            .expect("folded assert skip_terms");
                        check_conds.push(format!("((({sm} >> {iv}) & 1ULL) == 0ULL)"));
                    }
                    for sg in slot_guards {
                        let sgs = self
                            .emit_indexed_expr(sg, &iv, *count, scope)
                            .expect("folded assert slot_guard");
                        check_conds.push(to_bool_expr(&sgs, sg.width()));
                    }
                    let body_s = self
                        .emit_indexed_expr(body, &iv, *count, scope)
                        .expect("folded assert body");
                    check_conds.push(format!("!{}", to_bool_expr(&body_s, body.width())));
                    self.line(&format!(
                        "if (__builtin_expect(({}), 0)) {{",
                        check_conds.join(" && ")
                    ));
                    self.indent += 1;
                    self.cur_assert_idx = *first_global_idx;
                    self.emit_assertion_failure(dom, message);
                    self.indent -= 1;
                    self.line("}");
                    if has_pre {
                        self.indent -= 1;
                        self.line("}");
                    }
                }
            }
        }

        let rem_checks: Vec<(usize, &crate::flatten::FlatAssertion)> = self
            .flat
            .assertions
            .iter()
            .enumerate()
            .filter(|(ai, c)| {
                c.clock == dom.clock
                    && !(reset_active && c.disabled_on_reset)
                    && allowed_asserts.is_none_or(|s| s.contains(ai))
                    && !assertion_plan.folded_predicates.contains(&c.predicate)
            })
            .collect();
        for chunk in rem_checks.chunks(16) {
            if chunk.len() == 1 {
                let (ai, check) = chunk[0];
                let pred = self.read_sig(check.predicate, scope);
                self.line(&format!("if (__builtin_expect(!({pred}), 0)) {{"));
                self.indent += 1;
                self.cur_assert_idx = ai;
                self.emit_assertion_failure(dom, &check.message);
                self.indent -= 1;
                self.line("}");
            } else {
                let mut preds = Vec::with_capacity(chunk.len());
                for &(_, check) in chunk {
                    preds.push(format!("({})", self.read_sig(check.predicate, scope)));
                }
                self.line(&format!(
                    "if (__builtin_expect((({}) == 0), 0)) {{",
                    preds.join(" & ")
                ));
                self.indent += 1;
                for &(ai, check) in chunk {
                    let pred = self.read_sig(check.predicate, scope);
                    self.line(&format!("if (!({pred})) {{"));
                    self.indent += 1;
                    self.cur_assert_idx = ai;
                    self.emit_assertion_failure(dom, &check.message);
                    self.indent -= 1;
                    self.line("}");
                }
                self.indent -= 1;
                self.line("}");
            }
        }
    }

    pub(crate) fn emit_edge_effects(
        &mut self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        assertion_plan: &FoldedAssertionPlan,
        scope: &ReadScope<'_>,
    ) {
        self.emit_assertions_only(dom, reset_active, assertion_plan, scope);
        for (i, ram) in self.flat.memories.iter().enumerate() {
            if ram.active_on_clock(dom.clock) {
                self.emit_memory_edge_for_clock(i, ram, dom.clock, scope);
            }
        }
    }

    pub(crate) fn seed_assertion_guard_uses_subset(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        assertion_plan: &FoldedAssertionPlan,
        allowed_asserts: Option<&HashSet<usize>>,
    ) -> (HashSet<FlatSigId>, Vec<(FlatSigId, HashSet<FlatSigId>)>) {
        let mut unconditional_reads: HashSet<FlatSigId> = HashSet::new();
        let mut extra_guarded_reads: Vec<(FlatSigId, HashSet<FlatSigId>)> = Vec::new();
        for (ai, check) in self.flat.assertions.iter().enumerate() {
            if check.clock == dom.clock
                && !(reset_active && check.disabled_on_reset)
                && allowed_asserts.is_none_or(|s| s.contains(&ai))
                && !assertion_plan.folded_predicates.contains(&check.predicate)
            {
                unconditional_reads.insert(check.predicate);
            }
        }
        for grp in &assertion_plan.groups {
            match grp {
                FoldedAssertionGroup::MultiPortPopcountLte1 {
                    disabled_on_reset,
                    matrix,
                    ..
                } => {
                    if reset_active && *disabled_on_reset {
                        continue;
                    }
                    for port in &matrix.ports {
                        collect_expr_sigs(&port.en, &mut unconditional_reads);
                        let mut pg = HashSet::new();
                        collect_positive_guard_sigs(&port.en, &mut pg);
                        let mut ds = HashSet::new();
                        collect_expr_sigs(&port.dst, &mut ds);
                        for s in ds {
                            if pg.is_empty() {
                                unconditional_reads.insert(s);
                            } else {
                                extra_guarded_reads.push((s, pg.clone()));
                            }
                        }
                    }
                }
                FoldedAssertionGroup::SingleIndexCombBlockAssert {
                    disabled_on_reset,
                    skip_invs,
                    skip_terms,
                    idx_expr,
                    inv_guards,
                    slot_guards,
                    body,
                    ..
                } => {
                    if reset_active && *disabled_on_reset {
                        continue;
                    }
                    for si in skip_invs {
                        collect_expr_sigs(si, &mut unconditional_reads);
                    }
                    let mut active_g = HashSet::new();
                    for ig in inv_guards {
                        collect_expr_sigs(ig, &mut unconditional_reads);
                        collect_positive_guard_sigs(ig, &mut active_g);
                    }
                    let mut push_guarded = |rs: HashSet<FlatSigId>, gs: &HashSet<FlatSigId>| {
                        for s in rs {
                            if gs.is_empty() {
                                unconditional_reads.insert(s);
                            } else {
                                extra_guarded_reads.push((s, gs.clone()));
                            }
                        }
                    };
                    let mut idx_rs = HashSet::new();
                    collect_expr_sigs(idx_expr, &mut idx_rs);
                    push_guarded(idx_rs, &active_g);
                    for term in skip_terms {
                        match term {
                            OrMaskTerm::MaskSlice {
                                sig,
                                inv_guards: t_invs,
                                ..
                            } => {
                                let mut tg = active_g.clone();
                                for g in t_invs {
                                    let mut rs = HashSet::new();
                                    collect_expr_sigs(g, &mut rs);
                                    push_guarded(rs, &tg);
                                    collect_positive_guard_sigs(g, &mut tg);
                                }
                                push_guarded(HashSet::from([*sig]), &tg);
                            }
                            OrMaskTerm::SingleIndexEq {
                                idx_expr: tidx,
                                inv_guards: t_invs,
                            } => {
                                let mut tg = active_g.clone();
                                for g in t_invs {
                                    let mut rs = HashSet::new();
                                    collect_expr_sigs(g, &mut rs);
                                    push_guarded(rs, &tg);
                                    collect_positive_guard_sigs(g, &mut tg);
                                }
                                let mut rs = HashSet::new();
                                collect_expr_sigs(tidx, &mut rs);
                                push_guarded(rs, &tg);
                            }
                        }
                    }
                    let collect_ie_guarded = |ie: &IndexedExpr,
                                              gs: &HashSet<FlatSigId>,
                                              extra: &mut Vec<(FlatSigId, HashSet<FlatSigId>)>,
                                              uncond: &mut HashSet<FlatSigId>| {
                        let mut rs = HashSet::new();
                        collect_indexed_expr_sigs(ie, &mut rs);
                        for s in rs {
                            if gs.is_empty() {
                                uncond.insert(s);
                            } else {
                                extra.push((s, gs.clone()));
                            }
                        }
                    };
                    for sg in slot_guards {
                        collect_ie_guarded(sg, &active_g, &mut extra_guarded_reads, &mut unconditional_reads);
                    }
                    collect_ie_guarded(body, &active_g, &mut extra_guarded_reads, &mut unconditional_reads);
                }
            }
        }
        (unconditional_reads, extra_guarded_reads)
    }

    /// Computes the backward combinational cone of active steady-state assertions on `dom.clock`.
    pub(crate) fn plan_assert_cone(&self, dom: &ClockDomainAnalysis) -> AssertConePlan {
        let mut owned_comb: HashSet<CombNode> = HashSet::new();
        for d in &self.analyzed.domains {
            for isl in &d.fused_islands {
                owned_comb.extend(isl.owned_comb_nodes.iter().copied());
            }
        }

        let topo = &self.analyzed.comb_topo;
        let mut node_reads: Vec<Vec<FlatSigId>> = Vec::with_capacity(topo.len());
        let mut drivers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut rs = HashSet::new();
        let mut ws = Vec::new();
        for (idx, &cnode) in topo.iter().enumerate() {
            if owned_comb.contains(&cnode) {
                node_reads.push(Vec::new());
                continue;
            }
            ws.clear();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            ws.sort_unstable_by_key(|s| s.0);
            ws.dedup();
            for &w in &ws {
                drivers_by_sig.entry(w).or_default().push(idx);
            }
            rs.clear();
            collect_comb_node_read_sigs(cnode, self.flat, &mut rs);
            node_reads.push(rs.iter().copied().collect());
        }

        let mut visited_sigs: HashSet<FlatSigId> = HashSet::new();
        let mut queue: VecDeque<FlatSigId> = VecDeque::new();
        for check in &self.flat.assertions {
            if check.clock == dom.clock && visited_sigs.insert(check.predicate) {
                queue.push_back(check.predicate);
            }
        }
        let mut visited_nodes: HashSet<usize> = HashSet::new();
        while let Some(sig) = queue.pop_front() {
            let kind = self.flat.signal(sig).kind;
            if kind == SignalKind::Reg
                || kind == SignalKind::PortInput
                || self.analyzed.ring_output_regs.contains_key(&sig)
            {
                continue;
            }
            if let Some(drivers) = drivers_by_sig.get(&sig) {
                for &nidx in drivers {
                    if visited_nodes.insert(nidx) {
                        for &rsig in &node_reads[nidx] {
                            if visited_sigs.insert(rsig) {
                                queue.push_back(rsig);
                            }
                        }
                    }
                }
            }
        }
        let mut node_indices: Vec<usize> = visited_nodes.into_iter().collect();
        node_indices.sort_unstable();
        let assert_cone_nodes: Vec<CombNode> =
            node_indices.into_iter().map(|idx| topo[idx]).collect();

        let mut available_wires = self.cached_state_wire_set.clone();
        let mut available_outputs = self.cached_state_output_set.clone();
        for &cnode in &assert_cone_nodes {
            ws.clear();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            for &sig in &ws {
                match self.flat.signal(sig).kind {
                    SignalKind::Wire => {
                        available_wires.insert(sig);
                    }
                    SignalKind::PortOutput => {
                        available_outputs.insert(sig);
                    }
                    SignalKind::PortInput | SignalKind::Reg => {}
                }
            }
        }

        let assertion_plan =
            self.plan_folded_assertions(dom, false, &available_wires, &available_outputs);
        let (unconditional_reads, extra_guarded_reads) =
            self.seed_assertion_guard_uses_subset(dom, false, &assertion_plan, None);
        let non_scalar_regs: HashSet<FlatSigId> = self.unpacked_arrays.keys().copied().collect();
        let empty_wdefs = WireDefs::default();
        let empty_set = HashSet::new();
        let guard_plan = plan_pre_seq_guards(
            &assert_cone_nodes,
            &[],
            &empty_wdefs,
            &self.guaranteed_onehot,
            &unconditional_reads,
            &extra_guarded_reads,
            &self.cached_state_wire_set,
            &self.cached_state_output_set,
            &non_scalar_regs,
            &empty_set,
            &empty_set,
            self.flat,
        );
        let live_nodes: Vec<CombNode> = assert_cone_nodes
            .into_iter()
            .filter(|cnode| {
                ws.clear();
                collect_comb_node_written_sigs(*cnode, self.flat, &mut ws);
                ws.is_empty() || !ws.iter().all(|s| guard_plan.dead_sigs.contains(s))
            })
            .collect();
        let mut external_uses = unconditional_reads;
        for (s, _) in &extra_guarded_reads {
            external_uses.insert(*s);
        }
        self.collect_assertion_reads_for_dom(dom, false, &assertion_plan, &mut external_uses);
        for gs in guard_plan.node_guards.values() {
            external_uses.extend(gs.iter().copied());
        }
        AssertConePlan {
            live_nodes,
            guard_plan,
            external_uses,
            assertion_plan,
        }
    }

    pub(crate) fn emit_check_assertions_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        plan: &AssertConePlan,
    ) -> Result<(), SimError> {
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let empty_overrides = HashMap::new();
        self.emit_clustered_comb_nodes(
            &plan.live_nodes,
            &plan.guard_plan.node_guards,
            &plan.external_uses,
            &empty_overrides,
            &mut dst_map,
            &mut local_wires,
        )?;
        let empty_ring = HashMap::new();
        let ascope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &empty_ring,
        };
        self.emit_assertions_only(dom, false, &plan.assertion_plan, &ascope);
        self.line("return false;");
        Ok(())
    }

    pub(crate) fn seed_domain_guard_uses(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        assertion_plan: &FoldedAssertionPlan,
    ) -> (HashSet<FlatSigId>, Vec<(FlatSigId, HashSet<FlatSigId>)>) {
        self.seed_domain_guard_uses_subset(dom, reset_active, assertion_plan, None, None, None)
    }

    pub(crate) fn seed_domain_guard_uses_subset(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        assertion_plan: &FoldedAssertionPlan,
        allowed_asserts: Option<&HashSet<usize>>,
        allowed_mems: Option<&HashSet<usize>>,
        allowed_islands: Option<&HashSet<usize>>,
    ) -> (HashSet<FlatSigId>, Vec<(FlatSigId, HashSet<FlatSigId>)>) {
        let (mut unconditional_reads, mut extra_guarded_reads) =
            self.seed_assertion_guard_uses_subset(dom, reset_active, assertion_plan, allowed_asserts);
        for (mi, ram) in self.flat.memories.iter().enumerate() {
            if allowed_mems.is_some_and(|s| !s.contains(&mi)) {
                continue;
            }
            if ram.synchronous && ram.read_clock == dom.clock {
                if let Some(en) = ram.read_enable {
                    unconditional_reads.insert(en);
                    extra_guarded_reads.push((ram.raddr, HashSet::from([en])));
                } else {
                    unconditional_reads.insert(ram.raddr);
                }
            }
            if ram.clock == dom.clock {
                let mut ram_guard = HashSet::new();
                if let Some(en) = ram.enable {
                    unconditional_reads.insert(en);
                    ram_guard.insert(en);
                }
                let mut push_guarded_or_uncond = |sig: FlatSigId, gs: &HashSet<FlatSigId>| {
                    if gs.is_empty() {
                        unconditional_reads.insert(sig);
                    } else {
                        extra_guarded_reads.push((sig, gs.clone()));
                    }
                };
                push_guarded_or_uncond(ram.wmask, &ram_guard);
                let bytes = ram.width / 8;
                let mut w_guard = ram_guard;
                if ram.writes >= 1
                    && bytes > 0
                    && bytes <= 64
                    && self.flat.signal(ram.wmask).width <= 64
                {
                    w_guard.insert(ram.wmask);
                }
                push_guarded_or_uncond(ram.waddr, &w_guard);
                push_guarded_or_uncond(ram.wdata, &w_guard);
            }
        }
        for (ii, isl) in dom.fused_islands.iter().enumerate() {
            if allowed_islands.is_some_and(|s| !s.contains(&ii)) {
                continue;
            }
            if !(reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset) {
                if let Some(gate) = &isl.gate {
                    let mut gate_sigs = HashSet::new();
                    collect_expr_sigs(gate, &mut gate_sigs);
                    unconditional_reads.extend(gate_sigs);
                    let mut ig = HashSet::new();
                    collect_positive_guard_sigs(gate, &mut ig);
                    for &s in &isl.input_signals {
                        if ig.is_empty() {
                            unconditional_reads.insert(s);
                        } else {
                            extra_guarded_reads.push((s, ig.clone()));
                        }
                    }
                } else {
                    unconditional_reads.extend(isl.input_signals.iter().copied());
                }
            }
        }
        if allowed_mems.is_none() && allowed_islands.is_none() {
            for inst in &self.flat.submodule_insts {
                if inst.clock == Some(dom.clock) {
                    unconditional_reads.extend(inst.edge_input_sigs.iter().copied());
                    if !inst.reset_matches_parent_primary
                        && let Some(rsig) = inst.reset_sig
                    {
                        unconditional_reads.insert(rsig);
                    }
                }
            }
        }
        (unconditional_reads, extra_guarded_reads)
    }

    pub(crate) fn emit_shadow_snapshots(
        &mut self,
        regs: &[FlatSigId],
        read_overrides: &mut HashMap<FlatSigId, String>,
    ) {
        for &r in regs {
            let rname = &self.sig_names[r.0 as usize];
            let old_name = format!("_old_{rname}");
            let src_expr = self.reg_read_expr(r);
            if let Some(&ua) = self.unpacked_arrays.get(&r) {
                self.line(&format!(
                    "std::array<{}, {}> {old_name} = {src_expr};",
                    cpp_type(ua.elem_w),
                    ua.count
                ));
            } else {
                let w = self.flat.signal(r).width;
                self.line(&format!("{} {old_name} = {src_expr};", cpp_type(w)));
            }
            read_overrides.insert(r, old_name);
        }
    }

    pub(crate) fn emit_island_eval(
        &mut self,
        isl: &PipelineIsland,
        strip_en: Option<FlatSigId>,
        scope: &ReadScope<'_>,
    ) -> Result<(), SimError> {
        let args: Vec<String> = isl
            .input_signals
            .iter()
            .map(|&s| self.read_sig(s, scope))
            .collect();
        let id = isl.id;
        let stripped = matches!(
            (&isl.gate, strip_en),
            (Some(Expr::Signal { id: gid, width: 1 }), Some(se)) if FlatSigId(gid.0) == se
        );
        if let Some(gate) = &isl.gate
            && !stripped
        {
            let en = self.emit_cond_bool(gate, scope)?;
            self.line(&format!("const bool _pipe_en_{id} = {en};"));
            self.line(&format!("PipeOut_{id} _pipe_next_{id}{{}};"));
            self.line(&format!(
                "if (_pipe_en_{id}) _pipe_next_{id} = eval_pipe_{id}({});",
                args.join(", ")
            ));
        } else {
            self.line(&format!(
                "PipeOut_{id} _pipe_next_{id} = eval_pipe_{id}({});",
                args.join(", ")
            ));
        }
        Ok(())
    }

    pub(crate) fn emit_island_commit(&mut self, isl: &PipelineIsland, strip_en: Option<FlatSigId>) {
        let id = isl.id;
        let stripped = matches!(
            (&isl.gate, strip_en),
            (Some(Expr::Signal { id: gid, width: 1 }), Some(se)) if FlatSigId(gid.0) == se
        );
        let needs_guard = isl.gate.is_some() && !stripped;
        if needs_guard {
            self.line(&format!("if (_pipe_en_{id}) {{"));
            self.indent += 1;
        }
        if self.is_gpu() {
            self.line(&format!(
                "store_pipe_ring_{id}(_tile, _lane, _tile->pipe_head_{id}.v[_lane], _pipe_next_{id});"
            ));
            self.line(&format!(
                "if (++_tile->pipe_head_{id}.v[_lane] == {}u) _tile->pipe_head_{id}.v[_lane] = 0u;",
                isl.depth
            ));
        } else {
            let ring_expr = self.pipe_ring_expr(id);
            let head_expr = self.pipe_head_expr(id);
            self.line(&format!("{ring_expr}[{head_expr}] = _pipe_next_{id};"));
            self.line(&format!(
                "if (++{head_expr} == {}) {head_expr} = 0;",
                isl.depth
            ));
        }
        if needs_guard {
            self.indent -= 1;
            self.line("}");
        }
        if !self.is_gpu()
            && self.part_ctx != PartitionEmitMode::None
            && let Some(pp) = self.active_partition_plan
            && pp.boundary_islands.contains(&id)
            && let Some(&k) = pp.island_owner.get(&id)
        {
            let ring_expr = self.pipe_ring_expr(id);
            let head_expr = self.pipe_head_expr(id);
            let bank = match self.part_ctx {
                PartitionEmitMode::Serial => "parity_",
                PartitionEmitMode::ParallelStep { .. } => "_nxt",
                PartitionEmitMode::ParallelPostOut { .. } | PartitionEmitMode::None => {
                    unreachable!()
                }
            };
            self.line(&format!(
                "boundary_[{bank}].p{k}.pipe_out_{id} = {ring_expr}[{head_expr}];"
            ));
        }
    }

    pub(crate) fn collect_wire_def_closure(
        &self,
        seeds: &HashSet<FlatSigId>,
        wire_defs: &WireDefs<'_>,
    ) -> HashSet<FlatSigId> {
        let mut out = HashSet::new();
        let mut stack: Vec<FlatSigId> = seeds.iter().copied().collect();
        let mut visited = HashSet::new();
        while let Some(s) = stack.pop() {
            if !visited.insert(s) {
                continue;
            }
            if let Some(&expr) = wire_defs.get(&s) {
                let mut rs = HashSet::new();
                collect_expr_sigs(expr, &mut rs);
                for r in rs {
                    out.insert(r);
                    stack.push(r);
                }
            }
        }
        out
    }

    pub(crate) fn emit_clustered_comb_nodes(
        &mut self,
        nodes: &[CombNode],
        node_guards: &HashMap<CombNode, Vec<FlatSigId>>,
        external_uses: &HashSet<FlatSigId>,
        base_overrides: &HashMap<FlatSigId, String>,
        dst_map: &mut HashMap<FlatSigId, String>,
        out_local_wires: &mut HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        #[derive(Copy, Clone)]
        enum ClusterItem {
            Node(CombNode),
            SliceMux(usize),
        }

        let empty_skip = HashSet::new();
        let scheduled = schedule_comb_nodes_by_guard(nodes, node_guards, &empty_skip, self.flat);
        let mut case_ext_uses = external_uses.clone();
        for &cnode in &scheduled {
            if let Some(gs) = node_guards.get(&cnode) {
                case_ext_uses.extend(gs.iter().copied());
            }
        }
        let case_sinks = find_case_sinks(&scheduled, &case_ext_uses, &empty_skip, self.flat);
        let raw_visible_nodes: Vec<ClusterItem> = scheduled
            .into_iter()
            .filter(|n| !case_sinks.sunk_nodes.contains(n))
            .map(ClusterItem::Node)
            .collect();

        let raw_guards_per_pos: Vec<&[FlatSigId]> = raw_visible_nodes
            .iter()
            .map(|it| match *it {
                ClusterItem::Node(n) => node_guards.get(&n).map(Vec::as_slice).unwrap_or(&[]),
                ClusterItem::SliceMux(_) => &[],
            })
            .collect();

        let case_children = build_case_children(&case_sinks);
        let (visible_items, guards_per_pos, slice_mux_updates) = collapse_comb_slice_mux_items(
            raw_visible_nodes,
            raw_guards_per_pos,
            |it| match it {
                ClusterItem::Node(n) => Some(n),
                ClusterItem::SliceMux(_) => None,
            },
            ClusterItem::SliceMux,
            &case_children,
            self.flat,
            &self.unpacked_arrays,
        );
        let mut sig_positions: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut all_written_wires: Vec<FlatSigId> = Vec::new();
        for (pos, &it) in visible_items.iter().enumerate() {
            match it {
                ClusterItem::Node(cnode) => {
                    collect_case_subtree_positions(
                        cnode,
                        pos,
                        &case_children,
                        self.flat,
                        dst_map,
                        base_overrides,
                        &mut sig_positions,
                        &mut all_written_wires,
                    );
                }
                ClusterItem::SliceMux(si) => {
                    collect_slice_mux_positions(
                        &slice_mux_updates[si],
                        pos,
                        dst_map,
                        base_overrides,
                        &mut sig_positions,
                        &mut all_written_wires,
                    );
                }
            }
        }
        for (pos, gs) in guards_per_pos.iter().enumerate() {
            for &g in *gs {
                if !dst_map.contains_key(&g) && !base_overrides.contains_key(&g) {
                    sig_positions.entry(g).or_default().push(pos);
                }
            }
        }
        all_written_wires.sort();
        all_written_wires.dedup();
        all_written_wires.retain(|s| self.flat.signal(*s).width > 0 && !dst_map.contains_key(s));

        // Elide redundant whole-wire copies on single-writer wires (wide-only on GPU; all widths on untraced CPU).
        let guard_span = GuardSpanIndex::build(&guards_per_pos);
        let mut alias_nodes: HashSet<CombNode> = HashSet::new();
        let mut alias_exprs: HashMap<FlatSigId, String> = HashMap::new();
        let mut alias_src_sig: HashMap<FlatSigId, FlatSigId> = HashMap::new();
        if self.is_gpu() || !self.options.enable_trace {
            let depth0_set: HashSet<FlatSigId> = all_written_wires
                .iter()
                .copied()
                .filter(|&sig| {
                    let force_top = external_uses.contains(&sig)
                        || self.cached_state_wire_set.contains(&sig)
                        || self.flat.signal(sig).kind == SignalKind::PortOutput;
                    force_top || guard_span.span_lcp(sig_positions.get(&sig)).is_none()
                })
                .collect();
            let item_nodes: Vec<Option<CombNode>> = visible_items
                .iter()
                .map(|it| match *it {
                    ClusterItem::Node(n) => Some(n),
                    ClusterItem::SliceMux(_) => None,
                })
                .collect();
            let excluded: HashSet<FlatSigId> = dst_map.keys().copied().collect();
            let mut extra_writes: HashMap<usize, Vec<FlatSigId>> = HashMap::new();
            for (pos, &it) in visible_items.iter().enumerate() {
                if let ClusterItem::SliceMux(si) = it {
                    extra_writes.insert(pos, vec![slice_mux_updates[si].dst_sig]);
                }
            }
            let alias_plan = self.plan_gpu_wide_wire_aliases(
                &item_nodes,
                &extra_writes,
                &guards_per_pos,
                &case_children,
                &sig_positions,
                &depth0_set,
                &excluded,
                false,
                base_overrides,
                true,
                false,
            );
            alias_nodes = alias_plan.alias_nodes;
            alias_exprs = alias_plan.alias_exprs;
            alias_src_sig = alias_plan.alias_src_sig;
            all_written_wires.retain(|s| !alias_exprs.contains_key(s));
        }

        // Partition written wires into outer scope (CPU depth 0, or externally live on GPU),
        // GPU inner depth 0, and guard-anchored `(open_pos, depth)`.
        let mut outer_set: HashSet<FlatSigId> = all_written_wires
            .iter()
            .copied()
            .filter(|&sig| {
                external_uses.contains(&sig)
                    || self.cached_state_wire_set.contains(&sig)
                    || self.flat.signal(sig).kind == SignalKind::PortOutput
            })
            .collect();
        for (&dst, &root_w) in &alias_src_sig {
            if external_uses.contains(&dst) {
                outer_set.insert(root_w);
            }
        }
        let mut outer_decls: Vec<FlatSigId> = Vec::new();
        let mut inner_depth0_wires: Vec<FlatSigId> = Vec::new();
        let mut anchored_decls: BTreeMap<(usize, usize), Vec<FlatSigId>> = BTreeMap::new();
        for &sig in &all_written_wires {
            let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
            out_local_wires.insert(sig, vname.clone());
            dst_map.insert(sig, vname);

            if outer_set.contains(&sig) {
                if self.is_gpu() {
                    outer_decls.push(sig);
                } else {
                    inner_depth0_wires.push(sig);
                }
                continue;
            }
            if let Some((open_pos, depth)) = guard_span.span_open_and_depth(sig_positions.get(&sig))
            {
                anchored_decls
                    .entry((open_pos, depth))
                    .or_default()
                    .push(sig);
            } else {
                inner_depth0_wires.push(sig);
            }
        }
        for (dst, ex) in alias_exprs {
            out_local_wires.insert(dst, ex);
        }

        for sig in outer_decls {
            let fs = self.flat.signal(sig);
            let vname = &out_local_wires[&sig];
            self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
        }

        let deferred_plan = self.plan_gpu_deferred_depth0(
            &sig_positions,
            &guards_per_pos,
            &guard_span,
            &inner_depth0_wires,
            |pos| match visible_items[pos] {
                ClusterItem::Node(n) => Some(n),
                ClusterItem::SliceMux(_) => None,
            },
            &case_children,
            &alias_nodes,
            dst_map,
        );
        let open_inner_scope = self.is_gpu()
            && (!deferred_plan.top_decls.is_empty()
                || !deferred_plan.deferred_decls.is_empty()
                || !deferred_plan.inline_init_pos.is_empty());
        if open_inner_scope {
            self.line("{");
            self.indent += 1;
        }
        for sig in &deferred_plan.top_decls {
            let fs = self.flat.signal(*sig);
            let vname = &out_local_wires[sig];
            self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
        }

        let mut read_overrides = base_overrides.clone();
        for (&sig, vname) in out_local_wires.iter() {
            read_overrides.insert(sig, vname.clone());
        }

        let empty_ring = HashMap::new();
        let gscope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &empty_ring,
        };
        let mut active_guards: Vec<FlatSigId> = Vec::new();
        for (pos, &it) in visible_items.iter().enumerate() {
            let desired_guards = guards_per_pos[pos];
            let mut ran_d0 = false;
            self.transition_guard_stack(
                &mut active_guards,
                desired_guards,
                &gscope,
                |this| {
                    ran_d0 = true;
                    if let Some(decls) = deferred_plan.deferred_decls.get(&pos) {
                        for &sig in decls {
                            let width = this.flat.signal(sig).width;
                            let vname = &out_local_wires[&sig];
                            this.line(&format!("{} {vname} = {{}};", cpp_type(width)));
                        }
                    }
                },
                |this, depth| {
                    if let Some(decls) = anchored_decls.get(&(pos, depth)) {
                        for &sig in decls {
                            let width = this.flat.signal(sig).width;
                            let vname = &out_local_wires[&sig];
                            this.line(&format!("{} {vname} = {{}};", cpp_type(width)));
                        }
                    }
                },
            );
            debug_assert!(
                ran_d0 || !deferred_plan.deferred_decls.contains_key(&pos),
                "deferred depth-0 decl reached inside active guard at pos {pos}"
            );
            let scope = ReadScope::Member {
                overrides: &read_overrides,
                ring_elem_overrides: &empty_ring,
            };
            match it {
                ClusterItem::Node(cnode) => {
                    if alias_nodes.contains(&cnode) {
                        continue;
                    }
                    if let Some(&sig) = deferred_plan.inline_init_pos.get(&pos) {
                        self.emit_inline_gpu_whole_assign(sig, cnode, &scope, dst_map)?;
                    } else {
                        self.emit_comb_node_with_sinks(cnode, &scope, dst_map, &case_sinks)?;
                    }
                }
                ClusterItem::SliceMux(si) => {
                    self.emit_comb_slice_mux_update(&slice_mux_updates[si], &scope, dst_map)?;
                }
            }
        }
        self.close_guard_stack(&mut active_guards);
        if open_inner_scope {
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    pub(crate) fn plan_domain_steady_state(&self, dom: &ClockDomainAnalysis) -> DomainSteadyPlan {
        self.plan_steady_for_subset(dom, None)
    }

    pub(crate) fn plan_steady_for_subset(
        &self,
        dom: &ClockDomainAnalysis,
        subset: Option<&PartitionSubset<'_>>,
    ) -> DomainSteadyPlan {
        let pre_nodes_all: Vec<CombNode> = if let Some(sub) = subset {
            sub.part.comb_nodes.clone()
        } else {
            dom.pre_seq_comb_nodes
                .iter()
                .copied()
                .filter(|n| !self.state_output_comb_set.contains(n))
                .collect()
        };

        let mut available_wires = if subset.is_some() {
            HashSet::new()
        } else {
            self.cached_state_wire_set.clone()
        };
        let mut available_outputs = if subset.is_some() {
            HashSet::new()
        } else {
            self.cached_state_output_set.clone()
        };
        for &cnode in &pre_nodes_all {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            for sig in ws {
                match self.flat.signal(sig).kind {
                    SignalKind::Wire => {
                        available_wires.insert(sig);
                    }
                    SignalKind::PortOutput => {
                        available_outputs.insert(sig);
                    }
                    SignalKind::PortInput | SignalKind::Reg => {}
                }
            }
        }

        let candidate_wire_defs = self.wire_def_index.filter_safe_for_available(
            self.flat,
            &HashSet::new(),
            &available_wires,
            &available_outputs,
        );
        let combined_seq = if let Some(sub) = subset {
            optimize_seq_stmts(&sub.part.seq_stmts, &candidate_wire_defs, self.flat)
        } else {
            let mut seq = optimize_seq_stmts(
                &dom.stateful_reset_seq_stmts,
                &candidate_wire_defs,
                self.flat,
            );
            seq.extend(optimize_seq_stmts(
                &dom.stateful_unreset_seq_stmts,
                &candidate_wire_defs,
                self.flat,
            ));
            seq
        };

        let shadow_stateful_regs: &[FlatSigId] =
            subset.map_or(&dom.stateful_regs, |s| &s.part.private_regs);
        let shadow_stateful_set: HashSet<FlatSigId> =
            shadow_stateful_regs.iter().copied().collect();
        let waw_stateful_set: HashSet<FlatSigId> = if let Some(sub) = subset {
            sub.part
                .private_regs
                .iter()
                .chain(sub.part.boundary_regs.iter())
                .copied()
                .collect()
        } else {
            shadow_stateful_set.clone()
        };

        let empty_init = HashSet::new();
        let extra_global_shadows = collect_indexed_action_extra_shadows(
            &combined_seq,
            &candidate_wire_defs,
            &self.guaranteed_onehot,
            self.flat,
            &available_wires,
            &shadow_stateful_set,
            &empty_init,
        );
        let mut global_shadow_set: HashSet<FlatSigId> = subset
            .map_or(&dom.needs_shadow_regs, |s| &s.part.private_shadows)
            .iter()
            .copied()
            .collect();
        global_shadow_set.extend(extra_global_shadows);
        let unshadowed_global: HashSet<FlatSigId> = shadow_stateful_regs
            .iter()
            .copied()
            .filter(|r| !global_shadow_set.contains(r))
            .collect();

        let assert_set = subset.map(|s| &s.assert_set);
        let mem_set = subset.map(|s| &s.mem_set);
        let isl_set = subset.map(|s| &s.island_set);
        let mem_allowed = |i: usize| subset.is_none_or(|s| s.mem_set.contains(&i));
        let isl_allowed = |ii: usize| subset.is_none_or(|s| s.island_set.contains(&ii));

        let assertion_plan = self.plan_folded_assertions_subset(
            dom,
            false,
            assert_set,
            &available_wires,
            &available_outputs,
            self.domain_assertion_indices.get(&dom.clock),
        );
        let (unconditional_reads, extra_guarded_reads) = self.seed_domain_guard_uses_subset(
            dom,
            false,
            &assertion_plan,
            assert_set,
            mem_set,
            isl_set,
        );
        let non_scalar_regs: HashSet<FlatSigId> = self.unpacked_arrays.keys().copied().collect();
        let guard_plan = plan_pre_seq_guards(
            &pre_nodes_all,
            &combined_seq,
            &candidate_wire_defs,
            &self.guaranteed_onehot,
            &unconditional_reads,
            &extra_guarded_reads,
            &self.cached_state_wire_set,
            &self.cached_state_output_set,
            &non_scalar_regs,
            &empty_init,
            &unshadowed_global,
            self.flat,
        );

        let live_nodes: Vec<CombNode> = pre_nodes_all
            .iter()
            .copied()
            .filter(|cnode| {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(*cnode, self.flat, &mut ws);
                ws.is_empty() || !ws.iter().all(|s| guard_plan.dead_sigs.contains(s))
            })
            .collect();

        let mut sig_writers_in_live: HashMap<FlatSigId, Vec<CombNode>> = HashMap::new();
        let mut sig_latest_pos: HashMap<FlatSigId, usize> = HashMap::new();
        for (pos, &cnode) in live_nodes.iter().enumerate() {
            let mut ws = Vec::new();
            collect_comb_node_written(cnode, self.flat, &mut ws);
            ws.sort();
            ws.dedup();
            for s in ws {
                sig_writers_in_live.entry(s).or_default().push(cnode);
                sig_latest_pos.insert(s, pos);
            }
        }

        let is_def_unguarded = |sig: FlatSigId| -> bool {
            sig_writers_in_live.get(&sig).is_none_or(|ws| {
                ws.iter().all(|w| {
                    guard_plan
                        .node_guards
                        .get(w)
                        .is_none_or(|gs| gs.is_empty())
                })
            })
        };

        let is_strictly_gated_root_cand = |sig: FlatSigId| -> bool {
            if is_def_unguarded(sig) {
                return true;
            }
            sig_writers_in_live.get(&sig).is_some_and(|ws| {
                !ws.is_empty()
                    && ws.iter().all(|w| {
                        guard_plan.node_guards.get(w).is_some_and(|gs| {
                            !gs.is_empty()
                                && gs.iter().all(|og| {
                                    guard_plan
                                        .zero_when_guard_false
                                        .get(og)
                                        .is_some_and(|zs| zs.contains(&sig))
                                })
                        })
                    })
            })
        };

        // 1. Discover 1-bit gate candidates across seq top-level `if`, memories, and islands.
        let mut gate_cands: BTreeSet<FlatSigId> = BTreeSet::new();
        for stmt in &combined_seq {
            if let Stmt::If {
                cond: Expr::Signal { id, width: 1 },
                else_stmts,
                ..
            } = stmt
                && else_stmts.is_empty()
            {
                gate_cands.insert(FlatSigId(id.0));
            }
        }
        for (i, ram) in self.flat.memories.iter().enumerate() {
            if mem_allowed(i)
                && !ram.is_dual_clock()
                && ram.clock == dom.clock
                && let Some(en) = ram.enable
                && self.flat.signal(en).width == 1
            {
                gate_cands.insert(en);
            }
        }
        for (ii, isl) in dom.fused_islands.iter().enumerate() {
            if isl_allowed(ii)
                && let Some(Expr::Signal { id, width: 1 }) = &isl.gate
            {
                gate_cands.insert(FlatSigId(id.0));
            }
        }

        // Choose outermost unguarded (or strictly zero-guarded) root gates and map nested sub-gates to them.
        let mut root_cands: Vec<FlatSigId> = gate_cands
            .iter()
            .copied()
            .filter(|&g| is_strictly_gated_root_cand(g))
            .collect();
        root_cands.sort_by(|&a, &b| {
            let pa = sig_latest_pos.get(&a).map(|p| p + 1).unwrap_or(0);
            let pb = sig_latest_pos.get(&b).map(|p| p + 1).unwrap_or(0);
            let za = guard_plan
                .zero_when_guard_false
                .get(&a)
                .map_or(0, |s| s.len());
            let zb = guard_plan
                .zero_when_guard_false
                .get(&b)
                .map_or(0, |s| s.len());
            (!is_def_unguarded(a))
                .cmp(&(!is_def_unguarded(b)))
                .then(pa.cmp(&pb))
                .then(zb.cmp(&za))
                .then(a.0.cmp(&b.0))
        });

        let mut roots: Vec<FlatSigId> = Vec::new();
        for &cand in &root_cands {
            let claimed = roots.iter().any(|&r| {
                guard_plan
                    .zero_when_guard_false
                    .get(&r)
                    .is_some_and(|zs| zs.contains(&cand))
            });
            if !claimed {
                roots.push(cand);
            }
        }

        let mut gate_to_root: HashMap<FlatSigId, FlatSigId> = HashMap::new();
        for &r in &roots {
            gate_to_root.insert(r, r);
        }
        for &g in &gate_cands {
            if gate_to_root.contains_key(&g) {
                continue;
            }
            let matched = roots.iter().copied().find(|&r| {
                guard_plan
                    .zero_when_guard_false
                    .get(&r)
                    .is_some_and(|zs| zs.contains(&g))
                    || sig_writers_in_live.get(&g).is_some_and(|ws| {
                        !ws.is_empty()
                            && ws.iter().all(|w| {
                                guard_plan
                                    .node_guards
                                    .get(w)
                                    .is_some_and(|ngs| ngs.contains(&r))
                            })
                    })
            });
            if let Some(root) = matched {
                gate_to_root.insert(g, root);
            }
        }

        if roots.is_empty() {
            let mut base_written_wires = HashSet::new();
            let mut base_written_outs = HashSet::new();
            for &cnode in &live_nodes {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
                for sig in ws {
                    match self.flat.signal(sig).kind {
                        SignalKind::Wire => {
                            base_written_wires.insert(sig);
                        }
                        SignalKind::PortOutput => {
                            base_written_outs.insert(sig);
                        }
                        SignalKind::PortInput | SignalKind::Reg => {}
                    }
                }
            }
            let mut shadow_set = global_shadow_set.clone();
            shadow_set.extend(collect_indexed_action_extra_shadows(
                &combined_seq,
                &candidate_wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                &available_wires,
                &shadow_stateful_set,
                &empty_init,
            ));
            collect_seq_shadow_needs(
                &combined_seq,
                &mut HashMap::new(),
                &mut shadow_set,
                self.flat,
                &shadow_stateful_set,
            );
            let base_writable_unshadowed: HashSet<FlatSigId> = shadow_stateful_regs
                .iter()
                .copied()
                .filter(|r| !shadow_set.contains(r))
                .collect();
            let mut base_shadows: Vec<FlatSigId> = shadow_stateful_regs
                .iter()
                .copied()
                .filter(|r| shadow_set.contains(r))
                .collect();
            base_shadows.sort();
            let cached_wire_guards = if subset.is_some() {
                HashMap::new()
            } else {
                self.compute_cached_wire_guards(&guard_plan, &[])
            };
            return DomainSteadyPlan {
                guard_plan,
                assertion_plan,
                groups: Vec::new(),
                base_pre_nodes: live_nodes,
                base_written_wires,
                base_written_outs,
                base_memories: self
                    .flat
                    .memories
                    .iter()
                    .enumerate()
                    .filter_map(|(i, m)| {
                        (mem_allowed(i) && m.active_on_clock(dom.clock)).then_some(i)
                    })
                    .collect(),
                base_island_indices: (0..dom.fused_islands.len())
                    .filter(|&ii| isl_allowed(ii))
                    .collect(),
                base_seq_stmts: combined_seq,
                cross_shadows: Vec::new(),
                base_shadows,
                base_initial_mutated: HashSet::new(),
                base_writable_unshadowed,
                cached_wire_guards,
            };
        }

        // 2. Tentatively assign memories (sync, single-clock), seq statements (WAW-safe), and islands.
        let mut cur_mem_owner: HashMap<usize, FlatSigId> = HashMap::new();
        for (i, ram) in self.flat.memories.iter().enumerate() {
            if mem_allowed(i)
                && !ram.is_dual_clock()
                && ram.clock == dom.clock
                && let Some(en) = ram.enable
                && let Some(&root) = gate_to_root.get(&en)
                && ram.synchronous
            {
                cur_mem_owner.insert(i, root);
            }
        }

        let mut seq_owner: Vec<Option<FlatSigId>> = vec![None; combined_seq.len()];
        let mut stmt_written_regs: Vec<HashSet<FlatSigId>> = Vec::with_capacity(combined_seq.len());
        for (idx, stmt) in combined_seq.iter().enumerate() {
            let mut ws = HashSet::new();
            let mut rs = HashSet::new();
            collect_stmt_sig_io(std::slice::from_ref(stmt), &mut ws, &mut rs);
            ws.retain(|s| waw_stateful_set.contains(s));
            stmt_written_regs.push(ws);
            if let Stmt::If {
                cond: Expr::Signal { id, width: 1 },
                else_stmts,
                ..
            } = stmt
                && else_stmts.is_empty()
                && let Some(&root) = gate_to_root.get(&FlatSigId(id.0))
            {
                seq_owner[idx] = Some(root);
            }
        }
        loop {
            let mut reg_owners: HashMap<FlatSigId, HashSet<Option<FlatSigId>>> = HashMap::new();
            for (idx, ws) in stmt_written_regs.iter().enumerate() {
                let owner = seq_owner[idx];
                for &r in ws {
                    reg_owners.entry(r).or_default().insert(owner);
                }
            }
            let conflict_regs: HashSet<FlatSigId> = reg_owners
                .into_iter()
                .filter_map(|(r, owners)| (owners.len() > 1).then_some(r))
                .collect();
            if conflict_regs.is_empty() {
                break;
            }
            let mut changed = false;
            for (idx, ws) in stmt_written_regs.iter().enumerate() {
                if seq_owner[idx].is_some() && ws.iter().any(|r| conflict_regs.contains(r)) {
                    seq_owner[idx] = None;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let mut isl_owner: Vec<Option<FlatSigId>> = vec![None; dom.fused_islands.len()];
        for (i_idx, isl) in dom.fused_islands.iter().enumerate() {
            if isl_allowed(i_idx)
                && let Some(Expr::Signal { id, width: 1 }) = &isl.gate
                && let Some(&root) = gate_to_root.get(&FlatSigId(id.0))
            {
                isl_owner[i_idx] = Some(root);
            }
        }

        // Assign comb nodes whose guards contain a sub-enable of `root`, then iterate fixed-point closure.
        let mut node_owner: HashMap<CombNode, FlatSigId> = HashMap::new();
        let root_set: HashSet<FlatSigId> = roots.iter().copied().collect();
        for &cnode in &live_nodes {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            if ws.iter().any(|s| {
                self.cached_state_wire_set.contains(s)
                    || self.flat.signal(*s).kind == SignalKind::PortOutput
                    || root_set.contains(s)
            }) {
                continue;
            }
            if let Some(gs) = guard_plan.node_guards.get(&cnode)
                && let Some(&root) = gs.iter().find_map(|g| gate_to_root.get(g))
            {
                if let CombNode::MemoryRead { memory, .. } = cnode
                    && cur_mem_owner.get(&memory) != Some(&root)
                {
                    continue;
                }
                node_owner.insert(cnode, root);
            }
        }

        // Also allow async memories if no external MemoryRead exists outside the owner group.
        let mut mem_read_nodes: HashMap<usize, Vec<CombNode>> = HashMap::new();
        for &cn in &live_nodes {
            if let CombNode::MemoryRead { memory, .. } = cn {
                mem_read_nodes.entry(memory).or_default().push(cn);
            }
        }
        for (i, ram) in self.flat.memories.iter().enumerate() {
            if mem_allowed(i)
                && !ram.is_dual_clock()
                && ram.clock == dom.clock
                && !ram.synchronous
                && let Some(en) = ram.enable
                && let Some(&root) = gate_to_root.get(&en)
            {
                let safe = mem_read_nodes.get(&i).is_none_or(|rns| {
                    rns.iter().all(|cn| node_owner.get(cn) == Some(&root))
                });
                if safe {
                    cur_mem_owner.insert(i, root);
                }
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum OwnerPresence {
            Single(Option<FlatSigId>),
            Multiple,
        }
        #[derive(Clone, Default)]
        struct OwnerCounts {
            first: Option<(Option<FlatSigId>, u32)>,
            map: Option<HashMap<Option<FlatSigId>, u32>>,
        }
        impl OwnerCounts {
            fn add(&mut self, owner: Option<FlatSigId>) {
                if let Some(m) = &mut self.map {
                    *m.entry(owner).or_insert(0) += 1;
                } else if let Some((o, c)) = &mut self.first {
                    if *o == owner {
                        *c += 1;
                    } else {
                        let prev = (*o, *c);
                        let mut m = HashMap::with_capacity(4);
                        m.insert(prev.0, prev.1);
                        m.insert(owner, 1);
                        self.first = None;
                        self.map = Some(m);
                    }
                } else {
                    self.first = Some((owner, 1));
                }
            }

            fn remove(&mut self, owner: Option<FlatSigId>) {
                if let Some(m) = &mut self.map {
                    if let Some(c) = m.get_mut(&owner) {
                        if *c > 1 {
                            *c -= 1;
                        } else {
                            m.remove(&owner);
                        }
                    }
                    if m.len() == 1 {
                        let (&only_o, &only_c) = m.iter().next().unwrap();
                        self.first = Some((only_o, only_c));
                        self.map = None;
                    } else if m.is_empty() {
                        self.map = None;
                    }
                } else if let Some((o, c)) = &mut self.first
                    && *o == owner
                {
                    if *c > 1 {
                        *c -= 1;
                    } else {
                        self.first = None;
                    }
                }
            }

            fn presence(&self) -> Option<OwnerPresence> {
                if let Some(m) = &self.map {
                    if m.is_empty() {
                        None
                    } else if m.len() == 1 {
                        Some(OwnerPresence::Single(*m.keys().next().unwrap()))
                    } else {
                        Some(OwnerPresence::Multiple)
                    }
                } else {
                    self.first.map(|(o, _)| OwnerPresence::Single(o))
                }
            }
        }
        let combine_presence = |fixed: Option<&OwnerPresence>, live: Option<&OwnerCounts>| {
            let l = live.and_then(OwnerCounts::presence);
            match (fixed, l) {
                (None, x) => x,
                (Some(f), None) => Some(*f),
                (Some(OwnerPresence::Multiple), _) | (_, Some(OwnerPresence::Multiple)) => {
                    Some(OwnerPresence::Multiple)
                }
                (Some(OwnerPresence::Single(a)), Some(OwnerPresence::Single(b))) => {
                    if *a == b {
                        Some(OwnerPresence::Single(b))
                    } else {
                        Some(OwnerPresence::Multiple)
                    }
                }
            }
        };
        let record_owner = |map: &mut HashMap<FlatSigId, OwnerPresence>,
                            sig: FlatSigId,
                            owner: Option<FlatSigId>| {
            map.entry(sig)
                .and_modify(|cur| {
                    if *cur != OwnerPresence::Single(owner) {
                        *cur = OwnerPresence::Multiple;
                    }
                })
                .or_insert(OwnerPresence::Single(owner));
        };

        let mut rs = HashSet::new();
        let live_node_reads: Vec<Vec<FlatSigId>> = live_nodes
            .iter()
            .map(|&cnode| {
                rs.clear();
                collect_comb_node_read_sigs(cnode, self.flat, &mut rs);
                if let Some(gs) = guard_plan.node_guards.get(&cnode) {
                    rs.extend(gs.iter().copied());
                }
                rs.iter().copied().collect()
            })
            .collect();
        let live_node_writes: Vec<Vec<FlatSigId>> = live_nodes
            .iter()
            .map(|&cnode| {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
                ws.sort_unstable_by_key(|s| s.0);
                ws.dedup();
                ws
            })
            .collect();
        let mut sig_to_live_writers: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        for (idx, ws) in live_node_writes.iter().enumerate() {
            for &w in ws {
                sig_to_live_writers.entry(w).or_default().push(idx);
            }
        }
        let mut base_unowned_reads: HashSet<FlatSigId> = HashSet::new();
        self.collect_assertion_reads_for_subset(
            dom,
            false,
            assert_set,
            &assertion_plan,
            &mut base_unowned_reads,
        );
        base_unowned_reads.extend(roots.iter().copied());
        if subset.is_none() {
            for inst in &self.flat.submodule_insts {
                if inst.clock == Some(dom.clock) {
                    base_unowned_reads.extend(inst.edge_input_sigs.iter().copied());
                    if !inst.reset_matches_parent_primary
                        && let Some(rsig) = inst.reset_sig
                    {
                        base_unowned_reads.insert(rsig);
                    }
                }
            }
        }

        // Incremental worklist backward closure on `node_owner` so no write of C_k is read outside G_k.
        let run_node_closure =
            |node_owner: &mut HashMap<CombNode, FlatSigId>,
             cur_mem_owner: &HashMap<usize, FlatSigId>,
             seq_owner: &[Option<FlatSigId>],
             isl_owner: &[Option<FlatSigId>]| {
                let mut fixed_reader_owners: HashMap<FlatSigId, OwnerPresence> = HashMap::new();
                for &s in &base_unowned_reads {
                    record_owner(&mut fixed_reader_owners, s, None);
                }
                for (i, ram) in self.flat.memories.iter().enumerate() {
                    if mem_allowed(i) && ram.active_on_clock(dom.clock) {
                        let owner = cur_mem_owner.get(&i).copied();
                        if ram.clock == dom.clock {
                            if let Some(en) = ram.enable {
                                record_owner(&mut fixed_reader_owners, en, owner);
                            }
                            for s in [ram.waddr, ram.wdata, ram.wmask] {
                                record_owner(&mut fixed_reader_owners, s, owner);
                            }
                        }
                        if ram.synchronous && ram.read_clock == dom.clock {
                            if let Some(en) = ram.read_enable {
                                record_owner(&mut fixed_reader_owners, en, owner);
                            }
                            record_owner(&mut fixed_reader_owners, ram.raddr, owner);
                        }
                    }
                }
                let mut gate_reads = HashSet::new();
                for (i_idx, isl) in dom.fused_islands.iter().enumerate() {
                    if !isl_allowed(i_idx) {
                        continue;
                    }
                    let owner = isl_owner[i_idx];
                    for &s in &isl.input_signals {
                        record_owner(&mut fixed_reader_owners, s, owner);
                    }
                    if let Some(gate) = &isl.gate {
                        gate_reads.clear();
                        collect_expr_sigs(gate, &mut gate_reads);
                        for &s in &gate_reads {
                            record_owner(&mut fixed_reader_owners, s, owner);
                        }
                    }
                }
                let mut seg_reads = HashSet::new();
                let mut raw_ws = HashSet::new();
                let mut seg_tracker = SeqMutTracker::new(&empty_init, &unshadowed_global);
                let mut s_idx = 0usize;
                while s_idx < combined_seq.len() {
                    let owner = seq_owner[s_idx];
                    let mut s_end = s_idx + 1;
                    while s_end < combined_seq.len() && seq_owner[s_end] == owner {
                        s_end += 1;
                    }
                    seg_reads.clear();
                    collect_seq_emitted_reads_filtered(
                        &combined_seq[s_idx..s_end],
                        &candidate_wire_defs,
                        &self.guaranteed_onehot,
                        self.flat,
                        &available_wires,
                        &mut seg_tracker,
                        &|a| {
                            self.can_emit_indexed_action_with_dsts(a, &|s| {
                                waw_stateful_set.contains(&s)
                            })
                        },
                        &mut seg_reads,
                    );
                    raw_ws.clear();
                    collect_stmt_sig_io(&combined_seq[s_idx..s_end], &mut raw_ws, &mut seg_reads);
                    for &s in &seg_reads {
                        record_owner(&mut fixed_reader_owners, s, owner);
                    }
                    s_idx = s_end;
                }

                let mut reader_counts: HashMap<FlatSigId, OwnerCounts> =
                    HashMap::with_capacity(live_nodes.len());
                let mut writer_counts: HashMap<FlatSigId, OwnerCounts> =
                    HashMap::with_capacity(live_nodes.len());
                for (idx, &cnode) in live_nodes.iter().enumerate() {
                    let owner = node_owner.get(&cnode).copied();
                    for &r in &live_node_reads[idx] {
                        reader_counts.entry(r).or_default().add(owner);
                    }
                    for &w in &live_node_writes[idx] {
                        writer_counts.entry(w).or_default().add(owner);
                    }
                }

                let node_violates = |idx: usize,
                                     owner: FlatSigId,
                                     wc: &HashMap<FlatSigId, OwnerCounts>,
                                     rc: &HashMap<FlatSigId, OwnerCounts>,
                                     fro: &HashMap<FlatSigId, OwnerPresence>|
                 -> bool {
                    live_node_writes[idx].iter().any(|w| {
                        matches!(
                            wc.get(w).and_then(OwnerCounts::presence),
                            Some(OwnerPresence::Multiple)
                        ) || match combine_presence(fro.get(w), rc.get(w)) {
                            None => false,
                            Some(OwnerPresence::Single(o)) => o != Some(owner),
                            Some(OwnerPresence::Multiple) => true,
                        }
                    })
                };

                let mut queue = VecDeque::new();
                let mut in_queue = vec![false; live_nodes.len()];
                for (idx, &cnode) in live_nodes.iter().enumerate() {
                    if let Some(&owner) = node_owner.get(&cnode)
                        && node_violates(
                            idx,
                            owner,
                            &writer_counts,
                            &reader_counts,
                            &fixed_reader_owners,
                        )
                    {
                        queue.push_back(idx);
                        in_queue[idx] = true;
                    }
                }

                while let Some(idx) = queue.pop_front() {
                    in_queue[idx] = false;
                    let cnode = live_nodes[idx];
                    let Some(&owner) = node_owner.get(&cnode) else {
                        continue;
                    };
                    if !node_violates(
                        idx,
                        owner,
                        &writer_counts,
                        &reader_counts,
                        &fixed_reader_owners,
                    ) {
                        continue;
                    }
                    node_owner.remove(&cnode);
                    for &w in &live_node_writes[idx] {
                        if let Some(cnt) = writer_counts.get_mut(&w) {
                            cnt.remove(Some(owner));
                            cnt.add(None);
                        }
                        if let Some(writers) = sig_to_live_writers.get(&w) {
                            for &wi in writers {
                                if !in_queue[wi]
                                    && let Some(&wo) = node_owner.get(&live_nodes[wi])
                                    && node_violates(
                                        wi,
                                        wo,
                                        &writer_counts,
                                        &reader_counts,
                                        &fixed_reader_owners,
                                    )
                                {
                                    queue.push_back(wi);
                                    in_queue[wi] = true;
                                }
                            }
                        }
                    }
                    for &r in &live_node_reads[idx] {
                        if let Some(cnt) = reader_counts.get_mut(&r) {
                            cnt.remove(Some(owner));
                            cnt.add(None);
                        }
                        if let Some(writers) = sig_to_live_writers.get(&r) {
                            for &wi in writers {
                                if !in_queue[wi]
                                    && let Some(&wo) = node_owner.get(&live_nodes[wi])
                                    && node_violates(
                                        wi,
                                        wo,
                                        &writer_counts,
                                        &reader_counts,
                                        &fixed_reader_owners,
                                    )
                                {
                                    queue.push_back(wi);
                                    in_queue[wi] = true;
                                }
                            }
                        }
                    }
                }
                (fixed_reader_owners, reader_counts)
            };

        run_node_closure(&mut node_owner, &cur_mem_owner, &seq_owner, &isl_owner);

        // Drop trivial roots in O(N).
        let mut s_cnt_map: HashMap<FlatSigId, usize> = HashMap::new();
        for &o in &seq_owner {
            if let Some(r) = o {
                *s_cnt_map.entry(r).or_insert(0) += 1;
            }
        }
        let mut m_cnt_map: HashMap<FlatSigId, usize> = HashMap::new();
        for &o in cur_mem_owner.values() {
            *m_cnt_map.entry(o).or_insert(0) += 1;
        }
        let mut i_cnt_map: HashMap<FlatSigId, usize> = HashMap::new();
        for &o in &isl_owner {
            if let Some(r) = o {
                *i_cnt_map.entry(r).or_insert(0) += 1;
            }
        }
        let mut c_cnt_map: HashMap<FlatSigId, usize> = HashMap::new();
        for &o in node_owner.values() {
            *c_cnt_map.entry(o).or_insert(0) += 1;
        }
        let mut active_roots: HashSet<FlatSigId> = HashSet::new();
        for &r in &roots {
            let s_cnt = s_cnt_map.get(&r).copied().unwrap_or(0);
            let m_cnt = m_cnt_map.get(&r).copied().unwrap_or(0);
            let i_cnt = i_cnt_map.get(&r).copied().unwrap_or(0);
            let c_cnt = c_cnt_map.get(&r).copied().unwrap_or(0);
            if !(s_cnt == 0 && m_cnt == 0 && i_cnt == 0 && c_cnt < 4) {
                active_roots.insert(r);
            }
        }
        cur_mem_owner.retain(|_, o| active_roots.contains(o));
        for o in &mut seq_owner {
            if o.is_some_and(|r| !active_roots.contains(&r)) {
                *o = None;
            }
        }
        for o in &mut isl_owner {
            if o.is_some_and(|r| !active_roots.contains(&r)) {
                *o = None;
            }
        }
        node_owner.retain(|_, o| active_roots.contains(o));

        // Safety loop: re-close comb nodes, promote single-owner cones, and demote groups introducing wide new cross-shadows or reading committed islands.
        loop {
            let (fixed_reader_owners, mut reader_counts) =
                run_node_closure(&mut node_owner, &cur_mem_owner, &seq_owner, &isl_owner);

            // Promote single-owner unowned combinational cones into their unique gated-group consumer.
            if !active_roots.is_empty() {
                let mut group_seq_writes: HashMap<FlatSigId, HashSet<FlatSigId>> = HashMap::new();
                let mut group_stmts: HashMap<FlatSigId, Vec<Stmt>> = HashMap::new();
                let mut ws = HashSet::new();
                let mut rs = HashSet::new();
                for (idx, stmt) in combined_seq.iter().enumerate() {
                    if let Some(r) = seq_owner[idx]
                        && active_roots.contains(&r)
                    {
                        ws.clear();
                        rs.clear();
                        collect_stmt_sig_io(std::slice::from_ref(stmt), &mut ws, &mut rs);
                        ws.retain(|s| shadow_stateful_set.contains(s));
                        group_seq_writes.entry(r).or_default().extend(ws.iter().copied());
                        let dst_stmts = group_stmts.entry(r).or_default();
                        if let Stmt::If {
                            cond: Expr::Signal { id, width: 1 },
                            then_stmts,
                            else_stmts,
                        } = stmt
                            && else_stmts.is_empty()
                            && FlatSigId(id.0) == r
                        {
                            dst_stmts.extend(then_stmts.iter().cloned());
                        } else {
                            dst_stmts.push(stmt.clone());
                        }
                    }
                }
                let mut seq_written_by_owners: HashMap<FlatSigId, OwnerPresence> = HashMap::new();
                for (&other, gws) in &group_seq_writes {
                    for &s in gws {
                        record_owner(&mut seq_written_by_owners, s, Some(other));
                    }
                }
                let is_written_by_other_seq = |s: FlatSigId, owner: FlatSigId| -> bool {
                    match seq_written_by_owners.get(&s) {
                        None => false,
                        Some(OwnerPresence::Single(o)) => *o != Some(owner),
                        Some(OwnerPresence::Multiple) => true,
                    }
                };
                let mut island_reg_owner: HashMap<FlatSigId, FlatSigId> = HashMap::new();
                for (i_idx, isl) in dom.fused_islands.iter().enumerate() {
                    if isl_allowed(i_idx)
                        && let Some(r) = isl_owner[i_idx]
                        && active_roots.contains(&r)
                    {
                        for &oreg in &isl.output_regs {
                            island_reg_owner.insert(oreg, r);
                        }
                    }
                }

                let mut base_owner_reads: HashMap<FlatSigId, HashSet<FlatSigId>> = HashMap::new();
                for (&mi, &owner) in &cur_mem_owner {
                    if mem_allowed(mi) && active_roots.contains(&owner) {
                        let ram = &self.flat.memories[mi];
                        let set = base_owner_reads.entry(owner).or_default();
                        if let Some(en) = ram.enable
                            && en != owner
                        {
                            set.insert(en);
                        }
                        if ram.synchronous {
                            set.insert(ram.raddr);
                        }
                        set.extend([ram.waddr, ram.wdata, ram.wmask]);
                    }
                }
                for (i_idx, isl) in dom.fused_islands.iter().enumerate() {
                    if isl_allowed(i_idx)
                        && let Some(owner) = isl_owner[i_idx]
                        && active_roots.contains(&owner)
                    {
                        let set = base_owner_reads.entry(owner).or_default();
                        set.extend(isl.input_signals.iter().copied());
                        if let Some(gate) = &isl.gate {
                            let skip_gate = matches!(gate, Expr::Signal { id, width: 1 } if FlatSigId(id.0) == owner);
                            if !skip_gate {
                                collect_expr_sigs(gate, set);
                            }
                        }
                    }
                }
                let mut raw_ws = HashSet::new();
                for (&owner, stmts) in &group_stmts {
                    let set = base_owner_reads.entry(owner).or_default();
                    let mut tr = SeqMutTracker::new(&empty_init, &unshadowed_global);
                    collect_seq_emitted_reads_filtered(
                        stmts,
                        &candidate_wire_defs,
                        &self.guaranteed_onehot,
                        self.flat,
                        &available_wires,
                        &mut tr,
                        &|a| {
                            self.can_emit_indexed_action_with_dsts(a, &|s| {
                                waw_stateful_set.contains(&s)
                            })
                        },
                        set,
                    );
                    raw_ws.clear();
                    collect_stmt_sig_io(stmts, &mut raw_ws, set);
                }

                let mut owner_to_nodes: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
                for (idx, &cnode) in live_nodes.iter().enumerate() {
                    if let Some(&o) = node_owner.get(&cnode) {
                        owner_to_nodes.entry(o).or_default().push(idx);
                    }
                }

                let est_ext_params_count =
                    |owner: FlatSigId, otn: &HashMap<FlatSigId, Vec<usize>>| -> usize {
                        let mut reads = base_owner_reads.get(&owner).cloned().unwrap_or_default();
                        let mut c_written: HashSet<FlatSigId> = HashSet::new();
                        if let Some(indices) = otn.get(&owner) {
                            for &idx in indices {
                                c_written.extend(live_node_writes[idx].iter().copied());
                                for &r in &live_node_reads[idx] {
                                    if r != owner {
                                        reads.insert(r);
                                    }
                                }
                            }
                        }
                        reads
                            .into_iter()
                            .filter(|s| {
                                self.flat.signal(*s).width > 0
                                    && !c_written.contains(s)
                                    && !guard_plan.dead_sigs.contains(s)
                                    && (matches!(
                                        self.flat.signal(*s).kind,
                                        SignalKind::PortInput
                                            | SignalKind::PortOutput
                                            | SignalKind::Wire
                                    ) || global_shadow_set.contains(s)
                                        || is_written_by_other_seq(*s, owner))
                            })
                            .count()
                    };

                let node_owner_before = node_owner.clone();
                let pre_outlinable: Vec<FlatSigId> = active_roots
                    .iter()
                    .copied()
                    .filter(|&r| est_ext_params_count(r, &owner_to_nodes) <= 112)
                    .collect();

                let mut cand_nodes_set: HashSet<usize> = HashSet::new();
                let mut cand_sigs_set: HashSet<FlatSigId> = HashSet::new();
                let mut component_q: Vec<usize> = Vec::new();
                let mut promo_queue: VecDeque<usize> = (0..live_nodes.len())
                    .rev()
                    .filter(|&idx| !node_owner.contains_key(&live_nodes[idx]))
                    .collect();
                let mut in_promo_q: Vec<bool> = live_nodes
                    .iter()
                    .map(|cnode| !node_owner.contains_key(cnode))
                    .collect();
                let mut promoted_any = false;

                while let Some(idx) = promo_queue.pop_front() {
                    in_promo_q[idx] = false;
                    let cnode = live_nodes[idx];
                    if node_owner.contains_key(&cnode) {
                        continue;
                    }
                    let Some(owner) = live_node_writes[idx].iter().find_map(|w| {
                        match combine_presence(fixed_reader_owners.get(w), reader_counts.get(w)) {
                            Some(OwnerPresence::Single(Some(o))) if active_roots.contains(&o) => {
                                Some(o)
                            }
                            _ => None,
                        }
                    }) else {
                        continue;
                    };

                    cand_nodes_set.clear();
                    cand_sigs_set.clear();
                    component_q.clear();
                    component_q.push(idx);
                    while let Some(ni) = component_q.pop() {
                        if !cand_nodes_set.insert(ni) {
                            continue;
                        }
                        for &w in &live_node_writes[ni] {
                            if cand_sigs_set.insert(w)
                                && let Some(writers) = sig_to_live_writers.get(&w)
                            {
                                for &wi in writers {
                                    if !cand_nodes_set.contains(&wi) {
                                        component_q.push(wi);
                                    }
                                }
                            }
                        }
                    }

                    let sigs_ok = cand_sigs_set.iter().all(|&s| {
                        self.flat.signal(s).kind == SignalKind::Wire
                            && !self.cached_state_wire_set.contains(&s)
                            && !active_roots.contains(&s)
                            && match combine_presence(
                                fixed_reader_owners.get(&s),
                                reader_counts.get(&s),
                            ) {
                                None => true,
                                Some(OwnerPresence::Single(o)) => o == Some(owner),
                                Some(OwnerPresence::Multiple) => false,
                            }
                    });
                    if !sigs_ok {
                        continue;
                    }
                    let nodes_ok = cand_nodes_set.iter().all(|&ni| {
                        let n = live_nodes[ni];
                        if !node_owner.get(&n).is_none_or(|&o| o == owner) {
                            return false;
                        }
                        if let CombNode::MemoryRead { memory, .. } = n
                            && !cur_mem_owner.get(&memory).is_none_or(|&mo| mo == owner)
                        {
                            return false;
                        }
                        live_node_reads[ni].iter().all(|&r| {
                            if !island_reg_owner.get(&r).is_none_or(|&io| io == owner) {
                                return false;
                            }
                            if self.flat.signal(r).width > 64
                                && !global_shadow_set.contains(&r)
                                && is_written_by_other_seq(r, owner)
                            {
                                return false;
                            }
                            true
                        })
                    });
                    if nodes_ok {
                        for &ni in &cand_nodes_set {
                            let n = live_nodes[ni];
                            if node_owner.insert(n, owner).is_none() {
                                promoted_any = true;
                                for &r in &live_node_reads[ni] {
                                    let rc = reader_counts.entry(r).or_default();
                                    rc.remove(None);
                                    rc.add(Some(owner));
                                    if matches!(
                                        combine_presence(
                                            fixed_reader_owners.get(&r),
                                            reader_counts.get(&r)
                                        ),
                                        Some(OwnerPresence::Single(Some(o))) if o == owner
                                    ) && let Some(writers) = sig_to_live_writers.get(&r)
                                    {
                                        for &wi in writers {
                                            if !in_promo_q[wi]
                                                && !node_owner.contains_key(&live_nodes[wi])
                                            {
                                                promo_queue.push_back(wi);
                                                in_promo_q[wi] = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if promoted_any {
                    owner_to_nodes.clear();
                    for (idx, &cnode) in live_nodes.iter().enumerate() {
                        if let Some(&o) = node_owner.get(&cnode) {
                            owner_to_nodes.entry(o).or_default().push(idx);
                        }
                    }
                    let mut rolled_back_roots = HashSet::new();
                    for &r in &pre_outlinable {
                        if est_ext_params_count(r, &owner_to_nodes) > 112 {
                            rolled_back_roots.insert(r);
                        }
                    }
                    if !rolled_back_roots.is_empty() {
                        node_owner.retain(|cnode, owner| {
                            !rolled_back_roots.contains(owner)
                                || node_owner_before.get(cnode) == Some(owner)
                        });
                    }
                    if node_owner.len() != node_owner_before.len() {
                        run_node_closure(&mut node_owner, &cur_mem_owner, &seq_owner, &isl_owner);
                    }
                }
            }
            let mut active_vec: Vec<FlatSigId> = active_roots.iter().copied().collect();
            active_vec.sort_by_key(|r| r.0);

            let m_len = active_vec.len();
            let root_to_idx: HashMap<FlatSigId, usize> = active_vec
                .iter()
                .enumerate()
                .map(|(i, &r)| (r, i))
                .collect();
            let mut g_writes: Vec<HashSet<FlatSigId>> = vec![HashSet::new(); m_len];
            let mut g_reads: Vec<HashSet<FlatSigId>> = vec![HashSet::new(); m_len];
            let mut s_idx = 0usize;
            while s_idx < combined_seq.len() {
                let owner = seq_owner[s_idx];
                let mut s_end = s_idx + 1;
                while s_end < combined_seq.len() && seq_owner[s_end] == owner {
                    s_end += 1;
                }
                if let Some(r) = owner
                    && let Some(&gi) = root_to_idx.get(&r)
                {
                    let mut ws = HashSet::new();
                    let mut rs = HashSet::new();
                    collect_stmt_sig_io(&combined_seq[s_idx..s_end], &mut ws, &mut rs);
                    ws.retain(|s| shadow_stateful_set.contains(s));
                    g_writes[gi].extend(ws);
                    g_reads[gi].extend(rs);
                    let empty_w = HashSet::new();
                    let mut g_tracker = SeqMutTracker::new(&empty_init, &empty_w);
                    collect_seq_emitted_reads_filtered(
                        &combined_seq[s_idx..s_end],
                        &candidate_wire_defs,
                        &self.guaranteed_onehot,
                        self.flat,
                        &available_wires,
                        &mut g_tracker,
                        &|a| {
                            self.can_emit_indexed_action_with_dsts(a, &|s| {
                                waw_stateful_set.contains(&s)
                            })
                        },
                        &mut g_reads[gi],
                    );
                }
                s_idx = s_end;
            }
            for (idx, &cnode) in live_nodes.iter().enumerate() {
                if let Some(&r) = node_owner.get(&cnode)
                    && let Some(&gi) = root_to_idx.get(&r)
                {
                    g_reads[gi].extend(live_node_reads[idx].iter().copied());
                }
            }
            for (i, ram) in self.flat.memories.iter().enumerate() {
                if mem_allowed(i)
                    && let Some(&r) = cur_mem_owner.get(&i)
                    && let Some(&gi) = root_to_idx.get(&r)
                {
                    if let Some(en) = ram.enable {
                        g_reads[gi].insert(en);
                    }
                    if ram.synchronous {
                        g_reads[gi].insert(ram.raddr);
                    }
                    g_reads[gi].extend([ram.waddr, ram.wdata, ram.wmask]);
                }
            }
            for (i_idx, isl) in dom.fused_islands.iter().enumerate() {
                if isl_allowed(i_idx)
                    && let Some(r) = isl_owner[i_idx]
                    && let Some(&gi) = root_to_idx.get(&r)
                {
                    g_reads[gi].extend(isl.input_signals.iter().copied());
                    if let Some(gate) = &isl.gate {
                        collect_expr_sigs(gate, &mut g_reads[gi]);
                    }
                }
            }

            let mut sig_to_g_writers: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
            for (gj, ws) in g_writes.iter().enumerate() {
                for &w in ws {
                    sig_to_g_writers.entry(w).or_default().push(gj);
                }
            }
            let mut g_adj: Vec<Vec<usize>> = vec![Vec::new(); m_len];
            let mut g_indeg = vec![0usize; m_len];
            let mut seen_gj = vec![0u32; m_len];
            let mut gj_stamp = 0u32;
            for gi in 0..m_len {
                gj_stamp += 1;
                for &r in &g_reads[gi] {
                    let Some(writers) = sig_to_g_writers.get(&r) else {
                        continue;
                    };
                    for &gj in writers {
                        if gj == gi || seen_gj[gj] == gj_stamp {
                            continue;
                        }
                        seen_gj[gj] = gj_stamp;
                        let has_back = if g_reads[gj].len() <= g_writes[gi].len() {
                            g_reads[gj].iter().any(|s| g_writes[gi].contains(s))
                        } else {
                            g_writes[gi].iter().any(|s| g_reads[gj].contains(s))
                        };
                        if !has_back {
                            g_adj[gi].push(gj);
                            g_indeg[gj] += 1;
                        }
                    }
                }
            }
            let mut ready: BTreeSet<usize> = (0..m_len).filter(|&i| g_indeg[i] == 0).collect();
            let mut ordered_idxs = Vec::with_capacity(m_len);
            let mut placed = vec![false; m_len];
            while let Some(u) = ready.pop_first() {
                placed[u] = true;
                ordered_idxs.push(u);
                for &v in &g_adj[u] {
                    g_indeg[v] -= 1;
                    if g_indeg[v] == 0 {
                        ready.insert(v);
                    }
                }
            }
            for i in 0..m_len {
                if !placed[i] {
                    ordered_idxs.push(i);
                }
            }

            let mut demoted_island = false;
            let mut base_post_reads: HashSet<FlatSigId> = HashSet::new();
            for (i, ram) in self.flat.memories.iter().enumerate() {
                if mem_allowed(i) && ram.active_on_clock(dom.clock) && !cur_mem_owner.contains_key(&i)
                {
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
            }
            for (i_idx, isl) in dom.fused_islands.iter().enumerate() {
                if isl_allowed(i_idx) && isl_owner[i_idx].is_none() {
                    base_post_reads.extend(isl.input_signals.iter().copied());
                    if let Some(gate) = &isl.gate {
                        collect_expr_sigs(gate, &mut base_post_reads);
                    }
                }
            }
            if subset.is_none() {
                for inst in &self.flat.submodule_insts {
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
            let all_g_writes_cur: HashSet<FlatSigId> = ordered_idxs
                .iter()
                .flat_map(|&gk| g_writes[gk].iter().copied())
                .collect();
            let preview_writable: HashSet<FlatSigId> = shadow_stateful_set
                .iter()
                .copied()
                .filter(|r| !global_shadow_set.contains(r) && !all_g_writes_cur.contains(r))
                .collect();
            let mut preview_tracker = SeqMutTracker::new(&empty_init, &preview_writable);
            let mut b_idx = 0usize;
            while b_idx < combined_seq.len() {
                let owner = seq_owner[b_idx];
                let mut b_end = b_idx + 1;
                while b_end < combined_seq.len() && seq_owner[b_end] == owner {
                    b_end += 1;
                }
                if owner.is_none() {
                    let mut raw_ws = HashSet::new();
                    collect_stmt_sig_io(
                        &combined_seq[b_idx..b_end],
                        &mut raw_ws,
                        &mut base_post_reads,
                    );
                    collect_seq_emitted_reads_filtered(
                        &combined_seq[b_idx..b_end],
                        &candidate_wire_defs,
                        &self.guaranteed_onehot,
                        self.flat,
                        &available_wires,
                        &mut preview_tracker,
                        &|a| {
                            self.can_emit_indexed_action_with_dsts(a, &|s| {
                                waw_stateful_set.contains(&s)
                            })
                        },
                        &mut base_post_reads,
                    );
                }
                b_idx = b_end;
            }
            let mut max_reader_pos: HashMap<FlatSigId, usize> = HashMap::new();
            for (pos_j, &gj) in ordered_idxs.iter().enumerate() {
                for &s in &g_reads[gj] {
                    max_reader_pos
                        .entry(s)
                        .and_modify(|p| *p = (*p).max(pos_j))
                        .or_insert(pos_j);
                }
            }
            let mut islands_by_owner: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
            for (i_idx, &owner) in isl_owner.iter().enumerate() {
                if isl_allowed(i_idx)
                    && let Some(r) = owner
                {
                    islands_by_owner.entry(r).or_default().push(i_idx);
                }
            }
            for (pos_k, &gk) in ordered_idxs.iter().enumerate() {
                let rk = active_vec[gk];
                if let Some(i_list) = islands_by_owner.get(&rk) {
                    for &i_idx in i_list {
                        let isl = &dom.fused_islands[i_idx];
                        let read_later = isl.output_regs.iter().any(|r| {
                            base_post_reads.contains(r)
                                || max_reader_pos.get(r).is_some_and(|&mp| mp > pos_k)
                        });
                        if read_later {
                            isl_owner[i_idx] = None;
                            demoted_island = true;
                        }
                    }
                }
            }
            if demoted_island {
                continue;
            }

            let mut bad_roots: HashSet<FlatSigId> = HashSet::new();
            for (pos_k, &gk) in ordered_idxs.iter().enumerate() {
                for &w in &g_writes[gk] {
                    let needed = base_post_reads.contains(&w)
                        || max_reader_pos.get(&w).is_some_and(|&mp| mp > pos_k);
                    if needed && !global_shadow_set.contains(&w) && self.flat.signal(w).width > 256 {
                        bad_roots.insert(active_vec[gk]);
                        break;
                    }
                }
            }
            if !bad_roots.is_empty() {
                for br in &bad_roots {
                    active_roots.remove(br);
                }
                cur_mem_owner.retain(|_, o| !bad_roots.contains(o));
                for o in &mut seq_owner {
                    if o.is_some_and(|r| bad_roots.contains(&r)) {
                        *o = None;
                    }
                }
                for o in &mut isl_owner {
                    if o.is_some_and(|r| bad_roots.contains(&r)) {
                        *o = None;
                    }
                }
                node_owner.retain(|_, o| !bad_roots.contains(o));
                continue;
            }

            let ordered_roots: Vec<FlatSigId> =
                ordered_idxs.iter().map(|&gi| active_vec[gi]).collect();

            let mut cross_shadow_set: HashSet<FlatSigId> = HashSet::new();
            for (pos_k, &rk) in ordered_roots.iter().enumerate() {
                let gk = root_to_idx[&rk];
                for &w in &g_writes[gk] {
                    let needed = base_post_reads.contains(&w)
                        || max_reader_pos.get(&w).is_some_and(|&mp| mp > pos_k);
                    if needed {
                        cross_shadow_set.insert(w);
                    }
                }
            }

            let mut base_pre_nodes = Vec::new();
            let mut base_written_wires: HashSet<FlatSigId> = HashSet::new();
            let mut base_written_outs: HashSet<FlatSigId> = HashSet::new();
            let mut comb_nodes_by_owner: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
            for (idx, &cnode) in live_nodes.iter().enumerate() {
                if let Some(&owner) = node_owner.get(&cnode) {
                    comb_nodes_by_owner.entry(owner).or_default().push(idx);
                } else {
                    base_pre_nodes.push(cnode);
                    for &sig in &live_node_writes[idx] {
                        match self.flat.signal(sig).kind {
                            SignalKind::Wire => {
                                base_written_wires.insert(sig);
                            }
                            SignalKind::PortOutput => {
                                base_written_outs.insert(sig);
                            }
                            SignalKind::PortInput | SignalKind::Reg => {}
                        }
                    }
                }
            }
            let base_memories: Vec<usize> = self
                .flat
                .memories
                .iter()
                .enumerate()
                .filter_map(|(i, m)| {
                    (mem_allowed(i)
                        && m.active_on_clock(dom.clock)
                        && !cur_mem_owner.contains_key(&i))
                    .then_some(i)
                })
                .collect();
            let base_island_indices: Vec<usize> = (0..dom.fused_islands.len())
                .filter(|&i| isl_allowed(i) && isl_owner[i].is_none())
                .collect();

            let mut base_seq_stmts = Vec::new();
            let mut seq_by_owner: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
            for (idx, stmt) in combined_seq.iter().enumerate() {
                if let Some(owner) = seq_owner[idx] {
                    seq_by_owner.entry(owner).or_default().push(idx);
                } else {
                    base_seq_stmts.push(stmt.clone());
                }
            }
            let mut mems_by_owner: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
            for i in 0..self.flat.memories.len() {
                if mem_allowed(i)
                    && let Some(&owner) = cur_mem_owner.get(&i)
                {
                    mems_by_owner.entry(owner).or_default().push(i);
                }
            }
            let base_avail_wires = if subset.is_some() {
                base_written_wires.clone()
            } else {
                let mut s = self.cached_state_wire_set.clone();
                s.extend(base_written_wires.iter().copied());
                s
            };
            let base_avail_outs = if subset.is_some() {
                base_written_outs.clone()
            } else {
                let mut s = self.cached_state_output_set.clone();
                s.extend(base_written_outs.iter().copied());
                s
            };
            let base_cand_wire_defs = self.wire_def_index.filter_safe_for_stmts(
                self.flat,
                &base_seq_stmts,
                &empty_init,
                &[&base_avail_wires, &guard_plan.dead_sigs],
                &[&base_avail_outs],
                None,
            );
            let all_g_writes: HashSet<FlatSigId> = ordered_roots
                .iter()
                .flat_map(|rk| g_writes[root_to_idx[rk]].iter().copied())
                .collect();
            let extra_base_shadows = collect_indexed_action_extra_shadows(
                &base_seq_stmts,
                &base_cand_wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                &base_avail_wires,
                &shadow_stateful_set,
                &all_g_writes,
            );
            for &r in &extra_base_shadows {
                if all_g_writes.contains(&r) {
                    cross_shadow_set.insert(r);
                }
            }
            let mut base_shadow_set: HashSet<FlatSigId> = HashSet::new();
            collect_seq_shadow_needs(
                &base_seq_stmts,
                &mut HashMap::new(),
                &mut base_shadow_set,
                self.flat,
                &shadow_stateful_set,
            );
            base_shadow_set.extend(extra_base_shadows);
            let base_writable_cand: HashSet<FlatSigId> = shadow_stateful_regs
                .iter()
                .copied()
                .filter(|r| !cross_shadow_set.contains(r) && !base_shadow_set.contains(r))
                .collect();
            let base_init_mut_cand: HashSet<FlatSigId> = all_g_writes
                .iter()
                .copied()
                .filter(|r| base_writable_cand.contains(r))
                .collect();
            let mut base_emitted_reads = HashSet::new();
            let mut base_read_tracker =
                SeqMutTracker::new(&base_init_mut_cand, &base_writable_cand);
            collect_seq_emitted_reads(
                &base_seq_stmts,
                &base_cand_wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                &base_avail_wires,
                &mut base_read_tracker,
                &mut base_emitted_reads,
            );
            for r in base_emitted_reads {
                if all_g_writes.contains(&r) {
                    cross_shadow_set.insert(r);
                }
            }
            let mut cross_shadows: Vec<FlatSigId> = shadow_stateful_regs
                .iter()
                .copied()
                .filter(|r| cross_shadow_set.contains(r))
                .collect();
            cross_shadows.sort();
            base_shadow_set.retain(|r| !cross_shadow_set.contains(r));
            let mut base_shadows: Vec<FlatSigId> = shadow_stateful_regs
                .iter()
                .copied()
                .filter(|r| base_shadow_set.contains(r))
                .collect();
            base_shadows.sort();
            let base_writable_unshadowed: HashSet<FlatSigId> = shadow_stateful_regs
                .iter()
                .copied()
                .filter(|r| !cross_shadow_set.contains(r) && !base_shadow_set.contains(r))
                .collect();
            let base_initial_mutated: HashSet<FlatSigId> = all_g_writes
                .iter()
                .copied()
                .filter(|r| base_writable_unshadowed.contains(r))
                .collect();

            let mut groups = Vec::with_capacity(ordered_roots.len());
            let mut written_before_k: HashSet<FlatSigId> = HashSet::new();
            let has_redor_if = |stmts: &[Stmt]| -> bool {
                let mut stack: Vec<&[Stmt]> = vec![stmts];
                while let Some(cur) = stack.pop() {
                    for s in cur {
                        match s {
                            Stmt::If {
                                cond,
                                then_stmts,
                                else_stmts,
                            } => {
                                if matches!(
                                    cond,
                                    Expr::Unary {
                                        op: UnaryOp::RedOr,
                                        width: 1,
                                        ..
                                    } | Expr::Binary {
                                        op: BinaryOp::Neq,
                                        width: 1,
                                        ..
                                    }
                                ) {
                                    return true;
                                }
                                if !then_stmts.is_empty() {
                                    stack.push(then_stmts);
                                }
                                if !else_stmts.is_empty() {
                                    stack.push(else_stmts);
                                }
                            }
                            Stmt::Case { items, default, .. } => {
                                for it in items {
                                    if !it.stmts.is_empty() {
                                        stack.push(&it.stmts);
                                    }
                                }
                                if !default.is_empty() {
                                    stack.push(default);
                                }
                            }
                            Stmt::Assign { .. } => {}
                        }
                    }
                }
                false
            };

            for rk in ordered_roots {
                let node_indices = comb_nodes_by_owner.remove(&rk).unwrap_or_default();
                let mut comb_nodes = Vec::with_capacity(node_indices.len());
                let mut c_k_written = HashSet::new();
                for idx in node_indices {
                    comb_nodes.push(live_nodes[idx]);
                    c_k_written.extend(live_node_writes[idx].iter().copied());
                }
                let memories = mems_by_owner.remove(&rk).unwrap_or_default();
                let island_indices = islands_by_owner.remove(&rk).unwrap_or_default();
                let seq_indices = seq_by_owner.remove(&rk).unwrap_or_default();
                let mut seq_stmts = Vec::with_capacity(seq_indices.len());
                for idx in seq_indices {
                    let stmt = &combined_seq[idx];
                    if let Stmt::If {
                        cond: Expr::Signal { id, width: 1 },
                        then_stmts,
                        else_stmts,
                    } = stmt
                        && else_stmts.is_empty()
                        && FlatSigId(id.0) == rk
                    {
                        seq_stmts.extend(then_stmts.iter().cloned());
                    } else {
                        seq_stmts.push(stmt.clone());
                    }
                }
                let cand_wire_defs_k = self.wire_def_index.filter_safe_for_stmts(
                    self.flat,
                    &seq_stmts,
                    &empty_init,
                    &[&base_avail_wires, &guard_plan.dead_sigs, &c_k_written],
                    &[&available_outputs],
                    None,
                );
                let seq_stmts = optimize_seq_stmts(&seq_stmts, &cand_wire_defs_k, self.flat);

                let scope_sets = [&base_avail_wires, &c_k_written];
                let avail_scope = SigSetRef(&scope_sets);
                let extra_int_shadows = collect_indexed_action_extra_shadows_scoped(
                    &seq_stmts,
                    &cand_wire_defs_k,
                    &self.guaranteed_onehot,
                    self.flat,
                    avail_scope,
                    &shadow_stateful_set,
                    &empty_init,
                );
                let mut internal_set: HashSet<FlatSigId> = HashSet::new();
                collect_seq_shadow_needs(
                    &seq_stmts,
                    &mut HashMap::new(),
                    &mut internal_set,
                    self.flat,
                    &shadow_stateful_set,
                );
                internal_set.extend(extra_int_shadows);
                internal_set.retain(|r| !cross_shadow_set.contains(r));
                let mut internal_shadows: Vec<FlatSigId> = internal_set.iter().copied().collect();
                internal_shadows.sort();

                let mut group_written_regs = HashSet::new();
                let mut raw_stmt_reads = HashSet::new();
                collect_stmt_sig_io(&seq_stmts, &mut group_written_regs, &mut raw_stmt_reads);
                group_written_regs.retain(|s| shadow_stateful_set.contains(s));
                let initial_mutated_k: HashSet<FlatSigId> =
                    if written_before_k.len() <= 32 || has_redor_if(&seq_stmts) {
                        written_before_k
                            .iter()
                            .copied()
                            .filter(|r| !cross_shadow_set.contains(r) && !internal_set.contains(r))
                            .collect()
                    } else {
                        let mut m = HashSet::new();
                        let mut maybe_add = |s: FlatSigId| {
                            if written_before_k.contains(&s)
                                && !cross_shadow_set.contains(&s)
                                && !internal_set.contains(&s)
                            {
                                m.insert(s);
                            }
                        };
                        for &s in &raw_stmt_reads {
                            maybe_add(s);
                        }
                        for &rhs in cand_wire_defs_k.values() {
                            visit_expr_sigs(rhs, &mut maybe_add);
                        }
                        m
                    };
                let writable_unshadowed_k: HashSet<FlatSigId> = group_written_regs
                    .iter()
                    .copied()
                    .filter(|r| !cross_shadow_set.contains(r) && !internal_set.contains(r))
                    .collect();
                written_before_k.extend(group_written_regs);

                let mut seq_reads = HashSet::new();
                let mut g_tracker =
                    SeqMutTracker::new(&initial_mutated_k, &writable_unshadowed_k);
                collect_seq_emitted_reads_filtered_scoped(
                    &seq_stmts,
                    &cand_wire_defs_k,
                    &self.guaranteed_onehot,
                    self.flat,
                    avail_scope,
                    &mut g_tracker,
                    &|a| {
                        self.can_emit_indexed_action_with_dsts(a, &|s| {
                            waw_stateful_set.contains(&s)
                        })
                    },
                    &mut seq_reads,
                );
                let wire_defs_sigs: HashSet<FlatSigId> = seq_reads
                    .into_iter()
                    .chain(raw_stmt_reads.iter().copied())
                    .collect();

                let mut raw_reads = HashSet::new();
                for &cnode in &comb_nodes {
                    collect_comb_node_read_sigs(cnode, self.flat, &mut raw_reads);
                    if let Some(gs) = guard_plan.node_guards.get(&cnode) {
                        for &g in gs {
                            if g != rk {
                                raw_reads.insert(g);
                            }
                        }
                    }
                }
                for &mi in &memories {
                    let ram = &self.flat.memories[mi];
                    if let Some(en) = ram.enable
                        && en != rk
                    {
                        raw_reads.insert(en);
                    }
                    if ram.synchronous {
                        raw_reads.insert(ram.raddr);
                    }
                    raw_reads.extend([ram.waddr, ram.wdata, ram.wmask]);
                }
                for &ii in &island_indices {
                    let isl = &dom.fused_islands[ii];
                    raw_reads.extend(isl.input_signals.iter().copied());
                    if let Some(gate) = &isl.gate {
                        let skip_gate =
                            matches!(gate, Expr::Signal { id, width: 1 } if FlatSigId(id.0) == rk);
                        if !skip_gate {
                            collect_expr_sigs(gate, &mut raw_reads);
                        }
                    }
                }
                raw_reads.extend(wire_defs_sigs.iter().copied());

                let mut ext_params: Vec<FlatSigId> = raw_reads
                    .into_iter()
                    .filter(|s| {
                        self.flat.signal(*s).width > 0
                            && !c_k_written.contains(s)
                            && !guard_plan.dead_sigs.contains(s)
                            && (matches!(
                                self.flat.signal(*s).kind,
                                SignalKind::PortInput | SignalKind::PortOutput | SignalKind::Wire
                            ) || cross_shadow_set.contains(s))
                    })
                    .collect();
                ext_params.sort();
                ext_params.dedup();

                groups.push(GatedGroupPlan {
                    root_en: rk,
                    comb_nodes,
                    memories,
                    island_indices,
                    seq_stmts,
                    internal_shadows,
                    ext_params,
                    wire_defs_sigs,
                    writable_unshadowed: writable_unshadowed_k,
                    initial_mutated: initial_mutated_k,
                });
            }

            let cached_wire_guards = if subset.is_some() {
                HashMap::new()
            } else {
                self.compute_cached_wire_guards(&guard_plan, &groups)
            };

            return DomainSteadyPlan {
                guard_plan,
                assertion_plan,
                groups,
                base_pre_nodes,
                base_written_wires,
                base_written_outs,
                base_memories,
                base_island_indices,
                base_seq_stmts,
                cross_shadows,
                base_shadows,
                base_writable_unshadowed,
                base_initial_mutated,
                cached_wire_guards,
            };
        }
    }

    pub(crate) fn compute_cached_wire_guards(
        &self,
        guard_plan: &PreSeqGuardPlan,
        groups: &[GatedGroupPlan],
    ) -> HashMap<FlatSigId, HashSet<FlatSigId>> {
        let mut cached_wire_guards = guard_plan.external_sig_guards.clone();
        for grp in groups {
            if grp.should_outline() {
                let mut g_enriched = HashSet::new();
                g_enriched.insert(grp.root_en);
                for (&pg, zeros) in &guard_plan.zero_when_guard_false {
                    if zeros.contains(&grp.root_en) {
                        g_enriched.insert(pg);
                    }
                }
                for &p in &grp.ext_params {
                    if self.cached_state_wire_set.contains(&p) {
                        cached_wire_guards
                            .entry(p)
                            .and_modify(|gs| gs.retain(|g| g_enriched.contains(g)))
                            .or_insert_with(|| g_enriched.clone());
                    }
                }
            }
        }
        let mut state_written_set: HashSet<FlatSigId> = HashSet::new();
        for &cnode in &self.analyzed.state_output_comb_nodes {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            state_written_set.extend(ws);
        }
        for gs in cached_wire_guards.values_mut() {
            gs.retain(|g| {
                !self.unpacked_arrays.contains_key(g)
                    && self.flat.signal(*g).width <= 64
                    && (self.flat.signal(*g).kind == SignalKind::Reg
                        || state_written_set.contains(g))
            });
        }
        cached_wire_guards.retain(|_, gs| !gs.is_empty());
        cached_wire_guards
    }

    pub(crate) fn emit_gated_group_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        steady_plan: &DomainSteadyPlan,
        grp: &GatedGroupPlan,
        base_overrides: &HashMap<FlatSigId, String>,
        is_outlined: bool,
        available_outputs: &HashSet<FlatSigId>,
    ) -> Result<(), SimError> {
        self.emit_gated_group_body_with_override_wires(
            dom,
            steady_plan,
            grp,
            base_overrides,
            is_outlined,
            available_outputs,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_gated_group_body_with_override_wires(
        &mut self,
        dom: &ClockDomainAnalysis,
        steady_plan: &DomainSteadyPlan,
        grp: &GatedGroupPlan,
        base_overrides: &HashMap<FlatSigId, String>,
        is_outlined: bool,
        available_outputs: &HashSet<FlatSigId>,
        precomputed_override_wires: Option<&HashSet<FlatSigId>>,
    ) -> Result<(), SimError> {
        let part_id = match self.part_ctx {
            PartitionEmitMode::ParallelStep { part_id } => Some(part_id),
            _ => None,
        };
        let mut c_k_written = HashSet::new();
        for &cnode in &grp.comb_nodes {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            c_k_written.extend(ws);
        }

        let mut stripped_guards: HashMap<CombNode, Vec<FlatSigId>> = HashMap::new();
        let mut external_uses: HashSet<FlatSigId> = HashSet::new();
        for &cnode in &grp.comb_nodes {
            if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cnode) {
                let sgs: Vec<FlatSigId> = gs.iter().copied().filter(|&g| g != grp.root_en).collect();
                if !sgs.is_empty() {
                    stripped_guards.insert(cnode, sgs);
                }
            }
        }
        for &mi in &grp.memories {
            let ram = &self.flat.memories[mi];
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

        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        self.emit_clustered_comb_nodes(
            &grp.comb_nodes,
            &stripped_guards,
            &external_uses,
            base_overrides,
            &mut dst_map,
            &mut local_wires,
        )?;

        let mut pre_edge_overrides = base_overrides.clone();
        pre_edge_overrides.extend(local_wires);
        let empty_ring = HashMap::new();
        let edge_scope = ReadScope::Member {
            overrides: &pre_edge_overrides,
            ring_elem_overrides: &empty_ring,
        };

        for &mi in &grp.memories {
            let ram = &self.flat.memories[mi];
            if ram.enable == Some(grp.root_en) {
                self.emit_memory_edge_updates(mi, ram, &edge_scope);
            } else {
                self.emit_memory_edge(mi, ram, &edge_scope);
            }
        }
        for &ii in &grp.island_indices {
            self.emit_island_eval(&dom.fused_islands[ii], Some(grp.root_en), &edge_scope)?;
        }

        let mut read_overrides = pre_edge_overrides;
        self.emit_shadow_snapshots(&grp.internal_shadows, &mut read_overrides);

        let reg_dsts = if let Some(k) = part_id
            && let Some(pp) = self.active_partition_plan
        {
            let part = &pp.partitions[k];
            part.private_regs
                .iter()
                .chain(part.boundary_regs.iter())
                .map(|&r| (r, self.reg_lvalue_expr(r)))
                .collect()
        } else {
            self.stateful_reg_member_map(dom)
        };
        let empty_set = HashSet::new();
        let owned_override_wires: HashSet<FlatSigId>;
        let override_wires: &HashSet<FlatSigId> = if let Some(pre) = precomputed_override_wires {
            pre
        } else if base_overrides.is_empty() {
            &empty_set
        } else {
            let mut ow = HashSet::new();
            for &sig in base_overrides.keys() {
                if self.flat.signal(sig).kind == SignalKind::Wire {
                    ow.insert(sig);
                }
            }
            owned_override_wires = ow;
            &owned_override_wires
        };
        let empty_regs = HashSet::new();
        let owned_state_wires: HashSet<FlatSigId>;
        let owned_tile_cached_wires: HashSet<FlatSigId>;
        let (wire_defs, scope_list): (WireDefs<'_>, [&HashSet<FlatSigId>; 3]) =
            if is_outlined || part_id.is_some() {
                let w_sets_with_dead: [&HashSet<FlatSigId>; 5] = if part_id.is_none() {
                    [
                        &c_k_written,
                        override_wires,
                        &steady_plan.base_written_wires,
                        &self.cached_state_wire_set,
                        &steady_plan.guard_plan.dead_sigs,
                    ]
                } else {
                    [
                        &c_k_written,
                        override_wires,
                        &steady_plan.base_written_wires,
                        &empty_set,
                        &steady_plan.guard_plan.dead_sigs,
                    ]
                };
                let o_sets: [&HashSet<FlatSigId>; 4] = if part_id.is_none() {
                    [
                        available_outputs,
                        &steady_plan.base_written_outs,
                        &self.cached_state_output_set,
                        &c_k_written,
                    ]
                } else {
                    [
                        available_outputs,
                        &steady_plan.base_written_outs,
                        &empty_set,
                        &c_k_written,
                    ]
                };
                let wd = self.wire_def_index.filter_safe_for_stmts(
                    self.flat,
                    &grp.seq_stmts,
                    &empty_regs,
                    &w_sets_with_dead,
                    &o_sets,
                    is_outlined.then_some(base_overrides),
                );
                let tile_c_ref: &HashSet<FlatSigId> =
                    if is_outlined && part_id.is_none() && self.is_gpu() && self.use_state_cache {
                        owned_tile_cached_wires = self
                            .cached_state_wire_set
                            .iter()
                            .copied()
                            .filter(|&s| {
                                self.flat.signal(s).width > gpu::GPU_LOCAL_CACHED_WIRE_MAX_W
                            })
                            .collect();
                        &owned_tile_cached_wires
                    } else {
                        &empty_set
                    };
                (wd, [&c_k_written, override_wires, tile_c_ref])
            } else {
                let w_sets_with_dead: [&HashSet<FlatSigId>; 5] = [
                    &c_k_written,
                    override_wires,
                    &self.cached_state_wire_set,
                    &steady_plan.base_written_wires,
                    &steady_plan.guard_plan.dead_sigs,
                ];
                let o_sets: [&HashSet<FlatSigId>; 4] = [
                    available_outputs,
                    &steady_plan.base_written_outs,
                    &self.cached_state_output_set,
                    &c_k_written,
                ];
                let wd = self.wire_def_index.filter_safe_for_stmts(
                    self.flat,
                    &grp.seq_stmts,
                    &empty_regs,
                    &w_sets_with_dead,
                    &o_sets,
                    None,
                );
                let state_w_ref: &HashSet<FlatSigId> = if self.cached_state_wire_set.is_empty() {
                    &empty_set
                } else {
                    owned_state_wires = self.cached_state_wire_set.clone();
                    &owned_state_wires
                };
                (wd, [&c_k_written, override_wires, state_w_ref])
            };
        let seq_scope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &empty_ring,
        };
        let mut g_tracker = SeqMutTracker::new(&grp.initial_mutated, &grp.writable_unshadowed);
        self.emit_stmts_with_seq_opt_scoped(
            &grp.seq_stmts,
            &wire_defs,
            &seq_scope,
            &reg_dsts,
            SigSetRef(&scope_list),
            &mut g_tracker,
        )?;

        for &ii in &grp.island_indices {
            self.emit_island_commit(&dom.fused_islands[ii], Some(grp.root_en));
        }
        Ok(())
    }

    pub(crate) fn emit_outlined_gated_group(
        &mut self,
        cname: &str,
        g_idx: usize,
        dom: &ClockDomainAnalysis,
        steady_plan: &DomainSteadyPlan,
        grp: &GatedGroupPlan,
        part_id: Option<usize>,
    ) -> Result<(), SimError> {
        let mut params = Vec::with_capacity(
            grp.ext_params.len()
                + usize::from(part_id.is_some()) * 2
                + usize::from(self.is_gpu()) * 2,
        );
        if self.is_gpu() {
            params.push("WarpTile* NEO_GPU_RESTRICT _tile".to_string());
            params.push("uint32_t _lane".to_string());
        }
        if part_id.is_some() {
            params.push("uint32_t _cur".to_string());
            params.push("uint32_t _nxt".to_string());
        }
        let mut base_overrides: HashMap<FlatSigId, String> = HashMap::new();
        for &sig in &grp.ext_params {
            if self.is_gpu_tile_backed_cached_wire(sig) {
                continue;
            }
            let pname = format!("_p_{}", sig.0);
            let pty = if let Some(&ua) = self.unpacked_arrays.get(&sig) {
                format!("const std::array<{}, {}>&", cpp_type(ua.elem_w), ua.count)
            } else {
                format!("neo_sim::param_t<{}>", self.flat.signal(sig).width)
            };
            params.push(format!("{pty} {pname}"));
            base_overrides.insert(sig, pname);
        }
        let root_sig = self.flat.signal(grp.root_en);
        if root_sig.kind == SignalKind::Wire && root_sig.width == 1 {
            base_overrides
                .entry(grp.root_en)
                .or_insert_with(|| "static_cast<uint8_t>(1ULL)".to_string());
        }
        let sig_str = params.join(", ");
        let noinline_pfx = self.noinline_prefix();
        let static_pfx = if self.is_gpu() { "static " } else { "" };
        let fn_name = match part_id {
            Some(k) => format!("step_part_{k}_gated_{g_idx}"),
            None => format!("step_gated_{cname}_{g_idx}"),
        };
        self.line(&format!(
            "{noinline_pfx}{static_pfx}void {fn_name}({sig_str}) noexcept {{"
        ));
        self.indent += 1;
        if part_id.is_some() {
            self.line("(void)_cur; (void)_nxt;");
        }
        let mut avail_outs = HashSet::new();
        for &sig in &grp.ext_params {
            if self.flat.signal(sig).kind == SignalKind::PortOutput {
                avail_outs.insert(sig);
            }
        }
        self.emit_gated_group_body(
            dom,
            steady_plan,
            grp,
            &base_overrides,
            true,
            &avail_outs,
        )?;
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    pub(crate) fn emit_domain_steady_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        steady_plan: &DomainSteadyPlan,
    ) -> Result<(), SimError> {
        self.emit_steady_plan_body(dom, steady_plan, None)
    }

    pub(crate) fn emit_steady_plan_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        steady_plan: &DomainSteadyPlan,
        subset: Option<&PartitionSubset<'_>>,
    ) -> Result<(), SimError> {
        let cname = cpp_ident(&self.flat.clocks[dom.clock.0 as usize].name);
        let part_id = subset.map(|s| s.part.id);
        let assert_set = subset.map(|s| &s.assert_set);

        let empty_set = HashSet::new();
        let base_avail_wires = if subset.is_some() {
            &steady_plan.base_written_wires
        } else if self.cached_state_wire_set.is_empty() {
            &steady_plan.base_written_wires
        } else {
            &empty_set // placeholder only in branch below
        };
        let owned_base_avail_wires;
        let base_avail_wires_ref: &HashSet<FlatSigId> = if subset.is_some() || self.cached_state_wire_set.is_empty() {
            base_avail_wires
        } else {
            let mut s = self.cached_state_wire_set.clone();
            s.extend(steady_plan.base_written_wires.iter().copied());
            owned_base_avail_wires = s;
            &owned_base_avail_wires
        };
        let base_avail_outputs = if subset.is_some() {
            steady_plan.base_written_outs.clone()
        } else {
            let mut s = self.cached_state_output_set.clone();
            s.extend(steady_plan.base_written_outs.iter().copied());
            s
        };
        let empty_regs = HashSet::new();
        let base_wire_defs = self.wire_def_index.filter_safe_for_stmts(
            self.flat,
            &steady_plan.base_seq_stmts,
            &empty_regs,
            &[base_avail_wires_ref, &steady_plan.guard_plan.dead_sigs],
            &[&base_avail_outputs],
            None,
        );

        let base_waw_stateful_set: HashSet<FlatSigId> = if let Some(sub) = subset {
            sub.part
                .private_regs
                .iter()
                .chain(sub.part.boundary_regs.iter())
                .copied()
                .collect()
        } else {
            dom.stateful_regs.iter().copied().collect()
        };
        let mut base_seq_reads = HashSet::new();
        let mut base_read_tracker = SeqMutTracker::new(
            &steady_plan.base_initial_mutated,
            &steady_plan.base_writable_unshadowed,
        );
        collect_seq_emitted_reads_filtered(
            &steady_plan.base_seq_stmts,
            &base_wire_defs,
            &self.guaranteed_onehot,
            self.flat,
            base_avail_wires_ref,
            &mut base_read_tracker,
            &|a| self.can_emit_indexed_action_with_dsts(a, &|s| base_waw_stateful_set.contains(&s)),
            &mut base_seq_reads,
        );
        let mut raw_base_ws = HashSet::new();
        collect_stmt_sig_io(
            &steady_plan.base_seq_stmts,
            &mut raw_base_ws,
            &mut base_seq_reads,
        );

        let mut early_needed_sigs: HashSet<FlatSigId> = HashSet::new();
        self.collect_assertion_reads_for_subset(
            dom,
            false,
            assert_set,
            &steady_plan.assertion_plan,
            &mut early_needed_sigs,
        );
        for grp in &steady_plan.groups {
            early_needed_sigs.insert(grp.root_en);
            early_needed_sigs.extend(grp.ext_params.iter().copied());
            early_needed_sigs.extend(grp.wire_defs_sigs.iter().copied());
        }

        let mut base_post_reads = base_seq_reads;
        for &mi in &steady_plan.base_memories {
            let ram = &self.flat.memories[mi];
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
            if let Some(gate) = &isl.gate {
                collect_expr_sigs(gate, &mut base_post_reads);
            }
        }
        if subset.is_none() {
            for inst in &self.flat.submodule_insts {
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
            self.flat,
            dom,
            steady_plan,
            &early_needed_sigs,
            &self.cached_state_wire_set,
        );

        let mut early_external_uses = early_needed_sigs;
        early_external_uses.extend(base_post_reads.iter().copied());
        for &cnode in &late_nodes {
            collect_comb_node_read_sigs(cnode, self.flat, &mut early_external_uses);
            if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cnode) {
                early_external_uses.extend(gs.iter().copied());
            }
        }

        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let empty_overrides = HashMap::new();
        self.emit_clustered_comb_nodes(
            &early_nodes,
            &steady_plan.guard_plan.node_guards,
            &early_external_uses,
            &empty_overrides,
            &mut dst_map,
            &mut local_wires,
        )?;

        let empty_ring = HashMap::new();
        let assert_scope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &empty_ring,
        };
        self.emit_assertions_only_subset(
            dom,
            false,
            assert_set,
            &steady_plan.assertion_plan,
            &assert_scope,
        );

        // Snapshot cross-group shadows before any gated group runs.
        let mut cross_and_wires = local_wires;
        self.emit_shadow_snapshots(&steady_plan.cross_shadows, &mut cross_and_wires);

        // Pre-copy conditional boundary regs and gated sync RAMs before gated groups run
        // so skipped groups retain pre-edge `_cur` values in `_nxt`.
        if let Some(sub) = subset
            && let Some(pp) = self.active_partition_plan
        {
            let k = sub.part.id;
            for &r in &sub.part.boundary_regs {
                if !pp.boundary_reg_uncond.get(&r).copied().unwrap_or(false) {
                    let rname = &self.sig_names[r.0 as usize];
                    self.line(&format!(
                        "boundary_[_nxt].p{k}.r_{rname} = boundary_[_cur].p{k}.r_{rname};"
                    ));
                }
            }
            for &mi in &sub.part.memories {
                let ram = &self.flat.memories[mi];
                if pp.boundary_sync_rams.contains(&mi)
                    && (ram.enable.is_some() || ram.read_enable.is_some())
                {
                    self.line(&format!(
                        "boundary_[_nxt].p{k}.ram_q_{mi} = boundary_[_cur].p{k}.ram_q_{mi};"
                    ));
                }
            }
        }

        // Execute gated groups G_0..G_{m-1}.
        let mut cross_wire_set: HashSet<FlatSigId> = HashSet::new();
        for &sig in cross_and_wires.keys() {
            if self.flat.signal(sig).kind == SignalKind::Wire {
                cross_wire_set.insert(sig);
            }
        }
        let caller_scope = ReadScope::Member {
            overrides: &cross_and_wires,
            ring_elem_overrides: &empty_ring,
        };
        for (g_idx, grp) in steady_plan.groups.iter().enumerate() {
            let en_s = self.read_sig(grp.root_en, &caller_scope);
            if grp.should_outline() {
                let mut args = Vec::with_capacity(
                    grp.ext_params.len()
                        + usize::from(part_id.is_some()) * 2
                        + usize::from(self.is_gpu()) * 2,
                );
                if self.is_gpu() {
                    args.push("_tile".to_string());
                    args.push("_lane".to_string());
                }
                if part_id.is_some() {
                    args.push("_cur".to_string());
                    args.push("_nxt".to_string());
                }
                for &s in &grp.ext_params {
                    if self.is_gpu_tile_backed_cached_wire(s) {
                        continue;
                    }
                    args.push(self.read_sig(s, &caller_scope));
                }
                let fn_name = match part_id {
                    Some(k) => format!("step_part_{k}_gated_{g_idx}"),
                    None => format!("step_gated_{cname}_{g_idx}"),
                };
                self.line(&format!("if (({en_s}) != 0) {fn_name}({});", args.join(", ")));
            } else {
                self.line(&format!("if (({en_s}) != 0) {{"));
                self.indent += 1;
                self.emit_gated_group_body_with_override_wires(
                    dom,
                    steady_plan,
                    grp,
                    &cross_and_wires,
                    false,
                    &base_avail_outputs,
                    Some(&cross_wire_set),
                )?;
                self.indent -= 1;
                self.line("}");
            }
        }

        // Snapshot gated boundary pipeline islands unconditionally after gated groups finish
        // so `_nxt` stays valid even when a gated helper is skipped.
        if let Some(sub) = subset
            && let Some(pp) = self.active_partition_plan
        {
            let k = sub.part.id;
            let base_isl_set: HashSet<usize> =
                steady_plan.base_island_indices.iter().copied().collect();
            for &ii in &sub.part.islands {
                if !base_isl_set.contains(&ii) {
                    let id = dom.fused_islands[ii].id;
                    if pp.boundary_islands.contains(&id) {
                        let ring_expr = self.pipe_ring_expr(id);
                        let head_expr = self.pipe_head_expr(id);
                        self.line(&format!(
                            "boundary_[_nxt].p{k}.pipe_out_{id} = {ring_expr}[{head_expr}];"
                        ));
                    }
                }
            }
        }

        if !late_nodes.is_empty() {
            let mut late_dst_map: HashMap<FlatSigId, String> = HashMap::new();
            let mut late_local_wires: HashMap<FlatSigId, String> = HashMap::new();
            self.emit_clustered_comb_nodes(
                &late_nodes,
                &steady_plan.guard_plan.node_guards,
                &base_post_reads,
                &cross_and_wires,
                &mut late_dst_map,
                &mut late_local_wires,
            )?;
            cross_and_wires.extend(late_local_wires);
        }

        let base_edge_scope = ReadScope::Member {
            overrides: &cross_and_wires,
            ring_elem_overrides: &empty_ring,
        };
        for &mi in &steady_plan.base_memories {
            self.emit_memory_edge_for_clock(mi, &self.flat.memories[mi], dom.clock, &base_edge_scope);
        }
        for &ii in &steady_plan.base_island_indices {
            self.emit_island_eval(&dom.fused_islands[ii], None, &base_edge_scope)?;
        }
        if subset.is_none() {
            self.emit_submodule_edges_for_clock(dom.clock, false, &base_edge_scope)?;
        }

        let mut base_read_overrides = cross_and_wires;
        self.emit_shadow_snapshots(&steady_plan.base_shadows, &mut base_read_overrides);
        let reg_dsts = if let Some(sub) = subset {
            sub.part
                .private_regs
                .iter()
                .chain(sub.part.boundary_regs.iter())
                .map(|&r| (r, self.reg_lvalue_expr(r)))
                .collect()
        } else {
            self.stateful_reg_member_map(dom)
        };
        let base_seq_scope = ReadScope::Member {
            overrides: &base_read_overrides,
            ring_elem_overrides: &empty_ring,
        };
        let mut base_emit_tracker = SeqMutTracker::new(
            &steady_plan.base_initial_mutated,
            &steady_plan.base_writable_unshadowed,
        );
        self.emit_stmts_with_seq_opt(
            &steady_plan.base_seq_stmts,
            &base_wire_defs,
            &base_seq_scope,
            &reg_dsts,
            base_avail_wires_ref,
            &mut base_emit_tracker,
        )?;

        for &ii in &steady_plan.base_island_indices {
            self.emit_island_commit(&dom.fused_islands[ii], None);
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn prepare_domain_step_plan(
        &self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
    ) -> (
        Vec<CombNode>,
        HashSet<FlatSigId>,
        HashSet<FlatSigId>,
        Vec<Stmt>,
        Vec<Stmt>,
        HashSet<FlatSigId>,
        Vec<(FlatSigId, HashSet<FlatSigId>)>,
        PreSeqGuardPlan,
        WireDefs<'a>,
        Vec<FlatSigId>,
        FoldedAssertionPlan,
    ) {
        let pre_nodes: Vec<CombNode> = dom
            .pre_seq_comb_nodes
            .iter()
            .copied()
            .filter(|n| !self.state_output_comb_set.contains(n))
            .collect();
        let mut available_wires = self.cached_state_wire_set.clone();
        let mut available_outputs = self.cached_state_output_set.clone();
        for &cnode in &pre_nodes {
            let mut pre_written = Vec::new();
            collect_comb_node_written_sigs(cnode, self.flat, &mut pre_written);
            for sig in pre_written {
                match self.flat.signal(sig).kind {
                    SignalKind::Wire => {
                        available_wires.insert(sig);
                    }
                    SignalKind::PortOutput => {
                        available_outputs.insert(sig);
                    }
                    SignalKind::PortInput | SignalKind::Reg => {}
                }
            }
        }

        let candidate_wire_defs = self.wire_def_index.filter_safe_for_available(
            self.flat,
            &HashSet::new(),
            &available_wires,
            &available_outputs,
        );
        let opt_reset_seq = if reset_active {
            Vec::new()
        } else {
            optimize_seq_stmts(
                &dom.stateful_reset_seq_stmts,
                &candidate_wire_defs,
                self.flat,
            )
        };
        let opt_unreset_seq = optimize_seq_stmts(
            &dom.stateful_unreset_seq_stmts,
            &candidate_wire_defs,
            self.flat,
        );

        let mut combined_seq = opt_reset_seq.clone();
        combined_seq.extend(opt_unreset_seq.iter().cloned());
        let stateful_set: HashSet<FlatSigId> = dom.stateful_regs.iter().copied().collect();
        let mut shadow_set: HashSet<FlatSigId> = if reset_active {
            let mut s = HashSet::new();
            collect_seq_shadow_needs(
                &combined_seq,
                &mut HashMap::new(),
                &mut s,
                self.flat,
                &stateful_set,
            );
            s
        } else {
            dom.needs_shadow_regs.iter().copied().collect()
        };
        let empty_init = HashSet::new();
        let extra_shadows = collect_indexed_action_extra_shadows(
            &combined_seq,
            &candidate_wire_defs,
            &self.guaranteed_onehot,
            self.flat,
            &available_wires,
            &stateful_set,
            &empty_init,
        );
        shadow_set.extend(extra_shadows);
        let mut effective_shadows: Vec<FlatSigId> = dom
            .stateful_regs
            .iter()
            .copied()
            .filter(|r| shadow_set.contains(r))
            .collect();
        effective_shadows.sort();

        let unshadowed_written: HashSet<FlatSigId> = dom
            .stateful_regs
            .iter()
            .copied()
            .filter(|r| !shadow_set.contains(r))
            .collect();
        let wire_defs = self.wire_def_index.filter_safe(
            self.flat,
            &unshadowed_written,
            &available_wires,
            &available_outputs,
        );

        let assertion_plan =
            self.plan_folded_assertions(dom, reset_active, &available_wires, &available_outputs);
        let (unconditional_reads, extra_guarded_reads) =
            self.seed_domain_guard_uses(dom, reset_active, &assertion_plan);
        let non_scalar_regs: HashSet<FlatSigId> = self.unpacked_arrays.keys().copied().collect();
        let guard_plan = plan_pre_seq_guards(
            &pre_nodes,
            &combined_seq,
            &wire_defs,
            &self.guaranteed_onehot,
            &unconditional_reads,
            &extra_guarded_reads,
            &self.cached_state_wire_set,
            &self.cached_state_output_set,
            &non_scalar_regs,
            &empty_init,
            &empty_init,
            self.flat,
        );
        (
            pre_nodes,
            available_wires,
            available_outputs,
            opt_reset_seq,
            opt_unreset_seq,
            unconditional_reads,
            extra_guarded_reads,
            guard_plan,
            wire_defs,
            effective_shadows,
            assertion_plan,
        )
    }

    pub(crate) fn emit_domain_step_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
    ) -> Result<(), SimError> {
        let (
            pre_nodes,
            available_wires,
            _available_outputs,
            opt_reset_seq,
            opt_unreset_seq,
            unconditional_reads,
            extra_guarded_reads,
            guard_plan,
            wire_defs,
            effective_shadows,
            assertion_plan,
        ) = self.prepare_domain_step_plan(dom, reset_active);

        let live_nodes: Vec<CombNode> = pre_nodes
            .iter()
            .copied()
            .filter(|cnode| {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(*cnode, self.flat, &mut ws);
                ws.is_empty() || !ws.iter().all(|s| guard_plan.dead_sigs.contains(s))
            })
            .collect();

        let mut seq_external_uses = unconditional_reads;
        for (s, _) in &extra_guarded_reads {
            seq_external_uses.insert(*s);
        }
        self.collect_assertion_reads_for_dom(
            dom,
            reset_active,
            &assertion_plan,
            &mut seq_external_uses,
        );
        {
            let mut sr = HashSet::new();
            let empty_regs = HashSet::new();
            let mut step_tracker = SeqMutTracker::new(&empty_regs, &empty_regs);
            collect_seq_emitted_reads(
                &opt_reset_seq,
                &wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                &available_wires,
                &mut step_tracker,
                &mut sr,
            );
            collect_seq_emitted_reads(
                &opt_unreset_seq,
                &wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                &available_wires,
                &mut step_tracker,
                &mut sr,
            );
            seq_external_uses.extend(sr);
        }
        for gs in guard_plan.node_guards.values() {
            seq_external_uses.extend(gs.iter().copied());
        }

        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let empty_overrides = HashMap::new();
        self.emit_clustered_comb_nodes(
            &live_nodes,
            &guard_plan.node_guards,
            &seq_external_uses,
            &empty_overrides,
            &mut dst_map,
            &mut local_wires,
        )?;

        let empty_ring = HashMap::new();
        let scope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &empty_ring,
        };
        self.emit_edge_effects(dom, reset_active, &assertion_plan, &scope);
        self.emit_submodule_edges_for_clock(dom.clock, reset_active, &scope)?;

        let mut evaluated_islands = Vec::new();
        for isl in &dom.fused_islands {
            if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                continue;
            }
            self.emit_island_eval(isl, None, &scope)?;
            evaluated_islands.push(isl);
        }

        let mut read_overrides = local_wires;
        self.emit_shadow_snapshots(&effective_shadows, &mut read_overrides);

        let reg_dsts = self.stateful_reg_member_map(dom);
        let read_scope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &empty_ring,
        };
        if reset_active {
            let empty = HashMap::new();
            let const_scope = ReadScope::PureLocal { locals: &empty };
            self.emit_seq_stmts(dom, &dom.stateful_reset_stmts, &const_scope, &reg_dsts, false)?;
            if !dom.cascaded_async_reset_stmts.is_empty() {
                let all_reg_dsts = self.all_reg_member_map();
                self.emit_seq_stmts(
                    dom,
                    &dom.cascaded_async_reset_stmts,
                    &const_scope,
                    &all_reg_dsts,
                    false,
                )?;
            }
            let empty_regs = HashSet::new();
            let mut unrst_tracker = SeqMutTracker::new(&empty_regs, &empty_regs);
            self.emit_stmts_with_seq_opt(
                &opt_unreset_seq,
                &wire_defs,
                &read_scope,
                &reg_dsts,
                &available_wires,
                &mut unrst_tracker,
            )?;
        } else {
            let empty_regs = HashSet::new();
            let mut step_tracker = SeqMutTracker::new(&empty_regs, &empty_regs);
            self.emit_stmts_with_seq_opt(
                &opt_reset_seq,
                &wire_defs,
                &read_scope,
                &reg_dsts,
                &available_wires,
                &mut step_tracker,
            )?;
            self.emit_stmts_with_seq_opt(
                &opt_unreset_seq,
                &wire_defs,
                &read_scope,
                &reg_dsts,
                &available_wires,
                &mut step_tracker,
            )?;
        }

        for isl in &dom.fused_islands {
            if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                self.line(&format!("init_pipe_{}(true);", isl.id));
            } else if evaluated_islands.iter().any(|e| e.id == isl.id) {
                self.emit_island_commit(isl, None);
            }
        }

        Ok(())
    }

    fn emit_batch_methods(
        &mut self,
        dom_idx: usize,
        clk: &FlatClock,
        dom: &ClockDomainAnalysis,
    ) -> Result<(), SimError> {
        let cname = cpp_ident(&clk.name);
        let soa_params = self.soa_param_list();

        let trivial_delay_in_large_domain = self.active_partition_plan.is_some()
            || (dom.stateful_regs.len() >= 8
                && !dom.fused_islands.iter().any(island_has_comb_work));
        let emit_std_domain_soa = |this: &mut Self| {
            if this.is_mt()
                && this.clock_indep.all_independent
                && mt::domain_has_soa_batch(dom_idx, this.analyzed, this.clock_indep)
            {
                let std_params = this.std_domain_soa_param_list(dom_idx);
                this.blank();
                this.line(&format!(
                    "// Thread-safe domain-isolated SoA batch step for clock `{cname}`."
                ));
                this.line(&format!(
                    "void step_batch_{cname}_domain_soa({std_params}) noexcept {{"
                ));
                this.indent += 1;
                this.line("for (size_t i = 0; i < n; ++i) {");
                this.indent += 1;
                for &s in &this.clock_indep.domain_input_ports[dom_idx] {
                    let pname = cpp_ident(&this.flat.signal(s).name);
                    this.line(&format!("{pname} = in_{pname}[i];"));
                }
                this.line(&format!("step_domain_{cname}();"));
                for &s in &this.clock_indep.domain_output_ports[dom_idx] {
                    let pname = cpp_ident(&this.flat.signal(s).name);
                    this.line(&format!("out_{pname}[i] = {pname};"));
                }
                this.indent -= 1;
                this.line("}");
                this.indent -= 1;
                this.line("}");
            }
        };

        match dom.batch_strategy {
            BatchStrategy::OpenLoopVectorized { island_id, depth } => {
                let isl = self.islands[&island_id];
                // Emit a helper that converts `PipeOut_k` -> `Outputs` (evaluating domain_output_comb_nodes).
                self.emit_pipe_out_to_outputs_helper(isl, dom)?;
                self.blank();

                if self.flat.clocks.len() == 1 {
                    // 1. AoS `step_batch_<clk>`
                    self.line(&format!(
                        "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                    ));
                    self.indent += 1;
                    self.emit_open_loop_batch_body(isl, dom, depth, &cname, false, false, None)?;
                    self.indent -= 1;
                    self.line("}");
                    self.blank();

                    // 2. SoA `step_batch_<clk>_soa` (peak SIMD throughput, zero gather/scatter!)
                    self.line(&format!(
                        "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                    ));
                    self.indent += 1;
                    self.emit_open_loop_batch_body(isl, dom, depth, &cname, true, false, None)?;
                    self.indent -= 1;
                    self.line("}");
                } else {
                    // Multi-clock domain-isolated thread-safe SoA SIMD batch method!
                    // Touches ONLY this clock domain's ring buffer & ports -> zero locks, zero false sharing!
                    let dom_soa_params = self.domain_soa_param_list(isl, dom);
                    if self.is_mt() {
                        let dom_soa_args = self.domain_soa_arg_list(isl, dom);
                        self.line(&format!(
                            "void step_batch_{cname}_domain_soa_impl({dom_soa_params}, bool _allow_mt) noexcept {{"
                        ));
                        self.indent += 1;
                        self.emit_open_loop_batch_body(
                            isl,
                            dom,
                            depth,
                            &cname,
                            true,
                            true,
                            Some("_allow_mt"),
                        )?;
                        self.indent -= 1;
                        self.line("}");
                        self.blank();
                        self.line(&format!(
                            "// Thread-safe domain-isolated vectorized batch step for clock `{cname}`."
                        ));
                        self.line(&format!(
                            "void step_batch_{cname}_domain_soa({dom_soa_params}) noexcept {{ step_batch_{cname}_domain_soa_impl({dom_soa_args}, true); }}"
                        ));
                    } else {
                        self.line(&format!(
                            "// Thread-safe domain-isolated vectorized batch step for clock `{cname}`."
                        ));
                        self.line(&format!(
                            "void step_batch_{cname}_domain_soa({dom_soa_params}) noexcept {{"
                        ));
                        self.indent += 1;
                        self.emit_open_loop_batch_body(isl, dom, depth, &cname, true, true, None)?;
                        self.indent -= 1;
                        self.line("}");
                    }
                }
            }
            BatchStrategy::ClosedLoopSuperStep { k_min } => {
                // 1. AoS `step_batch_<clk>`
                self.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                ));
                self.indent += 1;
                if trivial_delay_in_large_domain {
                    self.emit_scalar_batch_loop(&cname, false);
                } else {
                    self.emit_closed_loop_superstep_body(dom, k_min, &cname, false)?;
                }
                self.indent -= 1;
                self.line("}");
                self.blank();

                // 2. SoA `step_batch_<clk>_soa`
                self.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                ));
                self.indent += 1;
                if trivial_delay_in_large_domain {
                    self.emit_scalar_batch_loop(&cname, true);
                } else {
                    self.emit_closed_loop_superstep_body(dom, k_min, &cname, true)?;
                }
                self.indent -= 1;
                self.line("}");
                emit_std_domain_soa(self);
            }
            BatchStrategy::StandardLoop => {
                // Tight batched loop (hoisted reset, zero convergence overhead).
                self.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                ));
                self.indent += 1;
                self.emit_scalar_batch_loop(&cname, false);
                self.indent -= 1;
                self.line("}");
                self.blank();

                self.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                ));
                self.indent += 1;
                self.emit_scalar_batch_loop(&cname, true);
                self.indent -= 1;
                self.line("}");
                emit_std_domain_soa(self);
            }
        }
        Ok(())
    }

    pub(crate) fn emit_multi_clock_parallel_methods(
        &mut self,
        domains: &[ClockDomainAnalysis],
    ) -> Result<(), SimError> {
        let n_clk = domains.len();
        let step_params: Vec<String> = self
            .flat
            .clocks
            .iter()
            .map(|c| format!("uint64_t n_{}", cpp_ident(&c.name)))
            .collect();
        let step_captures: Vec<String> = self
            .flat
            .clocks
            .iter()
            .map(|c| format!("n_{}", cpp_ident(&c.name)))
            .collect();

        self.line("// Steps all independent clock domains concurrently across CPU cores.");
        self.line(&format!(
            "void step_domains_parallel({}) noexcept {{",
            step_params.join(", ")
        ));
        self.indent += 1;
        self.line("if (mt_threads_ <= 1u) {");
        self.indent += 1;
        for c in &self.flat.clocks {
            let cname = cpp_ident(&c.name);
            self.line(&format!(
                "for (uint64_t _i = 0; _i < n_{cname}; ++_i) step_domain_{cname}();"
            ));
        }
        self.indent -= 1;
        self.line("} else {");
        self.indent += 1;
        self.line(&format!(
            "ensure_pool()->parallel_for_dynamic({n_clk}u, 1u, [this, {}](size_t _d) noexcept {{",
            step_captures.join(", ")
        ));
        self.indent += 1;
        self.line("switch (_d) {");
        for (di, c) in self.flat.clocks.iter().enumerate() {
            let cname = cpp_ident(&c.name);
            self.line(&format!(
                "  case {di}: for (uint64_t _i = 0; _i < n_{cname}; ++_i) step_domain_{cname}(); break;"
            ));
        }
        self.line("  default: break;");
        self.line("}");
        self.indent -= 1;
        self.line("});");
        self.indent -= 1;
        self.line("}");
        if !self.clock_indep.all_outputs_exclusive {
            self.line("eval_comb();");
        }
        self.indent -= 1;
        self.line("}");

        let all_soa_ready = self.clock_indep.all_inputs_exclusive
            && self.clock_indep.all_outputs_exclusive
            && (0..n_clk).all(|di| mt::domain_has_soa_batch(di, self.analyzed, self.clock_indep));
        if all_soa_ready {
            self.blank();
            let mut all_params = Vec::new();
            let mut dom_calls = Vec::new();
            for (di, dom) in domains.iter().enumerate() {
                let cname = cpp_ident(&self.flat.clocks[dom.clock.0 as usize].name);
                let mut call_args = Vec::new();
                match dom.batch_strategy {
                    BatchStrategy::OpenLoopVectorized { island_id, .. } => {
                        let isl = self.islands[&island_id];
                        for &s in &isl.input_signals {
                            let fs = self.flat.signal(s);
                            let pname = cpp_ident(&fs.name);
                            all_params.push(format!(
                                "const {}* __restrict__ in_{pname}",
                                cpp_type(fs.width)
                            ));
                            call_args.push(format!("in_{pname}"));
                        }
                        for &s in &dom.domain_output_ports {
                            let fs = self.flat.signal(s);
                            let pname = cpp_ident(&fs.name);
                            all_params.push(format!(
                                "{}* __restrict__ out_{pname}",
                                cpp_type(fs.width)
                            ));
                            call_args.push(format!("out_{pname}"));
                        }
                        all_params.push(format!("size_t n_{cname}"));
                        call_args.push(format!("n_{cname}"));
                        call_args.push("false".to_string());
                        dom_calls.push(format!(
                            "step_batch_{cname}_domain_soa_impl({});",
                            call_args.join(", ")
                        ));
                    }
                    BatchStrategy::ClosedLoopSuperStep { .. } | BatchStrategy::StandardLoop => {
                        for &s in &self.clock_indep.domain_input_ports[di] {
                            let fs = self.flat.signal(s);
                            let pname = cpp_ident(&fs.name);
                            all_params.push(format!(
                                "const {}* __restrict__ in_{pname}",
                                cpp_type(fs.width)
                            ));
                            call_args.push(format!("in_{pname}"));
                        }
                        for &s in &self.clock_indep.domain_output_ports[di] {
                            let fs = self.flat.signal(s);
                            let pname = cpp_ident(&fs.name);
                            all_params.push(format!(
                                "{}* __restrict__ out_{pname}",
                                cpp_type(fs.width)
                            ));
                            call_args.push(format!("out_{pname}"));
                        }
                        all_params.push(format!("size_t n_{cname}"));
                        call_args.push(format!("n_{cname}"));
                        dom_calls.push(format!(
                            "step_batch_{cname}_domain_soa({});",
                            call_args.join(", ")
                        ));
                    }
                }
            }
            self.line("// Steps all independent clock domains' SoA batches concurrently.");
            self.line(&format!(
                "void step_batch_domains_soa({}) noexcept {{",
                all_params.join(", ")
            ));
            self.indent += 1;
            self.line("if (mt_threads_ <= 1u) {");
            self.indent += 1;
            for call in &dom_calls {
                self.line(call);
            }
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.line(&format!(
                "ensure_pool()->parallel_for_dynamic({n_clk}u, 1u, [=, this](size_t _d) noexcept {{"
            ));
            self.indent += 1;
            self.line("switch (_d) {");
            for (di, call) in dom_calls.iter().enumerate() {
                self.line(&format!("  case {di}: {call} break;"));
            }
            self.line("  default: break;");
            self.line("}");
            self.indent -= 1;
            self.line("});");
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    pub(crate) fn std_domain_soa_param_list(&self, dom_idx: usize) -> String {
        let mut parts = Vec::new();
        for &s in &self.clock_indep.domain_input_ports[dom_idx] {
            let fs = self.flat.signal(s);
            let pname = cpp_ident(&fs.name);
            parts.push(format!(
                "const {}* __restrict__ in_{pname}",
                cpp_type(fs.width)
            ));
        }
        for &s in &self.clock_indep.domain_output_ports[dom_idx] {
            let fs = self.flat.signal(s);
            let pname = cpp_ident(&fs.name);
            parts.push(format!("{}* __restrict__ out_{pname}", cpp_type(fs.width)));
        }
        parts.push("size_t n".to_string());
        parts.join(", ")
    }

    pub(crate) fn domain_soa_arg_list(&self, isl: &PipelineIsland, dom: &ClockDomainAnalysis) -> String {
        let mut parts = Vec::new();
        for &s in &isl.input_signals {
            parts.push(format!("in_{}", cpp_ident(&self.flat.signal(s).name)));
        }
        for &s in &dom.domain_output_ports {
            parts.push(format!("out_{}", cpp_ident(&self.flat.signal(s).name)));
        }
        parts.push("n".to_string());
        parts.join(", ")
    }

    pub(crate) fn domain_soa_param_list(&self, isl: &PipelineIsland, dom: &ClockDomainAnalysis) -> String {
        let mut parts = Vec::new();
        for &s in &isl.input_signals {
            let fs = self.flat.signal(s);
            let pname = cpp_ident(&fs.name);
            parts.push(format!(
                "const {}* __restrict__ in_{pname}",
                cpp_type(fs.width)
            ));
        }
        for &s in &dom.domain_output_ports {
            let fs = self.flat.signal(s);
            let pname = cpp_ident(&fs.name);
            parts.push(format!("{}* __restrict__ out_{pname}", cpp_type(fs.width)));
        }
        parts.push("size_t n".to_string());
        parts.join(", ")
    }

    pub(crate) fn emit_pipe_out_to_outputs_helper(
        &mut self,
        isl: &PipelineIsland,
        dom: &ClockDomainAnalysis,
    ) -> Result<(), SimError> {
        let inline_pfx = self.inline_prefix();
        self.line(&format!(
            "{inline_pfx}Outputs materialize_out_{}(const PipeOut_{}& _po) const noexcept {{",
            isl.id, isl.id
        ));
        self.indent += 1;
        self.line("Outputs _res{};");

        let mut locals: HashMap<FlatSigId, String> = HashMap::new();
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            locals.insert(oreg, format!("_po.o{slot}"));
        }
        let mut written = Vec::new();
        for &cnode in &dom.domain_output_comb_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        for sig in written {
            let fs = self.flat.signal(sig);
            if fs.kind == SignalKind::PortOutput {
                dst_map.insert(sig, format!("_res.{}", cpp_ident(&fs.name)));
            } else {
                let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
                locals.insert(sig, vname.clone());
                dst_map.insert(sig, vname);
            }
        }
        for &cnode in &dom.domain_output_comb_nodes {
            let scope = ReadScope::PureLocal { locals: &locals };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
        }
        self.line("return _res;");
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_batch_out_stores(
        &mut self,
        dom_outputs: &[String],
        soa: bool,
        idx_expr: &str,
        src_struct: Option<&str>,
    ) {
        for pname in dom_outputs {
            let rhs = match src_struct {
                Some(s) => format!("{s}.{pname}"),
                None => pname.clone(),
            };
            if soa {
                self.line(&format!("out_{pname}[{idx_expr}] = {rhs};"));
            } else {
                self.line(&format!("out[{idx_expr}].{pname} = {rhs};"));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_open_loop_batch_body(
        &mut self,
        isl: &PipelineIsland,
        dom: &ClockDomainAnalysis,
        depth: usize,
        cname: &str,
        soa: bool,
        domain_isolated: bool,
        allow_mt_guard: Option<&str>,
    ) -> Result<(), SimError> {
        let id = isl.id;
        let dom_inputs: Vec<String> = if domain_isolated {
            isl.input_signals
                .iter()
                .map(|&s| cpp_ident(&self.flat.signal(s).name))
                .collect()
        } else {
            self.data_inputs
                .iter()
                .map(|p| cpp_ident(&p.name))
                .collect()
        };
        let dom_outputs: Vec<String> = if domain_isolated {
            dom.domain_output_ports
                .iter()
                .map(|&s| cpp_ident(&self.flat.signal(s).name))
                .collect()
        } else {
            self.data_outputs
                .iter()
                .map(|p| cpp_ident(&p.name))
                .collect()
        };

        if let Some(gate) = &isl.gate {
            return self.emit_gated_open_loop_batch_body(
                isl,
                gate,
                depth,
                soa,
                &dom_inputs,
                &dom_outputs,
            );
        }

        // Fallback for n < depth: just run scalar ring advance.
        self.line(&format!("if (n < {depth}) {{"));
        self.indent += 1;
        self.line("for (size_t i = 0; i < n; ++i) {");
        self.indent += 1;
        if domain_isolated {
            let eval_args: Vec<String> = isl
                .input_signals
                .iter()
                .map(|&s| format!("in_{}[i]", cpp_ident(&self.flat.signal(s).name)))
                .collect();
            self.line(&format!(
                "pipe_ring_{id}[pipe_head_{id}] = eval_pipe_{id}({});",
                eval_args.join(", ")
            ));
            self.line(&format!(
                "if (++pipe_head_{id} == {depth}) pipe_head_{id} = 0;"
            ));
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(pipe_ring_{id}[pipe_head_{id}]);"
            ));
            self.emit_batch_out_stores(&dom_outputs, soa, "i", Some("_o"));
        } else {
            for pname in &dom_inputs {
                if soa {
                    self.line(&format!("{pname} = in_{pname}[i];"));
                } else {
                    self.line(&format!("{pname} = in[i].{pname};"));
                }
            }
            self.line(&format!("step_{cname}();"));
            self.emit_batch_out_stores(&dom_outputs, soa, "i", None);
        }
        self.indent -= 1;
        self.line("}");
        self.line("return;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Step 1: Drain first `depth - 1` pre-buffered outputs from the ring.
        self.line(&format!(
            "// 1. Drain {} pre-buffered outputs from ring",
            depth - 1
        ));
        self.line(&format!("for (size_t i = 0; i < {}; ++i) {{", depth - 1));
        self.indent += 1;
        self.line(&format!(
            "const size_t idx = (pipe_head_{id} + 1 + i) % {depth};"
        ));
        self.line(&format!(
            "const Outputs _o = materialize_out_{id}(pipe_ring_{id}[idx]);"
        ));
        self.emit_batch_out_stores(&dom_outputs, soa, "i", Some("_o"));
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Step 2: Pure time-parallel vectorizable SIMD map loop!
        // `out[i + (L - 1)] = F(in[i])` for `i = 0 .. n - L` (inclusive).
        self.line(&format!("const size_t main_n = n - {} + 1;", depth));
        let use_mt_phase2 = self.is_mt();
        if use_mt_phase2 {
            self.line("auto _run_range = [&](size_t _lo, size_t _hi) noexcept {");
            self.indent += 1;
        }
        if let Some(ref guard) = isl.invalid_guard {
            let guard_in_w = self.flat.signal(guard.input_sig).width;
            let guard_in_name = cpp_ident(&self.flat.signal(guard.input_sig).name);
            let guard_access = |idx_expr: &str| -> String {
                if soa {
                    format!("in_{guard_in_name}[{idx_expr}]")
                } else {
                    format!("in[{idx_expr}].{guard_in_name}")
                }
            };
            let shared_flat = self.shared.flat;
            let eval_args_at = |idx_expr: &str| -> String {
                isl.input_signals
                    .iter()
                    .map(|&s| {
                        let sname = cpp_ident(&shared_flat.signal(s).name);
                        if soa {
                            format!("in_{sname}[{idx_expr}]")
                        } else {
                            format!("in[{idx_expr}].{sname}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let out_k_idx = format!("i + {} + k", depth - 1);
            let out_i_idx = format!("i + {}", depth - 1);
            self.line(&format!(
                "// 2. Adaptive 8-lane valid-guarded SIMD loop (depth={depth}, Option/Union guard proved!)"
            ));
            self.line(&format!(
                "const Outputs _inv_out = materialize_out_{id}(invalid_pipe_out_{id}());"
            ));
            if use_mt_phase2 {
                self.line("size_t i = _lo;");
                self.line("for (; i + 8 <= _hi; i += 8) {");
            } else {
                self.line("size_t i = 0;");
                self.line("for (; i + 8 <= main_n; i += 8) {");
            }
            self.indent += 1;
            self.line("uint32_t _vmask = 0;");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.line(&format!(
                "_vmask |= uint32_t(neo_sim::slice<{guard_in_w}, {}, 0>({}) != {}ULL) << k;",
                guard.tag_width - 1,
                guard_access("i + k"),
                guard.invalid_tag
            ));
            self.indent -= 1;
            self.line("}");
            self.line("if (_vmask == 0) {");
            self.indent += 1;
            self.line("// All 8 cycles Invalid: skip all stages completely!");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.emit_batch_out_stores(&dom_outputs, soa, &out_k_idx, Some("_inv_out"));
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("} else if (__builtin_popcount(_vmask) <= 2) {");
            self.indent += 1;
            self.line("// Sparse chunk (1-2 valid lanes): evaluate only valid lanes!");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.line("if ((_vmask >> k) & 1U) {");
            self.indent += 1;
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(eval_pipe_{id}_raw({}));",
                eval_args_at("i + k")
            ));
            self.emit_batch_out_stores(&dom_outputs, soa, &out_k_idx, Some("_o"));
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.emit_batch_out_stores(&dom_outputs, soa, &out_k_idx, Some("_inv_out"));
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.line("// Dense chunk (3-8 valid lanes): full 8-wide branchless SIMD!");
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(eval_pipe_{id}_raw({}));",
                eval_args_at("i + k")
            ));
            self.emit_batch_out_stores(&dom_outputs, soa, &out_k_idx, Some("_o"));
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            // Trailing < 8 iterations
            if use_mt_phase2 {
                self.line("for (; i < _hi; ++i) {");
            } else {
                self.line("for (; i < main_n; ++i) {");
            }
            self.indent += 1;
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(eval_pipe_{id}({}));",
                eval_args_at("i")
            ));
            self.emit_batch_out_stores(&dom_outputs, soa, &out_i_idx, Some("_o"));
            self.indent -= 1;
            self.line("}");
        } else {
            self.line(&format!(
                "// 2. Pure time-parallel vectorizable loop (depth={depth}, zero loop-carried deps!)"
            ));
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            if use_mt_phase2 {
                self.line("for (size_t i = _lo; i < _hi; ++i) {");
            } else {
                self.line("for (size_t i = 0; i < main_n; ++i) {");
            }
            self.indent += 1;
            let eval_args: Vec<String> = isl
                .input_signals
                .iter()
                .map(|&s| {
                    let sname = cpp_ident(&self.flat.signal(s).name);
                    if soa {
                        format!("in_{sname}[i]")
                    } else {
                        format!("in[i].{sname}")
                    }
                })
                .collect();
            self.line(&format!(
                "const PipeOut_{id} _po = eval_pipe_{id}({});",
                eval_args.join(", ")
            ));
            self.line(&format!("const Outputs _o = materialize_out_{id}(_po);"));
            self.emit_batch_out_stores(
                &dom_outputs,
                soa,
                &format!("i + {}", depth - 1),
                Some("_o"),
            );
            self.indent -= 1;
            self.line("}");
        }
        if use_mt_phase2 {
            self.indent -= 1;
            self.line("};");
            let guard_prefix = match allow_mt_guard {
                Some(g) => format!("{g} && "),
                None => String::new(),
            };
            self.line(&format!(
                "if ({guard_prefix}mt_threads_ > 1u && main_n >= 4096u) {{"
            ));
            self.indent += 1;
            self.line("const uint32_t _active = static_cast<uint32_t>(std::min<size_t>(mt_threads_, main_n / 1024u));");
            self.line("const size_t _raw_chunk = (main_n + _active - 1u) / _active;");
            self.line("const size_t _chunk = (_raw_chunk + 63u) & ~size_t(63u);");
            self.line("ensure_pool()->run_slots(_active, [&](uint32_t _tid) noexcept {");
            self.indent += 1;
            self.line("const size_t _lo = static_cast<size_t>(_tid) * _chunk;");
            self.line("if (_lo >= main_n) return;");
            self.line("const size_t _hi = std::min(_lo + _chunk, main_n);");
            self.line("_run_range(_lo, _hi);");
            self.indent -= 1;
            self.line("});");
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.line("_run_range(0, main_n);");
            self.indent -= 1;
            self.line("}");
        }
        self.blank();

        // Step 3: Refill ring buffer with the final `depth` pipeline items!
        self.line(&format!(
            "// 3. Refill {depth}-entry ring buffer for seamless continuation"
        ));
        self.line(&format!("for (size_t j = 0; j < {depth}; ++j) {{"));
        self.indent += 1;
        self.line(&format!("const size_t src_i = n - {depth} + j;"));
        let tail_args: Vec<String> = isl
            .input_signals
            .iter()
            .map(|&s| {
                let sname = cpp_ident(&self.flat.signal(s).name);
                if soa {
                    format!("in_{sname}[src_i]")
                } else {
                    format!("in[src_i].{sname}")
                }
            })
            .collect();
        self.line(&format!(
            "pipe_ring_{id}[j] = eval_pipe_{id}({});",
            tail_args.join(", ")
        ));
        self.indent -= 1;
        self.line("}");
        self.line(&format!("pipe_head_{id} = 0;"));
        if !domain_isolated {
            for pname in &dom_inputs {
                if soa {
                    self.line(&format!("{pname} = in_{pname}[n - 1];"));
                } else {
                    self.line(&format!("{pname} = in[n - 1].{pname};"));
                }
            }
            self.emit_call_post_state_comb();
        }
        Ok(())
    }

    /// Batch body for a single-clock stallable pipeline whose inputs and enable are ports.
    /// Only enabled edges feed the pipeline, so each chunk packs their inputs, runs the
    /// kernel over the packed lanes as a pure map, and gives edge `i` the result selected by
    /// the number of enabled edges so far. Lanes before the chunk come from the ring.
    pub(crate) fn emit_gated_open_loop_batch_body(
        &mut self,
        isl: &PipelineIsland,
        gate: &Expr,
        depth: usize,
        soa: bool,
        dom_inputs: &[String],
        dom_outputs: &[String],
    ) -> Result<(), SimError> {
        const CHUNK: usize = 256;
        let id = isl.id;
        let at = |name: &str, idx: &str| {
            if soa {
                format!("in_{name}[{idx}]")
            } else {
                format!("in[{idx}].{name}")
            }
        };
        // The kernel inputs and the gate's logic read only data input ports.
        let lane_reads: HashMap<FlatSigId, String> = self
            .data_inputs
            .iter()
            .map(|p| (p.signal, at(&cpp_ident(&p.name), "_i")))
            .collect();

        if self.is_mt() {
            self.line("if (mt_threads_ > 1u && n >= 4096u) {");
            self.indent += 1;
            self.line("const uint32_t _active = static_cast<uint32_t>(std::min<size_t>(mt_threads_, n / 1024u));");
            self.line("const size_t _raw_chunk = (n + _active - 1u) / _active;");
            self.line("const size_t _chunk = (_raw_chunk + 63u) & ~size_t(63u);");
            self.line(&format!(
                "std::vector<std::vector<PipeOut_{id}>> _chunk_res(_active);"
            ));
            self.line("std::vector<size_t> _chunk_cnt(_active, 0);");

            // Pass 1: pack enabled inputs per 256-entry L1 sub-tile and run eval_pipe in parallel.
            self.line("ensure_pool()->run_slots(_active, [&](uint32_t _tid) noexcept {");
            self.indent += 1;
            self.line("const size_t _lo = static_cast<size_t>(_tid) * _chunk;");
            self.line("if (_lo >= n) return;");
            self.line("const size_t _hi = std::min(_lo + _chunk, n);");
            self.line("auto& _cres = _chunk_res[_tid];");
            self.line("_cres.reserve((_hi - _lo) / 2u + 256u);");
            self.line("for (size_t _base = _lo; _base < _hi; _base += 256u) {");
            self.indent += 1;
            self.line("const size_t _m = std::min<size_t>(256u, _hi - _base);");
            for (k, &s) in isl.input_signals.iter().enumerate() {
                let w = self.flat.signal(s).width;
                self.line(&format!("{} _cin_{k}[256];", cpp_type(w)));
            }
            self.line("size_t _cnt = 0;");
            self.line("for (size_t j = 0; j < _m; ++j) {");
            self.indent += 1;
            self.line("const size_t _i = _base + j;");
            let en = self.emit_gate_lane(isl, gate, &lane_reads)?;
            self.line(&format!("const bool _e = {en};"));
            for (k, &s) in isl.input_signals.iter().enumerate() {
                self.line(&format!("_cin_{k}[_cnt] = {};", lane_reads[&s]));
            }
            self.line("_cnt += _e;");
            self.indent -= 1;
            self.line("}");
            self.line("if (_cnt != 0) {");
            self.indent += 1;
            self.line("const size_t _old = _cres.size();");
            self.line("_cres.resize(_old + _cnt);");
            self.line(&format!(
                "PipeOut_{id}* __restrict__ _dst = _cres.data() + _old;"
            ));
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            let args: Vec<String> = (0..isl.input_signals.len())
                .map(|k| format!("_cin_{k}[j]"))
                .collect();
            self.line(&format!(
                "for (size_t j = 0; j < _cnt; ++j) _dst[j] = eval_pipe_{id}({});",
                args.join(", ")
            ));
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            self.line("_chunk_cnt[_tid] = _cres.size();");
            self.indent -= 1;
            self.line("});");

            // Serial O(active * depth) prefix linking ring & chunk boundaries.
            self.line(&format!("std::array<PipeOut_{id}, {depth}> _init_ring;"));
            self.line(&format!(
                "for (size_t j = 0; j < {depth}; ++j) _init_ring[j] = pipe_ring_{id}[(pipe_head_{id} + j) % {depth}];"
            ));
            self.line("std::vector<size_t> _prefix(_active + 1, 0);");
            self.line("for (uint32_t _t = 0; _t < _active; ++_t) _prefix[_t + 1] = _prefix[_t] + _chunk_cnt[_t];");
            self.line("const size_t _total_cnt = _prefix[_active];");
            self.line(&format!("auto _get_global = [&](size_t _g) noexcept -> PipeOut_{id} {{"));
            self.indent += 1;
            self.line(&format!("if (_g < {depth}u) return _init_ring[_g];"));
            self.line(&format!("const size_t _k = _g - {depth}u;"));
            self.line("for (uint32_t _s = 0; _s < _active; ++_s) {");
            self.indent += 1;
            self.line("if (_k < _prefix[_s + 1]) return _chunk_res[_s][_k - _prefix[_s]];");
            self.indent -= 1;
            self.line("}");
            self.line(&format!("return PipeOut_{id}{{}};"));
            self.indent -= 1;
            self.line("};");
            self.line(&format!(
                "std::vector<std::array<PipeOut_{id}, {depth}>> _chunk_init(_active);"
            ));
            self.line("for (uint32_t _t = 0; _t < _active; ++_t) {");
            self.indent += 1;
            self.line(&format!("for (size_t _u = 0; _u < {depth}u; ++_u) {{"));
            self.indent += 1;
            self.line("_chunk_init[_t][_u] = _get_global(_prefix[_t] + _u);");
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");

            // Pass 2: scatter outputs in parallel.
            self.line("ensure_pool()->run_slots(_active, [&](uint32_t _tid) noexcept {");
            self.indent += 1;
            self.line("const size_t _lo = static_cast<size_t>(_tid) * _chunk;");
            self.line("if (_lo >= n) return;");
            self.line("const size_t _hi = std::min(_lo + _chunk, n);");
            self.line("size_t _c = 0;");
            self.line("for (size_t _i = _lo; _i < _hi; ++_i) {");
            self.indent += 1;
            let en = self.emit_gate_lane(isl, gate, &lane_reads)?;
            self.line(&format!("_c += {en};"));
            self.line(&format!(
                "const PipeOut_{id}& _po = (_c < {depth}u) ? _chunk_init[_tid][_c] : _chunk_res[_tid][_c - {depth}u];"
            ));
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(_po);"
            ));
            self.emit_batch_out_stores(dom_outputs, soa, "_i", Some("_o"));
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("});");

            // Serial finalize: refill ring and last inputs.
            self.line(&format!(
                "for (size_t j = 0; j < {depth}u; ++j) pipe_ring_{id}[j] = _get_global(_total_cnt + j);"
            ));
            self.line(&format!("pipe_head_{id} = 0;"));
            for pname in dom_inputs {
                self.line(&format!("{pname} = {};", at(pname, "n - 1")));
            }
            self.emit_call_post_state_comb();
            self.line("return;");
            self.indent -= 1;
            self.line("}");
        }

        self.line(&format!("constexpr size_t _CH = {CHUNK};"));
        self.line("for (size_t _base = 0; _base < n; _base += _CH) {");
        self.indent += 1;
        self.line("const size_t _m = (n - _base < _CH) ? (n - _base) : _CH;");
        for (k, &s) in isl.input_signals.iter().enumerate() {
            let w = self.flat.signal(s).width;
            self.line(&format!("{} _cin_{k}[_CH];", cpp_type(w)));
        }
        self.line("size_t _cnt = 0;");
        self.line("for (size_t j = 0; j < _m; ++j) {");
        self.indent += 1;
        self.line("const size_t _i = _base + j;");
        let en = self.emit_gate_lane(isl, gate, &lane_reads)?;
        self.line(&format!("const bool _e = {en};"));
        for (k, &s) in isl.input_signals.iter().enumerate() {
            self.line(&format!("_cin_{k}[_cnt] = {};", lane_reads[&s]));
        }
        self.line("_cnt += _e;");
        self.indent -= 1;
        self.line("}");
        // Every slot is written before it is read; skip `PipeOut`'s zero-initialization.
        self.line(&format!(
            "union _ResBuf {{ _ResBuf() {{}} PipeOut_{id} v[_CH + {depth}]; }} _rb;"
        ));
        self.line(&format!("PipeOut_{id}* const _res = _rb.v;"));
        self.line(&format!(
            "for (size_t j = 0; j < {depth}; ++j) _res[j] = pipe_ring_{id}[(pipe_head_{id} + j) % {depth}];"
        ));
        self.line("#if defined(__clang__)");
        self.line("#pragma clang loop vectorize(enable) interleave(enable)");
        self.line("#elif defined(__GNUC__)");
        self.line("#pragma GCC ivdep");
        self.line("#endif");
        let args: Vec<String> = (0..isl.input_signals.len())
            .map(|k| format!("_cin_{k}[j]"))
            .collect();
        self.line(&format!(
            "for (size_t j = 0; j < _cnt; ++j) _res[{depth} + j] = eval_pipe_{id}({});",
            args.join(", ")
        ));
        self.line("size_t _c = 0;");
        self.line("for (size_t j = 0; j < _m; ++j) {");
        self.indent += 1;
        // Re-evaluating the enable beats storing it: the lane loop stays store-free.
        self.line("const size_t _i = _base + j;");
        let en = self.emit_gate_lane(isl, gate, &lane_reads)?;
        self.line(&format!("_c += {en};"));
        self.line(&format!(
            "const Outputs _o = materialize_out_{id}(_res[_c]);"
        ));
        self.emit_batch_out_stores(dom_outputs, soa, "_base + j", Some("_o"));
        self.indent -= 1;
        self.line("}");
        self.line(&format!(
            "for (size_t j = 0; j < {depth}; ++j) pipe_ring_{id}[j] = _res[_cnt + j];"
        ));
        self.line(&format!("pipe_head_{id} = 0;"));
        self.indent -= 1;
        self.line("}");
        self.line("if (n == 0) return;");
        for pname in dom_inputs {
            self.line(&format!("{pname} = {};", at(pname, "n - 1")));
        }
        self.emit_call_post_state_comb();
        Ok(())
    }

    /// Evaluates a gated island's enable for the lane whose inputs `lane_reads` names,
    /// declaring the gate's wires as lane locals. Returns the C++ condition.
    fn emit_gate_lane(
        &mut self,
        isl: &PipelineIsland,
        gate: &Expr,
        lane_reads: &HashMap<FlatSigId, String>,
    ) -> Result<String, SimError> {
        let mut locals = lane_reads.clone();
        let mut wires = Vec::new();
        for &cnode in &isl.gate_comb_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut wires);
        }
        wires.sort();
        wires.dedup();
        for w in wires {
            let vname = format!("_g_{}", self.sig_names[w.0 as usize]);
            self.line(&format!(
                "{} {vname} = {{}};",
                cpp_type(self.flat.signal(w).width)
            ));
            locals.insert(w, vname);
        }
        for &cnode in &isl.gate_comb_nodes {
            let scope = ReadScope::PureLocal { locals: &locals };
            self.emit_comb_node(cnode, &scope, &locals)?;
        }
        self.emit_cond_bool(gate, &ReadScope::PureLocal { locals: &locals })
    }

    pub(crate) fn emit_scalar_batch_loop(&mut self, cname: &str, soa: bool) {
        self.line("for (size_t i = 0; i < n; ++i) {");
        self.indent += 1;
        for p in self.data_inputs.clone() {
            let name = cpp_ident(&p.name);
            let input = if soa {
                format!("in_{name}[i]")
            } else {
                format!("in[i].{name}")
            };
            self.line(&format!("{name} = {input};"));
        }
        self.line(&format!("step_{cname}();"));
        if !self.flat.assertions.is_empty() {
            self.line("if (neo_assertion_failure) return;");
        }
        for p in self.data_outputs.clone() {
            let name = cpp_ident(&p.name);
            let output = if soa {
                format!("out_{name}[i]")
            } else {
                format!("out[i].{name}")
            };
            self.line(&format!("{output} = {name};"));
        }
        self.indent -= 1;
        self.line("}");
    }

    pub(crate) fn emit_closed_loop_superstep_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        k_min: usize,
        cname: &str,
        soa: bool,
    ) -> Result<(), SimError> {
        // Captured failures must leave all earlier lanes committed, including their rings.
        if self.flat.assertions.iter().any(|a| a.clock == dom.clock) {
            self.line("if (neo_capture_assertions) {");
            self.indent += 1;
            self.emit_scalar_batch_loop(cname, soa);
            self.line("return;");
            self.indent -= 1;
            self.line("}");
        }
        let islands: Vec<&PipelineIsland> = dom.fused_islands.iter().collect();
        self.line("size_t cur = 0;");
        self.line(&format!(
            "// {k_min}-lane multi-island super-step across {} fused island(s)!",
            islands.len()
        ));
        for isl in &islands {
            for (i, &sig) in isl.input_signals.iter().enumerate() {
                let w = self.flat.signal(sig).width;
                self.line(&format!("{} _xbuf_{}_{i}[{k_min}];", cpp_type(w), isl.id));
            }
            self.line(&format!("PipeOut_{} _outbuf_{}[{k_min}];", isl.id, isl.id));
        }

        self.line(&format!("while (cur + {k_min} <= n) {{"));
        self.indent += 1;
        for isl in &islands {
            self.line(&format!(
                "const uint32_t _base_head_{} = pipe_head_{};",
                isl.id, isl.id
            ));
        }

        // Phase 1: run stateful Dynamic logic for `lane = 0 .. k_min - 1`, capturing inputs for all islands.
        self.line(&format!("for (size_t lane = 0; lane < {k_min}; ++lane) {{"));
        self.indent += 1;
        self.line("const size_t idx = cur + lane;");
        for p in self.data_inputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("{pname} = in_{pname}[idx];"));
            } else {
                self.line(&format!("{pname} = in[idx].{pname};"));
            }
        }
        let mut ring_override = HashMap::new();
        for isl in &islands {
            let ring_idx = ring_wrap_expr(isl, "lane");
            ring_override.insert(isl.id, format!("pipe_ring_{}[{ring_idx}]", isl.id));
        }
        let pre_nodes: Vec<CombNode> = dom
            .pre_seq_comb_nodes
            .iter()
            .copied()
            .filter(|n| !self.state_output_comb_set.contains(n))
            .collect();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &pre_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        for sig in written {
            let fs = self.flat.signal(sig);
            let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
            self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
            local_wires.insert(sig, vname.clone());
            dst_map.insert(sig, vname);
        }
        for &cnode in &pre_nodes {
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &ring_override,
            };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
        }
        // Record pipeline inputs for every island for this lane.
        let capture_scope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &ring_override,
        };
        for isl in &islands {
            for (i, &sig) in isl.input_signals.iter().enumerate() {
                let expr = self.read_sig(sig, &capture_scope);
                self.line(&format!("_xbuf_{}_{i}[lane] = {expr};", isl.id));
            }
        }
        let empty_assert_plan = FoldedAssertionPlan::default();
        self.emit_edge_effects(dom, false, &empty_assert_plan, &capture_scope);
        // Snapshot shadow regs and update stateful FSM regs (if any).
        let mut read_overrides = local_wires;
        for &r in &dom.needs_shadow_regs {
            let rname = &self.sig_names[r.0 as usize];
            let old_name = format!("_old_{rname}");
            if let Some(&ua) = self.unpacked_arrays.get(&r) {
                self.line(&format!(
                    "std::array<{}, {}> {old_name} = r_{rname};",
                    cpp_type(ua.elem_w),
                    ua.count
                ));
            } else {
                let w = self.flat.signal(r).width;
                self.line(&format!("{} {old_name} = r_{rname};", cpp_type(w)));
            }
            read_overrides.insert(r, old_name);
        }
        let reg_dsts = self.stateful_reg_member_map(dom);
        let read_scope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &ring_override,
        };
        self.emit_seq_stmts(dom, &dom.stateful_reset_seq_stmts, &read_scope, &reg_dsts, true)?;
        self.emit_seq_stmts(dom, &dom.stateful_unreset_seq_stmts, &read_scope, &reg_dsts, true)?;

        // For `lane < k_min - 1`, post-posedge pipeline outputs for ALL islands are already pre-buffered!
        self.line(&format!("if (lane + 1 < {k_min}) {{"));
        self.indent += 1;
        for isl in &islands {
            let next_idx = format!("static_cast<uint32_t>{}", ring_wrap_expr(isl, "lane + 1"));
            self.line(&format!("pipe_head_{} = {next_idx};", isl.id));
        }
        self.emit_call_post_state_comb();
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("out_{pname}[idx] = {pname};"));
            } else {
                self.line(&format!("out[idx].{pname} = {pname};"));
            }
        }
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Phase 2: Vectorized evaluation of every fused pipeline island across all `k_min` lanes!
        for isl in &islands {
            let id = isl.id;
            let eval_fn = if isl.invalid_guard.is_some() {
                format!("eval_pipe_{id}_raw")
            } else {
                format!("eval_pipe_{id}")
            };
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            self.line(&format!("for (size_t lane = 0; lane < {k_min}; ++lane) {{"));
            self.indent += 1;
            let args: Vec<String> = (0..isl.input_signals.len())
                .map(|i| format!("_xbuf_{id}_{i}[lane]"))
                .collect();
            self.line(&format!(
                "_outbuf_{id}[lane] = {eval_fn}({});",
                args.join(", ")
            ));
            self.indent -= 1;
            self.line("}");
            self.line(&format!("for (size_t lane = 0; lane < {k_min}; ++lane) {{"));
            self.indent += 1;
            let dst_idx = ring_wrap_expr(isl, "lane");
            self.line(&format!("pipe_ring_{id}[{dst_idx}] = _outbuf_{id}[lane];"));
            self.indent -= 1;
            self.line("}");
            let adv_idx = format!(
                "static_cast<uint32_t>{}",
                ring_wrap_expr(isl, &k_min.to_string())
            );
            self.line(&format!("pipe_head_{id} = {adv_idx};"));
        }
        self.emit_call_post_state_comb();
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("out_{pname}[cur + {}] = {pname};", k_min - 1));
            } else {
                self.line(&format!("out[cur + {}].{pname} = {pname};", k_min - 1));
            }
        }
        self.line(&format!("cur += {k_min};"));
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Trailing `< k_min` scalar cycles.
        self.line("while (cur < n) {");
        self.indent += 1;
        for p in self.data_inputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("{pname} = in_{pname}[cur];"));
            } else {
                self.line(&format!("{pname} = in[cur].{pname};"));
            }
        }
        self.line(&format!("step_{cname}();"));
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("out_{pname}[cur] = {pname};"));
            } else {
                self.line(&format!("out[cur].{pname} = {pname};"));
            }
        }
        self.line("++cur;");
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    pub(crate) fn soa_param_list(&self) -> String {
        let mut parts = Vec::new();
        for p in self.data_inputs.clone() {
            let pname = cpp_ident(&p.name);
            parts.push(format!(
                "const {}* __restrict__ in_{pname}",
                cpp_type(p.width)
            ));
        }
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            parts.push(format!("{}* __restrict__ out_{pname}", cpp_type(p.width)));
        }
        parts.push("size_t n".to_string());
        parts.join(", ")
    }

    pub(crate) fn soa_arg_list(&self) -> String {
        let mut parts = Vec::new();
        for p in self.data_inputs.clone() {
            parts.push(format!("in_{}", cpp_ident(&p.name)));
        }
        for p in self.data_outputs.clone() {
            parts.push(format!("out_{}", cpp_ident(&p.name)));
        }
        parts.push("n".to_string());
        parts.join(", ")
    }

    pub(crate) fn has_async_reset(&self, clk: &FlatClock, dom: &ClockDomainAnalysis) -> bool {
        clk.reset_kind == Some(IrResetKind::Async) || !dom.cascaded_async_reset_stmts.is_empty()
    }

    pub(crate) fn all_reg_member_map(&self) -> HashMap<FlatSigId, String> {
        self.analyzed
            .domains
            .iter()
            .flat_map(|d| d.stateful_regs.iter().copied())
            .map(|r| (r, self.reg_lvalue_expr(r)))
            .collect()
    }

    pub(crate) fn stateful_reg_member_map(&self, dom: &ClockDomainAnalysis) -> HashMap<FlatSigId, String> {
        dom.stateful_regs
            .iter()
            .map(|&r| (r, self.reg_lvalue_expr(r)))
            .collect()
    }

    fn packed_part(&self, sig: FlatSigId, index: u32, width: u32, scope: &ReadScope<'_>) -> String {
        if width == 0 {
            return "0".into(); // depth-one memory has no address bits
        }
        let total = self.flat.signal(sig).width;
        let lo = index * width;
        let value = if lo == 0 && width == total {
            self.read_sig(sig, scope)
        } else {
            self.read_sig_for_slice(sig, scope)
        };
        self.emit_slice_expr(&value, true, total, lo + width - 1, lo)
    }

    fn memory_read(&self, i: usize, ram: &FlatMemory, port: u32, scope: &ReadScope<'_>) -> String {
        let addr_w = ram.address_width();
        let addr = self.packed_part(ram.raddr, port, addr_w, scope);
        if self.is_gpu() {
            let addr_arg = if addr_w == 0 { "0u".to_string() } else { addr };
            if ram_addr_in_bounds(ram) {
                format!("_tile->ram_{i}.words_read({addr_arg}, _lane)")
            } else {
                let zero = cpp_type(ram.width);
                format!(
                    "({addr_arg} < {}ULL ? _tile->ram_{i}.words_read({addr_arg}, _lane) : {zero}{{}})",
                    ram.depth
                )
            }
        } else {
            let words = self.ram_words_expr(i);
            if ram_addr_in_bounds(ram) {
                format!("{words}[{addr}]")
            } else {
                let zero = cpp_type(ram.width);
                format!("({addr} < {}ULL ? {words}[{addr}] : {zero}{{}})", ram.depth)
            }
        }
    }

    pub(crate) fn emit_guarded_mem_phase(
        &mut self,
        enable: Option<FlatSigId>,
        scope: &ReadScope<'_>,
        emit: impl FnOnce(&mut Self),
    ) {
        if let Some(en) = enable {
            let en = self.read_sig(en, scope);
            self.line(&format!("if ({en}) {{"));
            self.indent += 1;
            emit(self);
            self.indent -= 1;
            self.line("}");
        } else {
            emit(self);
        }
    }

    pub(crate) fn emit_memory_edge_for_clock(
        &mut self,
        i: usize,
        ram: &FlatMemory,
        clk_id: crate::flatten::ClockId,
        scope: &ReadScope<'_>,
    ) {
        if !ram.is_dual_clock() {
            self.emit_memory_edge(i, ram, scope);
            return;
        }
        if ram.synchronous && ram.read_clock == clk_id {
            self.emit_guarded_mem_phase(ram.read_enable, scope, |this| {
                this.emit_memory_read_updates(i, ram, scope);
            });
        }
        if ram.clock == clk_id {
            self.emit_guarded_mem_phase(ram.enable, scope, |this| {
                this.emit_memory_write_updates(i, ram, scope);
            });
        }
    }

    pub(crate) fn emit_memory_edge(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        // On a gated clock, the RAM updates (and its synchronous reads sample) only on
        // enabled edges.
        self.emit_guarded_mem_phase(ram.enable, scope, |this| {
            this.emit_memory_edge_updates(i, ram, scope);
        });
    }

    pub(crate) fn emit_memory_edge_updates(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        self.emit_memory_read_updates(i, ram, scope);
        self.emit_memory_write_updates(i, ram, scope);
    }

    fn emit_memory_read_updates(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        if ram.synchronous {
            for port in 0..ram.reads {
                let word = self.memory_read(i, ram, port, scope);
                if self.is_gpu() {
                    self.line(&format!("_tile->ram_{i}.q_at({port}, _lane) = {word};"));
                } else {
                    let qdst = self.ram_q_write_expr(i, port);
                    self.line(&format!("{qdst} = {word};"));
                }
            }
        }
    }

    fn emit_memory_write_updates(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        // Later ports overwrite only the bytes they enable.
        let bytes = ram.width / 8;
        let in_bounds = ram_addr_in_bounds(ram);
        for port in 0..ram.writes {
            let addr = self.packed_part(ram.waddr, port, ram.address_width(), scope);
            if bytes > 0 && bytes <= 64 {
                let port_wmask = self.packed_part(ram.wmask, port, bytes, scope);
                let all_ones: u64 = if bytes == 64 {
                    u64::MAX
                } else {
                    (1u64 << bytes) - 1
                };
                self.line(&format!("if (auto neo_wm = {port_wmask}; neo_wm != 0) {{"));
                self.indent += 1;
                if self.is_gpu() {
                    if in_bounds {
                        self.line(&format!("const size_t neo_addr = {addr};"));
                        self.line(&format!(
                            "auto&& neo_word = _tile->ram_{i}.words_at(neo_addr, _lane);"
                        ));
                    } else {
                        self.line(&format!(
                            "if (const size_t neo_addr = {addr}; neo_addr < {}ULL) {{",
                            ram.depth
                        ));
                        self.indent += 1;
                        self.line(&format!(
                            "auto&& neo_word = _tile->ram_{i}.words_at(neo_addr, _lane);"
                        ));
                    }
                    let full_data = self.packed_part(ram.wdata, port, ram.width, scope);
                    self.line(&format!(
                        "if (neo_wm == {all_ones}ULL) {{ neo_word = {full_data}; }} else {{"
                    ));
                    self.indent += 1;
                    if ram.width == bytes * 8 {
                        self.line(&format!(
                            "neo_sim::write_masked_bytes<{}>(neo_word, {full_data}, static_cast<uint64_t>(neo_wm));",
                            ram.width
                        ));
                    } else if ram.width > 64 {
                        self.line(&format!(
                            "auto neo_tmp = _tile->ram_{i}.words_read(neo_addr, _lane);"
                        ));
                        for lane in 0..bytes {
                            let index = port * bytes + lane;
                            let data = self.packed_part(ram.wdata, index, 8, scope);
                            self.line(&format!(
                                "if ((neo_wm >> {lane}) & 1ULL) neo_sim::set_slice_in_place<{}, {}, 8>(neo_tmp, {data});",
                                ram.width,
                                lane * 8
                            ));
                        }
                        self.line(&format!(
                            "_tile->ram_{i}.words_at(neo_addr, _lane) = neo_tmp;"
                        ));
                    } else {
                        for lane in 0..bytes {
                            let index = port * bytes + lane;
                            let data = self.packed_part(ram.wdata, index, 8, scope);
                            self.line(&format!(
                                "if ((neo_wm >> {lane}) & 1ULL) neo_sim::set_slice_in_place<{}, {}, 8>(neo_word, {data});",
                                ram.width,
                                lane * 8
                            ));
                        }
                    }
                } else {
                    let words = self.ram_words_expr(i);
                    if in_bounds {
                        self.line(&format!("auto& neo_word = {words}[{addr}];"));
                    } else {
                        self.line(&format!(
                            "if (auto neo_addr = {addr}; neo_addr < {}ULL) {{",
                            ram.depth
                        ));
                        self.indent += 1;
                        self.line(&format!("auto& neo_word = {words}[neo_addr];"));
                    }
                    let full_data = self.packed_part(ram.wdata, port, ram.width, scope);
                    self.line(&format!(
                        "if (neo_wm == {all_ones}ULL) {{ neo_word = {full_data}; }} else {{"
                    ));
                    self.indent += 1;
                    if ram.width == bytes * 8 {
                        self.line(&format!(
                            "neo_sim::write_masked_bytes<{}>(neo_word, {full_data}, static_cast<uint64_t>(neo_wm));",
                            ram.width
                        ));
                    } else {
                        for lane in 0..bytes {
                            let index = port * bytes + lane;
                            let data = self.packed_part(ram.wdata, index, 8, scope);
                            self.line(&format!(
                                "if ((neo_wm >> {lane}) & 1ULL) neo_sim::set_slice_in_place<{}, {}, 8>(neo_word, {data});",
                                ram.width,
                                lane * 8
                            ));
                        }
                    }
                }
                self.indent -= 1;
                self.line("}");
                if !in_bounds {
                    self.indent -= 1;
                    self.line("}");
                }
                self.indent -= 1;
                self.line("}");
            } else if self.is_gpu() {
                if ram.width > 64 {
                    self.line(&format!(
                        "if (const size_t neo_addr = {addr}; neo_addr < {}ULL) {{",
                        ram.depth
                    ));
                    self.indent += 1;
                    self.line(&format!(
                        "auto neo_tmp = _tile->ram_{i}.words_read(neo_addr, _lane);"
                    ));
                    self.line("bool neo_dirty = false;");
                    for lane in 0..bytes {
                        let index = port * bytes + lane;
                        let en = self.packed_part(ram.wmask, index, 1, scope);
                        let data = self.packed_part(ram.wdata, index, 8, scope);
                        self.line(&format!(
                            "if ({en}) {{ neo_sim::set_slice_in_place<{}, {}, 8>(neo_tmp, {data}); neo_dirty = true; }}",
                            ram.width,
                            lane * 8
                        ));
                    }
                    self.line(&format!(
                        "if (neo_dirty) _tile->ram_{i}.words_at(neo_addr, _lane) = neo_tmp;"
                    ));
                    self.indent -= 1;
                    self.line("}");
                } else {
                    self.line(&format!(
                        "if (auto neo_addr = {addr}; neo_addr < {}ULL) {{",
                        ram.depth
                    ));
                    self.line(&format!(
                        "  auto&& neo_word = _tile->ram_{i}.words_at(neo_addr, _lane);"
                    ));
                    for lane in 0..bytes {
                        let index = port * bytes + lane;
                        let en = self.packed_part(ram.wmask, index, 1, scope);
                        let data = self.packed_part(ram.wdata, index, 8, scope);
                        self.line(&format!(
                            "  if ({en}) neo_sim::set_slice_in_place<{}, {}, 8>(neo_word, {data});",
                            ram.width,
                            lane * 8
                        ));
                    }
                    self.line("}");
                }
            } else {
                let words = self.ram_words_expr(i);
                self.line(&format!(
                    "if (auto neo_addr = {addr}; neo_addr < {}ULL) {{",
                    ram.depth
                ));
                self.line(&format!("  auto& neo_word = {words}[neo_addr];"));
                for lane in 0..bytes {
                    let index = port * bytes + lane;
                    let en = self.packed_part(ram.wmask, index, 1, scope);
                    let data = self.packed_part(ram.wdata, index, 8, scope);
                    self.line(&format!(
                        "  if ({en}) neo_sim::set_slice_in_place<{}, {}, 8>(neo_word, {data});",
                        ram.width,
                        lane * 8
                    ));
                }
                self.line("}");
            }
        }
    }

    pub(crate) fn emit_comb_node(
        &mut self,
        node: CombNode,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        match node {
            CombNode::MemoryRead { memory, port } => {
                let ram = &self.flat.memories[memory];
                let dst = &dst_map[&ram.rdata];
                let word = if ram.synchronous {
                    if self.is_gpu() {
                        format!("_tile->ram_{memory}.q_read({port}, _lane)")
                    } else {
                        self.ram_q_read_expr(memory, port)
                    }
                } else {
                    self.memory_read(memory, ram, port, read_scope)
                };
                let width = ram.width;
                if ram.reads == 1 && port == 0 {
                    let val = mask_expr(&word, width, width);
                    self.line(&format!("{dst} = {val};"));
                } else {
                    self.line(&format!(
                        "neo_sim::set_slice_in_place<{}, {}, {width}>({dst}, {word});",
                        width * ram.reads,
                        port * width
                    ));
                }
                Ok(())
            }
            CombNode::Assign(ai) => {
                let a = &self.flat.assigns[ai];
                self.emit_assign(&a.lhs, &a.rhs, read_scope, dst_map)
            }
            CombNode::CombBlock(bi) => {
                if let Some(&(inst_id, kind)) = self.flat.submodule_eval_blocks.get(&bi) {
                    self.emit_submodule_eval_call(inst_id, kind, read_scope, dst_map)
                } else {
                    let cb = &self.flat.comb_blocks[bi];
                    self.emit_stmts(&cb.stmts, read_scope, dst_map)
                }
            }
        }
    }

    pub(crate) fn emit_submodule_eval_call(
        &mut self,
        inst_id: usize,
        kind: crate::submod::SubmoduleEvalKind,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let inst = &self.flat.submodule_insts[inst_id];
        let tpl = &self.flat.submodules[inst.template_id];
        let (in_sigs, out_ports, out_sigs, fn_name) = match kind {
            crate::submod::SubmoduleEvalKind::StateOut => (
                [].as_slice(),
                &tpl.state_out_ports,
                &inst.state_out_sigs,
                "eval_state_out",
            ),
            crate::submod::SubmoduleEvalKind::CombOut => (
                inst.comb_out_input_sigs.as_slice(),
                &tpl.comb_out_ports,
                &inst.comb_out_sigs,
                "eval_comb_out",
            ),
        };

        let mut args = Vec::with_capacity(in_sigs.len() + out_sigs.len());
        for &isig in in_sigs {
            args.push(self.read_sig(isig, read_scope));
        }

        let mut temp_decls: Vec<String> = Vec::new();
        let mut copy_backs: Vec<(String, String)> = Vec::new();
        for (k, (osig_opt, port)) in out_sigs.iter().zip(out_ports.iter()).enumerate() {
            if let Some(osig) = *osig_opt
                && let Some(dst) = dst_map.get(&osig)
            {
                if dst.contains(".at(_lane)") {
                    let tmp = format!("_sub_o{k}");
                    let ty = cpp_type(port.width);
                    temp_decls.push(format!("{ty} {tmp}{{}};"));
                    copy_backs.push((dst.clone(), tmp.clone()));
                    args.push(tmp);
                } else {
                    args.push(dst.clone());
                }
            } else {
                let tmp = format!("_sub_o{k}");
                let ty = cpp_type(port.width);
                temp_decls.push(format!("{ty} {tmp}{{}};"));
                args.push(tmp);
            }
        }

        let has_temps = !temp_decls.is_empty();
        if has_temps {
            self.line("{");
            self.indent += 1;
            for d in temp_decls {
                self.line(&d);
            }
        }

        let arg_str = args.join(", ");
        if !tpl.has_clock {
            self.line(&format!("{}::{fn_name}({arg_str});", tpl.cpp_name));
        } else if self.is_gpu() {
            self.line(&format!(
                "{}(&_tile->sub_{}_[{}], _lane).{fn_name}({arg_str});",
                tpl.cpp_name, tpl.id, inst.inst_idx
            ));
        } else {
            self.line(&format!(
                "sub_{}_[{}].{fn_name}({arg_str});",
                tpl.id, inst.inst_idx
            ));
        }

        for (dst, tmp) in copy_backs {
            self.line(&format!("{dst} = {tmp};"));
        }
        if has_temps {
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    pub(crate) fn emit_submodule_async_resets(&mut self, clk_id: ClockId) {
        for inst in &self.flat.submodule_insts {
            if inst.clock != Some(clk_id) {
                continue;
            }
            let tpl = &self.flat.submodules[inst.template_id];
            if !tpl.has_async_reset {
                continue;
            }
            if self.is_gpu() {
                self.line(&format!(
                    "{}(&_tile->sub_{}_[{}], _lane).apply_async_reset();",
                    tpl.cpp_name, tpl.id, inst.inst_idx
                ));
            } else {
                self.line(&format!(
                    "sub_{}_[{}].apply_async_reset();",
                    tpl.id, inst.inst_idx
                ));
            }
        }
    }

    pub(crate) fn emit_submodule_edges_for_clock(
        &mut self,
        clk_id: ClockId,
        reset_active: bool,
        scope: &ReadScope<'_>,
    ) -> Result<(), SimError> {
        for inst in &self.flat.submodule_insts {
            if inst.clock != Some(clk_id) {
                continue;
            }
            let tpl = &self.flat.submodules[inst.template_id];
            let args: Vec<String> = inst
                .edge_input_sigs
                .iter()
                .map(|&s| self.read_sig(s, scope))
                .collect();
            let arg_str = args.join(", ");

            let call_method = |this: &mut Self, pfx: &str, mname: &str| {
                this.line(&format!("{pfx}.{mname}({arg_str});"));
            };

            let has_asserts = !tpl.flat.assertions.is_empty();
            if has_asserts {
                self.line("{");
                self.indent += 1;
                if self.is_gpu() {
                    self.line(&format!(
                        "{} _sub(&_tile->sub_{}_[{}], _lane);",
                        tpl.cpp_name, tpl.id, inst.inst_idx
                    ));
                } else {
                    self.line(&format!(
                        "auto& _sub = sub_{}_[{}];",
                        tpl.id, inst.inst_idx
                    ));
                    self.line("_sub.neo_capture_assertions = neo_capture_assertions;");
                }
                if !tpl.has_reset {
                    call_method(self, "_sub", "step_steady");
                } else if inst.reset_matches_parent_primary {
                    let mname = if reset_active {
                        "step_reset"
                    } else {
                        "step_steady"
                    };
                    call_method(self, "_sub", mname);
                } else if let Some(rsig) = inst.reset_sig {
                    let re = self.read_sig(rsig, scope);
                    let cond = if tpl.reset_active_low {
                        format!("({re} == 0)")
                    } else {
                        format!("({re} != 0)")
                    };
                    self.line(&format!(
                        "if ({cond}) {{ _sub.step_reset({arg_str}); }} else {{ _sub.step_steady({arg_str}); }}"
                    ));
                }
                if self.is_gpu() {
                    let aid = self.next_assert_id;
                    self.next_assert_id += 1;
                    self.line("if (__builtin_expect(_sub.neo_assert_failed != 0u, 0)) {");
                    self.indent += 1;
                    self.line("neo_assert_failed = 1u;");
                    self.line(&format!("neo_assert_id = {aid}u + _sub.neo_assert_id;"));
                    if let Some(label) = self.assert_exit_label.clone() {
                        self.line(&format!("goto {label};"));
                        self.assert_exit_used = true;
                    } else {
                        self.line("return;");
                    }
                    self.indent -= 1;
                    self.line("}");
                } else {
                    self.line("if (__builtin_expect(_sub.neo_assertion_failure != nullptr, 0)) {");
                    self.indent += 1;
                    self.line("neo_assertion_failure = _sub.neo_assertion_failure;");
                    if let Some(label) = self.assert_exit_label.clone() {
                        self.line(&format!("if (neo_capture_assertions) goto {label};"));
                        self.assert_exit_used = true;
                    } else if self.assert_return_bool {
                        self.line("if (neo_capture_assertions) return true;");
                    } else {
                        self.line("if (neo_capture_assertions) return;");
                    }
                    self.indent -= 1;
                    self.line("}");
                }
                self.indent -= 1;
                self.line("}");
            } else {
                let pfx = if self.is_gpu() {
                    format!(
                        "{}(&_tile->sub_{}_[{}], _lane)",
                        tpl.cpp_name, tpl.id, inst.inst_idx
                    )
                } else {
                    format!("sub_{}_[{}]", tpl.id, inst.inst_idx)
                };
                if !tpl.has_reset {
                    self.line(&format!("{pfx}.step_steady({arg_str});"));
                } else if inst.reset_matches_parent_primary {
                    let mname = if reset_active {
                        "step_reset"
                    } else {
                        "step_steady"
                    };
                    self.line(&format!("{pfx}.{mname}({arg_str});"));
                } else if let Some(rsig) = inst.reset_sig {
                    let re = self.read_sig(rsig, scope);
                    let cond = if tpl.reset_active_low {
                        format!("({re} == 0)")
                    } else {
                        format!("({re} != 0)")
                    };
                    self.line(&format!(
                        "if ({cond}) {{ {pfx}.step_reset({arg_str}); }} else {{ {pfx}.step_steady({arg_str}); }}"
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn emit_comb_node_with_sinks(
        &mut self,
        node: CombNode,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        sinks: &CaseSinkPlan,
    ) -> Result<(), SimError> {
        if let CombNode::CombBlock(bi) = node {
            let cb = &self.flat.comb_blocks[bi];
            if cb.stmts.len() == 1
                && let Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } = &cb.stmts[0]
                && scrutinee.width() <= 64
                && (0..=items.len()).any(|arm| sinks.arm_prefix_nodes.contains_key(&(node, arm)))
            {
                let sc = self.emit_expr(scrutinee, read_scope)?;
                self.line(&format!("switch ({sc}) {{"));
                self.indent += 1;
                for (arm_idx, item) in items.iter().enumerate() {
                    for pat in &item.patterns {
                        let v = pat.as_u64().unwrap_or(0);
                        self.line(&format!("case {v}ULL:"));
                    }
                    self.line("{");
                    self.indent += 1;
                    if let Some(prefix) = sinks.arm_prefix_nodes.get(&(node, arm_idx)) {
                        for &pn in prefix {
                            self.emit_comb_node_with_sinks(pn, read_scope, dst_map, sinks)?;
                        }
                    }
                    self.emit_stmts(&item.stmts, read_scope, dst_map)?;
                    self.line("break;");
                    self.indent -= 1;
                    self.line("}");
                }
                if !default.is_empty() {
                    self.line("default: {");
                    self.indent += 1;
                    if let Some(prefix) = sinks.arm_prefix_nodes.get(&(node, items.len())) {
                        for &pn in prefix {
                            self.emit_comb_node_with_sinks(pn, read_scope, dst_map, sinks)?;
                        }
                    }
                    self.emit_stmts(default, read_scope, dst_map)?;
                    self.line("break;");
                    self.indent -= 1;
                    self.line("}");
                }
                self.indent -= 1;
                self.line("}");
                return Ok(());
            }
        }
        self.emit_comb_node(node, read_scope, dst_map)
    }

    pub(crate) fn fresh_tmp(&mut self, prefix: &str) -> String {
        let id = self.tmp_id;
        self.tmp_id += 1;
        format!("_{prefix}{id}")
    }

    pub(crate) fn emit_seq_stmts(
        &mut self,
        dom: &ClockDomainAnalysis,
        stmts: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        allow_wire_expansion: bool,
    ) -> Result<(), SimError> {
        if stmts.is_empty() {
            return Ok(());
        }
        let (wire_defs, in_scope_wires) = if allow_wire_expansion {
            let shadow_set: HashSet<FlatSigId> = dom.needs_shadow_regs.iter().copied().collect();
            let unshadowed_written: HashSet<FlatSigId> = dom
                .stateful_regs
                .iter()
                .copied()
                .filter(|r| !shadow_set.contains(r))
                .collect();
            let mut available_wires = self.cached_state_wire_set.clone();
            let mut available_outputs = self.cached_state_output_set.clone();
            if let ReadScope::Member { overrides, .. } = read_scope {
                for &sig in overrides.keys() {
                    match self.flat.signal(sig).kind {
                        SignalKind::Wire => {
                            available_wires.insert(sig);
                        }
                        SignalKind::PortOutput => {
                            available_outputs.insert(sig);
                        }
                        SignalKind::PortInput | SignalKind::Reg => {}
                    }
                }
            }
            let defs = self.wire_def_index.filter_safe(
                self.flat,
                &unshadowed_written,
                &available_wires,
                &available_outputs,
            );
            (defs, available_wires)
        } else {
            (WireDefs::default(), HashSet::new())
        };
        let optimized = optimize_seq_stmts(stmts, &wire_defs, self.flat);
        let empty_regs = HashSet::new();
        let mut tracker = SeqMutTracker::new(&empty_regs, &empty_regs);
        self.emit_stmts_with_seq_opt(
            &optimized,
            &wire_defs,
            read_scope,
            dst_map,
            &in_scope_wires,
            &mut tracker,
        )
    }

    pub(crate) fn try_emit_decoded_slice_writes(
        &mut self,
        stmts: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<Option<usize>, SimError> {
        if let Some((consumed, sig, base_lo, stride, elem_w, count, idx_expr, rhs_expr)) =
            match_decoded_slice_writes(stmts)
        {
            let dst_w = self.flat.signal(sig).width;
            if dst_w > 0
                && base_lo + (count - 1) * stride + elem_w <= dst_w
                && idx_expr.width() <= 64
                && let Some(dst) = dst_map.get(&sig)
            {
                let idx_s = self.emit_expr(idx_expr, read_scope)?;
                let rhs_s = self.emit_expr(rhs_expr, read_scope)?;
                let ep2 = idx_expr.width() < 32 && count == (1u32 << idx_expr.width());
                let ep2_s = if ep2 { ", true" } else { "" };
                if let Some(&ua) = self.unpacked_arrays.get(&sig) {
                    self.line(&format!(
                        "neo_sim::set_array_strided<{}, {base_lo}, {stride}, {elem_w}, {count}{ep2_s}>({dst}, static_cast<uint64_t>({idx_s}), {rhs_s});",
                        ua.elem_w
                    ));
                } else {
                    self.line(&format!(
                        "neo_sim::set_slice_strided<{dst_w}, {base_lo}, {stride}, {elem_w}, {count}{ep2_s}>({dst}, static_cast<uint64_t>({idx_s}), {rhs_s});"
                    ));
                }
                return Ok(Some(consumed));
            }
        }
        Ok(None)
    }

    pub(crate) fn emit_stmts_with_seq_opt(
        &mut self,
        stmts: &[Stmt],
        wire_defs: &WireDefs<'_>,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        in_scope_wires: &HashSet<FlatSigId>,
        tracker: &mut SeqMutTracker<'_>,
    ) -> Result<(), SimError> {
        self.emit_stmts_with_seq_opt_scoped(
            stmts,
            wire_defs,
            read_scope,
            dst_map,
            SigSetRef(&[in_scope_wires]),
            tracker,
        )
    }

    pub(crate) fn emit_stmts_with_seq_opt_scoped(
        &mut self,
        stmts: &[Stmt],
        wire_defs: &WireDefs<'_>,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        in_scope_wires: SigSetRef<'_>,
        tracker: &mut SeqMutTracker<'_>,
    ) -> Result<(), SimError> {
        let mut idx = 0usize;
        while idx < stmts.len() {
            if let Some(consumed) =
                self.try_emit_decoded_slice_writes(&stmts[idx..], read_scope, dst_map)?
            {
                tracker.record_stmt(&stmts[idx]);
                idx += consumed;
                continue;
            }
            if let Some((consumed, action)) = match_indexed_seq_run_scoped(
                &stmts[idx..],
                wire_defs,
                &self.guaranteed_onehot,
                self.flat,
                in_scope_wires,
            ) && action_safe_at_pos(&stmts[idx..idx + consumed], &action, tracker, self.flat)
                && self.can_emit_indexed_action(&action, dst_map)
            {
                self.emit_indexed_action(&action, read_scope, dst_map, &[])?;
                tracker.record_action(&action);
                idx += consumed;
                continue;
            }
            let stmt = &stmts[idx];
            idx += 1;
            match stmt {
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    let c_bool = self.emit_cond_bool(cond, read_scope)?;
                    self.line(&format!("if ({c_bool}) {{"));
                    self.indent += 1;
                    if else_stmts.is_empty() {
                        self.emit_stmts_with_seq_opt_scoped(
                            then_stmts,
                            wire_defs,
                            read_scope,
                            dst_map,
                            in_scope_wires,
                            tracker,
                        )?;
                        self.indent -= 1;
                        self.line("}");
                    } else {
                        let cp = tracker.checkpoint();
                        self.emit_stmts_with_seq_opt_scoped(
                            then_stmts,
                            wire_defs,
                            read_scope,
                            dst_map,
                            in_scope_wires,
                            tracker,
                        )?;
                        let then_delta = tracker.rollback_delta(cp);
                        self.indent -= 1;
                        self.line("} else {");
                        self.indent += 1;
                        self.emit_stmts_with_seq_opt_scoped(
                            else_stmts,
                            wire_defs,
                            read_scope,
                            dst_map,
                            in_scope_wires,
                            tracker,
                        )?;
                        tracker.reapply(&then_delta);
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } if scrutinee.width() <= 64 => {
                    let sc = self.emit_expr(scrutinee, read_scope)?;
                    if self.try_emit_1bit_case_ternary(
                        scrutinee.width(),
                        &sc,
                        items,
                        default,
                        read_scope,
                        dst_map,
                    )? {
                        tracker.record_stmt(stmt);
                        continue;
                    }
                    self.line(&format!("switch ({sc}) {{"));
                    self.indent += 1;
                    let mut arm_added = Vec::new();
                    for item in items {
                        for pat in &item.patterns {
                            let v = pat.as_u64().unwrap_or(0);
                            self.line(&format!("case {v}ULL:"));
                        }
                        self.line("{");
                        self.indent += 1;
                        let acp = tracker.checkpoint();
                        self.emit_stmts_with_seq_opt_scoped(
                            &item.stmts,
                            wire_defs,
                            read_scope,
                            dst_map,
                            in_scope_wires,
                            tracker,
                        )?;
                        arm_added.extend(tracker.rollback_delta(acp));
                        self.line("break;");
                        self.indent -= 1;
                        self.line("}");
                    }
                    if !default.is_empty() {
                        self.line("default: {");
                        self.indent += 1;
                        self.emit_stmts_with_seq_opt_scoped(
                            default,
                            wire_defs,
                            read_scope,
                            dst_map,
                            in_scope_wires,
                            tracker,
                        )?;
                        self.line("break;");
                        self.indent -= 1;
                        self.line("}");
                    }
                    tracker.reapply(&arm_added);
                    self.indent -= 1;
                    self.line("}");
                }
                _ => {
                    self.emit_stmts(std::slice::from_ref(stmt), read_scope, dst_map)?;
                    tracker.record_stmt(stmt);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn can_emit_indexed_action(
        &self,
        action: &IndexedAction,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> bool {
        self.can_emit_indexed_action_with_dsts(action, &|s| dst_map.contains_key(&s))
    }

    pub(crate) fn can_emit_indexed_action_with_dsts(
        &self,
        action: &IndexedAction,
        has_dst: &dyn Fn(FlatSigId) -> bool,
    ) -> bool {
        let mut ws = HashSet::new();
        collect_action_written_sigs(action, &mut ws);
        if !ws.iter().all(|&s| has_dst(s)) {
            return false;
        }
        match action {
            IndexedAction::BitmaskConstUpdate { sig, count, .. } => {
                *count <= 64
                    && !self.unpacked_arrays.contains_key(sig)
                    && self.flat.signal(*sig).width <= 128
            }
            IndexedAction::OneHotBitAssign { sig, count, .. } => {
                !self.unpacked_arrays.contains_key(sig)
                    && *count <= 64
                    && self.flat.signal(*sig).width <= 128
            }
            IndexedAction::MaskedWrite { count, write } => {
                *count <= 64 && write.elem_w <= 1024
            }
            IndexedAction::MultiPortOneHotWrite {
                elem_w,
                count,
                matrix,
                select,
                ..
            } => {
                !matrix.ports.is_empty()
                    && matrix.ports.len() <= 16
                    && *count >= 2
                    && *elem_w <= 1024
                    && select.elem_w == *elem_w
            }
            IndexedAction::Guarded {
                count,
                guard,
                then_actions,
                else_actions,
                ..
            } => {
                let guard_ok = match guard {
                    IndexedGuard::SingleIndex { .. } => true,
                    IndexedGuard::OneHotMask { .. }
                    | IndexedGuard::BitmaskScan { .. }
                    | IndexedGuard::OrMask { .. } => *count <= 64,
                };
                guard_ok
                    && then_actions
                        .iter()
                        .all(|ta| self.can_emit_indexed_action_with_dsts(ta, has_dst))
                    && else_actions
                        .iter()
                        .all(|ea| self.can_emit_indexed_action_with_dsts(ea, has_dst))
            }
        }
    }

    fn emit_indexed_expr(
        &self,
        expr: &IndexedExpr,
        idx_var: &str,
        count: u32,
        read_scope: &ReadScope<'_>,
    ) -> Result<String, SimError> {
        match expr {
            IndexedExpr::Invariant(e) => self.emit_expr(e, read_scope),
            IndexedExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride,
                elem_w,
            } => {
                let base_s = self.read_sig(*sig, read_scope);
                if let Some(&ua) = self.unpacked_arrays.get(sig) {
                    Ok(format!(
                        "neo_sim::select_array<{}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})",
                        ua.elem_w
                    ))
                } else {
                    Ok(format!(
                        "neo_sim::select_strided<{base_w}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})"
                    ))
                }
            }
            IndexedExpr::Unary { op, operand, width } => {
                let ow = operand.width();
                let a = self.emit_indexed_expr(operand, idx_var, count, read_scope)?;
                Ok(match op {
                    UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                    UnaryOp::LogNot => format!("neo_sim::log_not<{ow}>({a})"),
                    UnaryOp::RedAnd => format!("neo_sim::red_and<{ow}>({a})"),
                    UnaryOp::RedOr => format!("neo_sim::red_or<{ow}>({a})"),
                    UnaryOp::RedXor => format!("neo_sim::red_xor<{ow}>({a})"),
                })
            }
            IndexedExpr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                let l = self.emit_indexed_expr(lhs, idx_var, count, read_scope)?;
                let r = self.emit_indexed_expr(rhs, idx_var, count, read_scope)?;
                Ok(match op {
                    BinaryOp::Eq => format!("uint8_t(({l}) == ({r}))"),
                    BinaryOp::Neq => format!("uint8_t(({l}) != ({r}))"),
                    BinaryOp::ULt => format!("uint8_t(({l}) < ({r}))"),
                    BinaryOp::ULte => format!("uint8_t(({l}) <= ({r}))"),
                    BinaryOp::UGt => format!("uint8_t(({l}) > ({r}))"),
                    BinaryOp::UGte => format!("uint8_t(({l}) >= ({r}))"),
                    BinaryOp::BitAnd => format!("neo_sim::bit_and<{width}>({l}, {r})"),
                    BinaryOp::BitOr => format!("neo_sim::bit_or<{width}>({l}, {r})"),
                    BinaryOp::BitXor => format!("neo_sim::bit_xor<{width}>({l}, {r})"),
                    BinaryOp::Add => format!("neo_sim::add<{width}>({l}, {r})"),
                    BinaryOp::Sub => format!("neo_sim::sub<{width}>({l}, {r})"),
                    BinaryOp::Mul => format!("neo_sim::mul<{width}>({l}, {r})"),
                    _ => return Err(SimError::new(format!("unsupported indexed binary op {op:?}"))),
                })
            }
        }
    }

    fn emit_indexed_stmts(
        &mut self,
        stmts: &[IndexedStmt],
        idx_var: &str,
        count: u32,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        for s in stmts {
            match s {
                IndexedStmt::Write(w) => {
                    let dst_w = self.flat.signal(w.sig).width;
                    let dst = dst_map[&w.sig].clone();
                    let rhs_s = self.emit_indexed_expr(&w.rhs, idx_var, count, read_scope)?;
                    let ep2_s = if count.is_power_of_two() { ", true" } else { "" };
                    if let Some(&ua) = self.unpacked_arrays.get(&w.sig) {
                        self.line(&format!(
                            "neo_sim::set_array_strided<{}, {}, {}, {}, {count}{ep2_s}>({dst}, {idx_var}, {rhs_s});",
                            ua.elem_w, w.base_lo, w.stride, w.elem_w
                        ));
                    } else {
                        self.line(&format!(
                            "neo_sim::set_slice_strided<{dst_w}, {}, {}, {}, {count}{ep2_s}>({dst}, {idx_var}, {rhs_s});",
                            w.base_lo, w.stride, w.elem_w
                        ));
                    }
                }
                IndexedStmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    if let IndexedExpr::Invariant(Expr::Const(c)) = cond
                        && let Some(v) = c.as_u128()
                    {
                        if v != 0 {
                            self.emit_indexed_stmts(then_stmts, idx_var, count, read_scope, dst_map)?;
                        } else {
                            self.emit_indexed_stmts(else_stmts, idx_var, count, read_scope, dst_map)?;
                        }
                        continue;
                    }
                    let cond_s = self.emit_indexed_expr(cond, idx_var, count, read_scope)?;
                    self.line(&format!("if (({cond_s}) != 0) {{"));
                    self.indent += 1;
                    self.emit_indexed_stmts(then_stmts, idx_var, count, read_scope, dst_map)?;
                    self.indent -= 1;
                    if else_stmts.is_empty() {
                        self.line("}");
                    } else {
                        self.line("} else {");
                        self.indent += 1;
                        self.emit_indexed_stmts(else_stmts, idx_var, count, read_scope, dst_map)?;
                        self.indent -= 1;
                        self.line("}");
                    }
                }
            }
        }
        Ok(())
    }

    fn apply_skips_to_mask(&mut self, mv: &str, skips: &[IndexedSkip]) {
        for sk in skips {
            match sk {
                IndexedSkip::Single { hit, idx } => {
                    self.line(&format!("if ({hit}) {mv} &= ~(uint64_t(1) << {idx});"));
                }
                IndexedSkip::Mask(m) => {
                    self.line(&format!("{mv} &= ~({m});"));
                }
                IndexedSkip::AllowMask(am) => {
                    self.line(&format!("{mv} &= ({am});"));
                }
            }
        }
    }

    fn append_single_skip_conds(run_cond: &mut Vec<String>, iv: &str, skips: &[IndexedSkip]) {
        for sk in skips {
            match sk {
                IndexedSkip::Single { hit, idx } => {
                    run_cond.push(format!("!({hit} && ({iv} == {idx}))"));
                }
                IndexedSkip::Mask(m) => {
                    run_cond.push(format!("((({m} >> {iv}) & 1ULL) == 0ULL)"));
                }
                IndexedSkip::AllowMask(am) => {
                    run_cond.push(format!("((({am} >> {iv}) & 1ULL) != 0ULL)"));
                }
            }
        }
    }

    fn emit_or_terms_mask(
        &mut self,
        or_terms: &[OrMaskTerm],
        count: u32,
        read_scope: &ReadScope<'_>,
    ) -> Result<String, SimError> {
        let full_mask = if count == 64 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        let mut slice_exprs = Vec::new();
        let mut idx_terms = Vec::new();
        for term in or_terms {
            match term {
                OrMaskTerm::MaskSlice {
                    sig,
                    sig_w,
                    base_lo,
                    inverted,
                    inv_guards,
                } => {
                    let sl = self.read_packed_slice(*sig, *sig_w, *base_lo, count, read_scope);
                    let raw = format!("static_cast<uint64_t>({sl})");
                    let val = if *inverted {
                        format!("((~{raw}) & {full_mask:#x}ULL)")
                    } else {
                        raw
                    };
                    if inv_guards.is_empty() {
                        slice_exprs.push(val);
                    } else {
                        let mut gp = Vec::with_capacity(inv_guards.len());
                        for g in inv_guards {
                            let gs = self.emit_expr(g, read_scope)?;
                            gp.push(to_bool_expr(&gs, g.width()));
                        }
                        slice_exprs.push(format!("(({}) ? {val} : 0ULL)", gp.join(" && ")));
                    }
                }
                OrMaskTerm::SingleIndexEq {
                    idx_expr,
                    inv_guards,
                } => {
                    idx_terms.push((idx_expr, inv_guards));
                }
            }
        }
        let bm = self.fresh_tmp("bm");
        let init = if slice_exprs.is_empty() {
            "0ULL".to_string()
        } else {
            slice_exprs.join(" | ")
        };
        self.line(&format!("uint64_t {bm} = {init};"));
        for (idx_expr, inv_guards) in idx_terms {
            let exact_pow2 = idx_expr.width() < 32 && count == (1u32 << idx_expr.width());
            let has_inv = !inv_guards.is_empty();
            if has_inv {
                let mut gp = Vec::with_capacity(inv_guards.len());
                for g in inv_guards {
                    let gs = self.emit_expr(g, read_scope)?;
                    gp.push(to_bool_expr(&gs, g.width()));
                }
                self.line(&format!("if ({}) {{", gp.join(" && ")));
                self.indent += 1;
            }
            let idx_s = self.emit_expr(idx_expr, read_scope)?;
            if exact_pow2 {
                self.line(&format!(
                    "{bm} |= (uint64_t(1) << static_cast<uint64_t>({idx_s}));"
                ));
            } else {
                let ix = self.fresh_tmp("oi");
                self.line(&format!(
                    "const uint64_t {ix} = static_cast<uint64_t>({idx_s});"
                ));
                self.line(&format!("if ({ix} < {count}ULL) {bm} |= (uint64_t(1) << {ix});"));
            }
            if has_inv {
                self.indent -= 1;
                self.line("}");
            }
        }
        Ok(bm)
    }

    fn emit_word_const_bit_update(&mut self, dst: &str, dst_w: u32, base_lo: u32, val_bit: u8, bm: &str) {
        let ty = cpp_type(dst_w);
        let shifted = if base_lo == 0 {
            format!("static_cast<{ty}>({bm})")
        } else {
            format!("(static_cast<{ty}>({bm}) << {base_lo})")
        };
        if val_bit == 0 {
            self.line(&format!(
                "if ({bm} != 0ULL) {dst} = static_cast<{ty}>({dst} & ~{shifted});"
            ));
        } else {
            self.line(&format!(
                "if ({bm} != 0ULL) {dst} = static_cast<{ty}>({dst} | {shifted});"
            ));
        }
    }

    fn extract_indexed_write_noop_guard<'b>(w: &'b crate::seq_opt::IndexedWrite) -> Option<&'b Expr> {
        let is_self_slice = |e: &IndexedExpr| {
            matches!(
                e,
                IndexedExpr::StridedSlice {
                    sig,
                    base_lo,
                    stride,
                    elem_w,
                    ..
                } if *sig == w.sig && *base_lo == w.base_lo && *stride == w.stride && *elem_w == w.elem_w
            )
        };
        let unwrap_bitnot_inv = |e: &'b IndexedExpr| -> Option<&'b Expr> {
            match e {
                IndexedExpr::Invariant(Expr::Unary {
                    op: UnaryOp::BitNot,
                    operand,
                    ..
                }) => Some(operand.as_ref()),
                IndexedExpr::Invariant(Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand,
                    width: 1,
                }) => Some(operand.as_ref()),
                IndexedExpr::Unary {
                    op: UnaryOp::BitNot,
                    operand,
                    ..
                } => match operand.as_ref() {
                    IndexedExpr::Invariant(inner) => Some(inner),
                    _ => None,
                },
                IndexedExpr::Unary {
                    op: UnaryOp::LogNot,
                    operand,
                    width: 1,
                } => match operand.as_ref() {
                    IndexedExpr::Invariant(inner) => Some(inner),
                    _ => None,
                },
                _ => None,
            }
        };
        let IndexedExpr::Binary { op, lhs, rhs, .. } = &w.rhs else {
            return None;
        };
        match op {
            BinaryOp::BitAnd => {
                if is_self_slice(lhs) {
                    unwrap_bitnot_inv(rhs)
                } else if is_self_slice(rhs) {
                    unwrap_bitnot_inv(lhs)
                } else {
                    None
                }
            }
            BinaryOp::BitOr | BinaryOp::BitXor => {
                if is_self_slice(lhs)
                    && let IndexedExpr::Invariant(inner) = rhs.as_ref()
                {
                    Some(inner)
                } else if is_self_slice(rhs)
                    && let IndexedExpr::Invariant(inner) = lhs.as_ref()
                {
                    Some(inner)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn emit_indexed_action(
        &mut self,
        action: &IndexedAction,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        skips: &[IndexedSkip],
    ) -> Result<(), SimError> {
        match action {
            IndexedAction::BitmaskConstUpdate {
                sig,
                base_lo,
                count,
                val_bit,
                or_terms,
            } => {
                let dst_w = self.flat.signal(*sig).width;
                let dst = dst_map[sig].clone();
                let bm = self.emit_or_terms_mask(or_terms, *count, read_scope)?;
                self.apply_skips_to_mask(&bm, skips);
                self.emit_word_const_bit_update(&dst, dst_w, *base_lo, *val_bit, &bm);
                Ok(())
            }
            IndexedAction::OneHotBitAssign {
                sig,
                base_lo,
                count,
                inv_guards,
                idx_expr,
            } => {
                let dst_w = self.flat.signal(*sig).width;
                let dst = dst_map[sig].clone();
                let idx_s = self.emit_expr(idx_expr, read_scope)?;
                let mut cond_parts = Vec::new();
                for g in inv_guards {
                    let gs = self.emit_expr(g, read_scope)?;
                    cond_parts.push(to_bool_expr(&gs, g.width()));
                }
                let iv = self.fresh_tmp("oi");
                let oh = self.fresh_tmp("oh");
                self.line(&format!("const uint64_t {iv} = static_cast<uint64_t>({idx_s});"));
                cond_parts.push(format!("({iv} < {count}ULL)"));
                self.line(&format!(
                    "const uint64_t {oh} = ({}) ? (uint64_t(1) << {iv}) : 0ULL;",
                    cond_parts.join(" && ")
                ));
                if skips.is_empty() {
                    if *base_lo == 0 && *count == dst_w {
                        self.line(&format!("{dst} = static_cast<{}>({oh});", cpp_type(dst_w)));
                    } else {
                        self.line(&format!(
                            "neo_sim::set_slice_in_place<{dst_w}, {base_lo}, {count}>({dst}, static_cast<{}>({oh}));",
                            cpp_type(*count)
                        ));
                    }
                } else {
                    let full_mask = if *count == 64 {
                        u64::MAX
                    } else {
                        (1u64 << *count) - 1
                    };
                    let av = self.fresh_tmp("oa");
                    self.line(&format!("uint64_t {av} = {full_mask:#x}ULL;"));
                    self.apply_skips_to_mask(&av, skips);
                    let ty_c = cpp_type(*count);
                    let cur = if *base_lo == 0 && *count == dst_w {
                        dst.clone()
                    } else {
                        format!("neo_sim::slice<{dst_w}, {}, {base_lo}>({dst})", base_lo + count - 1)
                    };
                    let merged = format!(
                        "static_cast<{ty_c}>((static_cast<uint64_t>({cur}) & ~{av}) | ({oh} & {av}))"
                    );
                    if *base_lo == 0 && *count == dst_w {
                        self.line(&format!("if ({av} != 0ULL) {dst} = static_cast<{}>({merged});", cpp_type(dst_w)));
                    } else {
                        self.line(&format!(
                            "if ({av} != 0ULL) neo_sim::set_slice_in_place<{dst_w}, {base_lo}, {count}>({dst}, {merged});"
                        ));
                    }
                }
                Ok(())
            }
            IndexedAction::MaskedWrite { count, write } => {
                let full_mask = if *count == 64 {
                    u64::MAX
                } else {
                    (1u64 << *count) - 1
                };
                let mv = self.fresh_tmp("mw");
                let mut allow_pos: Option<usize> = None;
                let init_expr = if let Some((pos, am)) = skips.iter().enumerate().find_map(|(i, s)| {
                    if let IndexedSkip::AllowMask(am) = s {
                        Some((i, am))
                    } else {
                        None
                    }
                }) {
                    allow_pos = Some(pos);
                    am.clone()
                } else {
                    format!("{full_mask:#x}ULL")
                };
                self.line(&format!("uint64_t {mv} = {init_expr};"));
                for (i, sk) in skips.iter().enumerate() {
                    if Some(i) == allow_pos {
                        continue;
                    }
                    self.apply_skips_to_mask(&mv, std::slice::from_ref(sk));
                }

                let dst_w = self.flat.signal(write.sig).width;
                if write.elem_w == 1
                    && write.stride == 1
                    && !self.unpacked_arrays.contains_key(&write.sig)
                    && dst_w <= 128
                    && let IndexedExpr::Invariant(Expr::Const(c)) = &write.rhs
                    && let Some(v) = c.as_u128()
                {
                    let dst = dst_map[&write.sig].clone();
                    self.emit_word_const_bit_update(&dst, dst_w, write.base_lo, (v & 1) as u8, &mv);
                    return Ok(());
                }

                let noop_guard = Self::extract_indexed_write_noop_guard(write);
                if let Some(inv_m) = noop_guard {
                    let im = self.emit_expr(inv_m, read_scope)?;
                    let cond = to_bool_expr(&im, inv_m.width());
                    self.line(&format!("if ({cond}) {{"));
                    self.indent += 1;
                }
                let iv = self.fresh_tmp("bi");
                self.line(&format!("while ({mv}) {{"));
                self.indent += 1;
                self.line(&format!(
                    "const uint64_t {iv} = static_cast<uint64_t>(std::countr_zero({mv}));"
                ));
                self.line(&format!("{mv} &= ({mv} - 1ULL);"));
                self.emit_indexed_stmts(
                    std::slice::from_ref(&IndexedStmt::Write(write.clone())),
                    &iv,
                    *count,
                    read_scope,
                    dst_map,
                )?;
                self.indent -= 1;
                self.line("}");
                if noop_guard.is_some() {
                    self.indent -= 1;
                    self.line("}");
                }
                Ok(())
            }
            IndexedAction::MultiPortOneHotWrite {
                target_sig,
                target_lo0,
                target_stride,
                elem_w,
                count,
                matrix,
                select,
            } => {
                let dst = dst_map[target_sig].clone();
                let dst_w = self.flat.signal(*target_sig).width;
                let base_slot = matrix.base_slot;
                let end_slot = base_slot + *count;
                let p_cnt = matrix.ports.len();
                let mut pa_vars = Vec::with_capacity(p_cnt);
                let mut pd_vars = Vec::with_capacity(p_cnt);

                for port in &matrix.ports {
                    let pe = self.fresh_tmp("pe");
                    let pd = self.fresh_tmp("pd");
                    let pa = self.fresh_tmp("pa");
                    let en_s = self.emit_expr(&port.en, read_scope)?;
                    let dst_s = self.emit_expr(&port.dst, read_scope)?;
                    self.line(&format!(
                        "const bool {pe} = {};",
                        to_bool_expr(&en_s, port.en.width())
                    ));
                    self.line(&format!(
                        "const uint64_t {pd} = {pe} ? static_cast<uint64_t>({dst_s}) : 0ULL;"
                    ));
                    let exact_pow2 = port.dst.width() < 32
                        && end_slot == (1u32 << port.dst.width())
                        && base_slot == 0;
                    let mut cond = vec![pe];
                    if !exact_pow2 {
                        if base_slot == 0 {
                            cond.push(format!("({pd} < {end_slot}ULL)"));
                        } else if port.dst.width() < 32 && end_slot == (1u32 << port.dst.width()) {
                            cond.push(format!("({pd} >= {base_slot}ULL)"));
                        } else {
                            cond.push(format!("({pd} >= {base_slot}ULL)"));
                            cond.push(format!("({pd} < {end_slot}ULL)"));
                        }
                    }
                    if !skips.is_empty() {
                        let rel = if base_slot == 0 {
                            pd.clone()
                        } else {
                            format!("({pd} - {base_slot}ULL)")
                        };
                        Self::append_single_skip_conds(&mut cond, &rel, skips);
                    }
                    self.line(&format!("const bool {pa} = {};", cond.join(" && ")));
                    pa_vars.push(pa);
                    pd_vars.push(pd);
                }

                let direct_unpacked_elem = self
                    .unpacked_arrays
                    .get(target_sig)
                    .copied()
                    .filter(|ua| {
                        ua.elem_w == *elem_w
                            && *target_stride == ua.elem_w
                            && *target_lo0 == base_slot * ua.elem_w
                    });
                let general_unpacked = self.unpacked_arrays.get(target_sig).copied();

                for p in 0..p_cnt {
                    self.line(&format!("if ({}) {{", pa_vars[p]));
                    self.indent += 1;
                    let bit_lo = select.base_lo + (p as u32) * select.stride;
                    let val_s = self.read_packed_slice(
                        select.base_sig,
                        select.base_w,
                        bit_lo,
                        select.elem_w,
                        read_scope,
                    );
                    let vv = self.fresh_tmp("pv");
                    if self.is_gpu() {
                        self.line(&format!("const {} {vv} = {val_s};", cpp_type(select.elem_w)));
                    } else {
                        self.line(&format!("const auto {vv} = {val_s};"));
                    }
                    let mut coll_parts = Vec::new();
                    for q in 0..p {
                        coll_parts.push(format!(
                            "({} && ({} == {}))",
                            pa_vars[q], pd_vars[p], pd_vars[q]
                        ));
                    }
                    let emit_write = |this: &mut Self| {
                        if direct_unpacked_elem.is_some() {
                            this.line(&format!("{dst}[{}] = {vv};", pd_vars[p]));
                        } else {
                            let rel = if base_slot == 0 {
                                pd_vars[p].clone()
                            } else {
                                format!("({} - {base_slot}ULL)", pd_vars[p])
                            };
                            if let Some(ua) = general_unpacked {
                                this.line(&format!(
                                    "neo_sim::set_array_strided<{}, {target_lo0}, {target_stride}, {elem_w}, {count}>({dst}, {rel}, {vv});",
                                    ua.elem_w
                                ));
                            } else {
                                this.line(&format!(
                                    "neo_sim::set_slice_strided<{dst_w}, {target_lo0}, {target_stride}, {elem_w}, {count}>({dst}, {rel}, {vv});"
                                ));
                            }
                        }
                    };
                    if coll_parts.is_empty() {
                        emit_write(self);
                    } else {
                        self.line(&format!("if ({}) {{", coll_parts.join(" || ")));
                        self.indent += 1;
                        if direct_unpacked_elem.is_some() {
                            let idx_e = &pd_vars[p];
                            self.line(&format!(
                                "{dst}[{idx_e}] = neo_sim::bit_or<{elem_w}>({dst}[{idx_e}], {vv});"
                            ));
                        } else {
                            let rel = if base_slot == 0 {
                                pd_vars[p].clone()
                            } else {
                                format!("({} - {base_slot}ULL)", pd_vars[p])
                            };
                            if let Some(ua) = general_unpacked {
                                self.line(&format!(
                                    "const auto _prev = neo_sim::select_array<{}, {target_lo0}, {target_stride}, {elem_w}, {count}, true, false>({dst}, {rel});",
                                    ua.elem_w
                                ));
                                self.line(&format!(
                                    "neo_sim::set_array_strided<{}, {target_lo0}, {target_stride}, {elem_w}, {count}>({dst}, {rel}, neo_sim::bit_or<{elem_w}>(_prev, {vv}));",
                                    ua.elem_w
                                ));
                            } else {
                                self.line(&format!(
                                    "const auto _prev = neo_sim::select_strided<{dst_w}, {target_lo0}, {target_stride}, {elem_w}, {count}, true, false>({dst}, {rel});"
                                ));
                                self.line(&format!(
                                    "neo_sim::set_slice_strided<{dst_w}, {target_lo0}, {target_stride}, {elem_w}, {count}>({dst}, {rel}, neo_sim::bit_or<{elem_w}>(_prev, {vv}));"
                                ));
                            }
                        }
                        self.indent -= 1;
                        self.line("} else {");
                        self.indent += 1;
                        emit_write(self);
                        self.indent -= 1;
                        self.line("}");
                    }
                    self.indent -= 1;
                    self.line("}");
                }
                Ok(())
            }
            IndexedAction::Guarded {
                count,
                guard,
                then_stmts,
                then_actions,
                else_actions,
            } => match guard {
                IndexedGuard::SingleIndex {
                    idx_expr,
                    inv_guards,
                    slot_guards,
                } => {
                    let iv = self.fresh_tmp("si");
                    let hv = self.fresh_tmp("sh");
                    let mut inv_parts = Vec::new();
                    for g in inv_guards {
                        let gs = self.emit_expr(g, read_scope)?;
                        inv_parts.push(to_bool_expr(&gs, g.width()));
                    }
                    let init_cond = if inv_parts.is_empty() {
                        "true".to_string()
                    } else {
                        inv_parts.join(" && ")
                    };
                    self.line(&format!("bool {hv} = ({init_cond});"));
                    let idx_s = self.emit_expr(idx_expr, read_scope)?;
                    self.line(&format!(
                        "const uint64_t {iv} = {hv} ? static_cast<uint64_t>({idx_s}) : 0ULL;"
                    ));
                    let exact_pow2 = idx_expr.width() < 32 && *count == (1u32 << idx_expr.width());
                    if !exact_pow2 {
                        self.line(&format!("if ({hv}) {hv} = ({iv} < {count}ULL);"));
                    }
                    let ctx = IndexedActionCtx {
                        count: *count,
                        read_scope,
                        dst_map,
                        skips,
                    };
                    self.emit_single_hit_guarded_action(
                        &hv,
                        &iv,
                        slot_guards,
                        then_stmts,
                        else_actions,
                        &ctx,
                    )
                }
                IndexedGuard::OneHotMask {
                    mask_sig,
                    mask_w,
                    mask_lo,
                    inv_guards,
                    slot_guards,
                } => {
                    let mv = self.fresh_tmp("om");
                    let iv = self.fresh_tmp("oi");
                    let hv = self.fresh_tmp("oh");
                    let sl = self.read_packed_slice(*mask_sig, *mask_w, *mask_lo, *count, read_scope);
                    self.line(&format!("const uint64_t {mv} = static_cast<uint64_t>({sl});"));
                    let mut inv_parts = Vec::new();
                    for g in inv_guards {
                        let gs = self.emit_expr(g, read_scope)?;
                        inv_parts.push(to_bool_expr(&gs, g.width()));
                    }
                    inv_parts.push(format!("({mv} != 0ULL)"));
                    self.line(&format!("bool {hv} = ({});", inv_parts.join(" && ")));
                    self.line(&format!(
                        "const uint64_t {iv} = {hv} ? static_cast<uint64_t>(std::countr_zero({mv})) : 0ULL;"
                    ));
                    let ctx = IndexedActionCtx {
                        count: *count,
                        read_scope,
                        dst_map,
                        skips,
                    };
                    self.emit_single_hit_guarded_action(
                        &hv,
                        &iv,
                        slot_guards,
                        then_stmts,
                        else_actions,
                        &ctx,
                    )
                }
                IndexedGuard::BitmaskScan {
                    mask_sig,
                    mask_w,
                    mask_lo,
                    inv_guards,
                    slot_guards,
                } => {
                    let ctx = IndexedActionCtx {
                        count: *count,
                        read_scope,
                        dst_map,
                        skips,
                    };
                    self.emit_masked_guard_shell(inv_guards, else_actions, &ctx, |this, taken_var| {
                        let mv = this.fresh_tmp("sm");
                        let sl = this.read_packed_slice(
                            *mask_sig,
                            *mask_w,
                            *mask_lo,
                            *count,
                            read_scope,
                        );
                        this.line(&format!("uint64_t {mv} = static_cast<uint64_t>({sl});"));
                        this.apply_skips_to_mask(&mv, skips);

                        if !then_actions.is_empty() {
                            let av = if slot_guards.is_empty() {
                                mv
                            } else {
                                let av = this.fresh_tmp("av");
                                this.line(&format!("uint64_t {av} = 0ULL;"));
                                let iv = this.fresh_tmp("bi");
                                this.line(&format!("while ({mv}) {{"));
                                this.indent += 1;
                                this.line(&format!(
                                    "const uint64_t {iv} = static_cast<uint64_t>(std::countr_zero({mv}));"
                                ));
                                this.line(&format!("{mv} &= ({mv} - 1ULL);"));
                                let mut sg_parts = Vec::new();
                                for sg in slot_guards {
                                    let s = this.emit_indexed_expr(sg, &iv, *count, read_scope)?;
                                    sg_parts.push(format!("(({s}) != 0)"));
                                }
                                this.line(&format!(
                                    "if ({}) {av} |= (uint64_t(1) << {iv});",
                                    sg_parts.join(" && ")
                                ));
                                this.indent -= 1;
                                this.line("}");
                                av
                            };
                            if let Some(tv) = taken_var {
                                this.line(&format!("{tv} = {av};"));
                            }
                            this.line(&format!("if ({av} != 0ULL) {{"));
                            this.indent += 1;
                            let child_skip = [IndexedSkip::AllowMask(av)];
                            for ta in then_actions {
                                this.emit_indexed_action(ta, read_scope, dst_map, &child_skip)?;
                            }
                            this.indent -= 1;
                            this.line("}");
                        } else {
                            this.emit_bitmask_ctz_loop(
                                &mv,
                                slot_guards,
                                taken_var,
                                then_stmts,
                                &ctx,
                            )?;
                        }
                        Ok(())
                    })
                }
                IndexedGuard::OrMask {
                    or_terms,
                    inv_guards,
                    slot_guards,
                } => {
                    let ctx = IndexedActionCtx {
                        count: *count,
                        read_scope,
                        dst_map,
                        skips,
                    };
                    self.emit_masked_guard_shell(inv_guards, else_actions, &ctx, |this, taken_var| {
                        let mv = this.emit_or_terms_mask(or_terms, *count, read_scope)?;
                        this.apply_skips_to_mask(&mv, skips);

                        let mut fast_word = false;
                        if slot_guards.is_empty()
                            && then_actions.is_empty()
                            && then_stmts.len() == 1
                            && let IndexedStmt::Write(w) = &then_stmts[0]
                            && w.elem_w == 1
                            && w.stride == 1
                            && !this.unpacked_arrays.contains_key(&w.sig)
                            && this.flat.signal(w.sig).width <= 128
                            && let IndexedExpr::Invariant(Expr::Const(c)) = &w.rhs
                            && let Some(v) = c.as_u128()
                        {
                            fast_word = true;
                            if let Some(tv) = taken_var {
                                this.line(&format!("{tv} = {mv};"));
                            }
                            let dst = dst_map[&w.sig].clone();
                            let dst_w = this.flat.signal(w.sig).width;
                            this.emit_word_const_bit_update(
                                &dst,
                                dst_w,
                                w.base_lo,
                                (v & 1) as u8,
                                &mv,
                            );
                        }
                        if !fast_word {
                            this.emit_bitmask_ctz_loop(
                                &mv,
                                slot_guards,
                                taken_var,
                                then_stmts,
                                &ctx,
                            )?;
                        }
                        Ok(())
                    })
                }
            },
        }
    }

    fn emit_single_hit_guarded_action(
        &mut self,
        hv: &str,
        iv: &str,
        slot_guards: &[IndexedExpr],
        then_stmts: &[IndexedStmt],
        else_actions: &[IndexedAction],
        ctx: &IndexedActionCtx<'_, '_>,
    ) -> Result<(), SimError> {
        if !slot_guards.is_empty() {
            self.line(&format!("if ({hv}) {{"));
            self.indent += 1;
            let mut sg_parts = Vec::new();
            for sg in slot_guards {
                let s = self.emit_indexed_expr(sg, iv, ctx.count, ctx.read_scope)?;
                sg_parts.push(format!("(({s}) != 0)"));
            }
            self.line(&format!("{hv} = ({});", sg_parts.join(" && ")));
            self.indent -= 1;
            self.line("}");
        }
        if !else_actions.is_empty() {
            let mut child_skips = ctx.skips.to_vec();
            child_skips.push(IndexedSkip::Single {
                hit: hv.to_string(),
                idx: iv.to_string(),
            });
            for ea in else_actions {
                self.emit_indexed_action(ea, ctx.read_scope, ctx.dst_map, &child_skips)?;
            }
        }
        let mut run_cond = vec![hv.to_string()];
        Self::append_single_skip_conds(&mut run_cond, iv, ctx.skips);
        self.line(&format!("if ({}) {{", run_cond.join(" && ")));
        self.indent += 1;
        self.emit_indexed_stmts(then_stmts, iv, ctx.count, ctx.read_scope, ctx.dst_map)?;
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_bitmask_ctz_loop(
        &mut self,
        mv: &str,
        slot_guards: &[IndexedExpr],
        taken_var: Option<&str>,
        then_stmts: &[IndexedStmt],
        ctx: &IndexedActionCtx<'_, '_>,
    ) -> Result<(), SimError> {
        let iv = self.fresh_tmp("bi");
        self.line(&format!("while ({mv}) {{"));
        self.indent += 1;
        self.line(&format!(
            "const uint64_t {iv} = static_cast<uint64_t>(std::countr_zero({mv}));"
        ));
        self.line(&format!("{mv} &= ({mv} - 1ULL);"));
        if !slot_guards.is_empty() {
            let mut sg_parts = Vec::new();
            for sg in slot_guards {
                let s = self.emit_indexed_expr(sg, &iv, ctx.count, ctx.read_scope)?;
                sg_parts.push(format!("(({s}) != 0)"));
            }
            self.line(&format!("if ({}) {{", sg_parts.join(" && ")));
            self.indent += 1;
            if let Some(tv) = taken_var {
                self.line(&format!("{tv} |= (uint64_t(1) << {iv});"));
            }
            self.emit_indexed_stmts(then_stmts, &iv, ctx.count, ctx.read_scope, ctx.dst_map)?;
            self.indent -= 1;
            self.line("}");
        } else {
            if let Some(tv) = taken_var {
                self.line(&format!("{tv} |= (uint64_t(1) << {iv});"));
            }
            self.emit_indexed_stmts(then_stmts, &iv, ctx.count, ctx.read_scope, ctx.dst_map)?;
        }
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_masked_guard_shell(
        &mut self,
        inv_guards: &[Expr],
        else_actions: &[IndexedAction],
        ctx: &IndexedActionCtx<'_, '_>,
        emit_body: impl FnOnce(&mut Self, Option<&str>) -> Result<(), SimError>,
    ) -> Result<(), SimError> {
        let has_else = !else_actions.is_empty();
        let taken_var = if has_else {
            let tv = self.fresh_tmp("tk");
            self.line(&format!("uint64_t {tv} = 0ULL;"));
            Some(tv)
        } else {
            None
        };
        let has_inv = !inv_guards.is_empty();
        if has_inv {
            let mut inv_parts = Vec::new();
            for g in inv_guards {
                let gs = self.emit_expr(g, ctx.read_scope)?;
                inv_parts.push(to_bool_expr(&gs, g.width()));
            }
            self.line(&format!("if ({}) {{", inv_parts.join(" && ")));
            self.indent += 1;
        }
        emit_body(self, taken_var.as_deref())?;
        if has_inv {
            self.indent -= 1;
            self.line("}");
        }
        if let Some(tv) = taken_var {
            let mut child_skips = ctx.skips.to_vec();
            child_skips.push(IndexedSkip::Mask(tv));
            for ea in else_actions {
                self.emit_indexed_action(ea, ctx.read_scope, ctx.dst_map, &child_skips)?;
            }
        }
        Ok(())
    }

    pub(crate) fn emit_cond_bool(&self, expr: &Expr, scope: &ReadScope<'_>) -> Result<String, SimError> {
        if let Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs,
            rhs,
            width: 1,
        } = expr
        {
            let l = self.emit_cond_bool(lhs, scope)?;
            let r = self.emit_cond_bool(rhs, scope)?;
            return Ok(format!("(({l}) && ({r}))"));
        }
        let c = self.emit_expr(expr, scope)?;
        Ok(to_bool_expr(&c, expr.width()))
    }

    pub(crate) fn emit_stmts(
        &mut self,
        stmts: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let mut idx = 0usize;
        while idx < stmts.len() {
            if let Some(consumed) =
                self.try_emit_decoded_slice_writes(&stmts[idx..], read_scope, dst_map)?
            {
                idx += consumed;
                continue;
            }
            let stmt = &stmts[idx];
            idx += 1;
            match stmt {
                Stmt::Assign { lhs, rhs } => {
                    self.emit_assign(lhs, rhs, read_scope, dst_map)?;
                }
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    let c_bool = self.emit_cond_bool(cond, read_scope)?;
                    self.line(&format!("if ({c_bool}) {{"));
                    self.indent += 1;
                    self.emit_stmts(then_stmts, read_scope, dst_map)?;
                    self.indent -= 1;
                    if else_stmts.is_empty() {
                        self.line("}");
                    } else {
                        self.line("} else {");
                        self.indent += 1;
                        self.emit_stmts(else_stmts, read_scope, dst_map)?;
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    let sw = scrutinee.width();
                    let sc = self.emit_expr(scrutinee, read_scope)?;
                    if self.try_emit_1bit_case_ternary(
                        sw,
                        &sc,
                        items,
                        default,
                        read_scope,
                        dst_map,
                    )? {
                        continue;
                    }
                    if sw <= 64 {
                        self.line(&format!("switch ({sc}) {{"));
                        self.indent += 1;
                        for item in items {
                            for pat in &item.patterns {
                                let v = pat.as_u64().unwrap_or(0);
                                self.line(&format!("case {v}ULL:"));
                            }
                            self.line("{");
                            self.indent += 1;
                            self.emit_stmts(&item.stmts, read_scope, dst_map)?;
                            self.line("break;");
                            self.indent -= 1;
                            self.line("}");
                        }
                        if !default.is_empty() {
                            self.line("default: {");
                            self.indent += 1;
                            self.emit_stmts(default, read_scope, dst_map)?;
                            self.line("break;");
                            self.indent -= 1;
                            self.line("}");
                        }
                        self.indent -= 1;
                        self.line("}");
                    } else {
                        // Wide (>64-bit) scrutinee: chained if/else-if comparisons.
                        self.line("{");
                        self.indent += 1;
                        if self.is_gpu() {
                            self.line(&format!("const {} _case_v = {sc};", cpp_type(sw)));
                        } else {
                            self.line(&format!("const auto _case_v = {sc};"));
                        }
                        for (idx, item) in items.iter().enumerate() {
                            let conds: Vec<String> = item
                                .patterns
                                .iter()
                                .map(|p| format!("(_case_v == {})", emit_const(p)))
                                .collect();
                            let kw = if idx == 0 { "if" } else { "} else if" };
                            self.line(&format!("{kw} ({}) {{", conds.join(" || ")));
                            self.indent += 1;
                            self.emit_stmts(&item.stmts, read_scope, dst_map)?;
                            self.indent -= 1;
                        }
                        if !default.is_empty() {
                            if items.is_empty() {
                                self.emit_stmts(default, read_scope, dst_map)?;
                            } else {
                                self.line("} else {");
                                self.indent += 1;
                                self.emit_stmts(default, read_scope, dst_map)?;
                                self.indent -= 1;
                                self.line("}");
                            }
                        } else if !items.is_empty() {
                            self.line("}");
                        }
                        self.indent -= 1;
                        self.line("}");
                    }
                }
            }
        }
        Ok(())
    }

    fn try_emit_1bit_case_ternary(
        &mut self,
        sw: u32,
        sc: &str,
        items: &[neo_ir::CaseItem],
        default: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<bool, SimError> {
        // Fast branchless ternary lowering for 1-bit 2-arm `match` (e.g. `Option(T)`):
        // enables clean AVX2 `vpblendvb` vectorization inside `eval_pipe_k_raw`!
        if sw == 1
            && items.len() == 2
            && default.is_empty()
            && items[0].patterns.len() == 1
            && items[1].patterns.len() == 1
            && items[0].patterns[0] != items[1].patterns[0]
            && items[0].stmts.len() == 1
            && items[1].stmts.len() == 1
            && let (
                Stmt::Assign {
                    lhs: LValue::Whole { signal: s0 },
                    rhs: r0,
                },
                Stmt::Assign {
                    lhs: LValue::Whole { signal: s1 },
                    rhs: r1,
                },
            ) = (&items[0].stmts[0], &items[1].stmts[0])
            && s0 == s1
        {
            let sig = FlatSigId(s0.0);
            let dst_w = self.flat.signal(sig).width;
            if dst_w > 0
                && !self.unpacked_arrays.contains_key(&sig)
                && let Some(dst) = dst_map.get(&sig).cloned()
            {
                let p0 = items[0].patterns[0].as_u64().unwrap_or(0);
                let v0 = mask_expr(&self.emit_expr(r0, read_scope)?, r0.width(), dst_w);
                let v1 = mask_expr(&self.emit_expr(r1, read_scope)?, r1.width(), dst_w);
                if self.is_gpu() && dst_w > 64 {
                    let ty = cpp_type(dst_w);
                    self.line(&format!(
                        "{dst} = (({sc}) == {p0}ULL) ? static_cast<{ty}>({v0}) : static_cast<{ty}>({v1});"
                    ));
                } else {
                    self.line(&format!("{dst} = (({sc}) == {p0}ULL) ? ({v0}) : ({v1});"));
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn emit_assign(
        &mut self,
        lhs: &LValue,
        rhs: &Expr,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let sig = FlatSigId(lhs.signal().0);
        let dst_w = self.flat.signal(sig).width;
        if dst_w == 0 {
            return Ok(());
        }
        let Some(dst) = dst_map.get(&sig) else {
            return Ok(());
        };
        if let Some(&ua) = self.unpacked_arrays.get(&sig) {
            let dst = dst.clone();
            match *lhs {
                LValue::Whole { .. } => {
                    let Expr::Const(c) = rhs else {
                        return Err(SimError::new(
                            "non-constant whole write to unpacked array register",
                        ));
                    };
                    let vals: Vec<String> = (0..ua.count)
                        .map(|i| emit_const(&extract_const_slice(c, i * ua.elem_w, ua.elem_w)))
                        .collect();
                    if vals.iter().all(|v| v == &vals[0]) {
                        self.line(&format!("{dst}.fill({});", vals[0]));
                    } else if self.is_gpu() {
                        self.line(&format!(
                            "{dst} = std::array<{}, {}>{{{}}};",
                            cpp_type(ua.elem_w),
                            ua.count,
                            vals.join(", ")
                        ));
                    } else {
                        self.line(&format!("{dst} = {{{}}};", vals.join(", ")));
                    }
                    return Ok(());
                }
                LValue::Slice { lo, width, .. } => {
                    if width == 0 {
                        return Ok(());
                    }
                    let e_first = lo / ua.elem_w;
                    let e_last = (lo + width - 1) / ua.elem_w;
                    if e_first == e_last {
                        let rhs_s = self.emit_expr(rhs, read_scope)?;
                        let fl = lo % ua.elem_w;
                        if fl == 0 && width == ua.elem_w {
                            let val = mask_expr(&rhs_s, rhs.width(), ua.elem_w);
                            self.line(&format!("{dst}[{e_first}] = {val};"));
                        } else if ua.elem_w <= 64
                            && !(self.is_gpu() && gpu::gpu_arr_uses_proxy(ua.elem_w, ua.count))
                        {
                            let stmt = self.emit_set_slice_stmt(
                                &format!("{dst}[{e_first}]"),
                                ua.elem_w,
                                fl,
                                width,
                                &rhs_s,
                                rhs.width(),
                            );
                            self.line(&stmt);
                        } else {
                            self.line(&format!(
                                "neo_sim::set_slice_in_place<{}, {fl}, {width}>({dst}[{e_first}], {rhs_s});",
                                ua.elem_w
                            ));
                        }
                        return Ok(());
                    }
                    let Expr::Const(c) = rhs else {
                        return Err(SimError::new(
                            "cross-element non-constant slice write to unpacked array register",
                        ));
                    };
                    for e in e_first..=e_last {
                        let e_lo = lo.max(e * ua.elem_w);
                        let e_hi = (lo + width - 1).min((e + 1) * ua.elem_w - 1);
                        let fl = e_lo - e * ua.elem_w;
                        let fw = e_hi - e_lo + 1;
                        let val_s = emit_const(&extract_const_slice(c, e_lo - lo, fw));
                        if fl == 0 && fw == ua.elem_w {
                            self.line(&format!("{dst}[{e}] = {val_s};"));
                        } else {
                            self.line(&format!(
                                "neo_sim::set_slice_in_place<{}, {fl}, {fw}>({dst}[{e}], {val_s});",
                                ua.elem_w
                            ));
                        }
                    }
                    return Ok(());
                }
            }
        }
        let rhs_s = self.emit_expr(rhs, read_scope)?;
        match *lhs {
            LValue::Whole { .. } => {
                let val = mask_expr(&rhs_s, rhs.width(), dst_w);
                self.line(&format!("{dst} = {val};"));
            }
            LValue::Slice { lo, width, .. } => {
                if width == 0 {
                    return Ok(());
                }
                if lo == 0 && width == dst_w {
                    let val = mask_expr(&rhs_s, rhs.width(), dst_w);
                    self.line(&format!("{dst} = {val};"));
                } else {
                    let stmt =
                        self.emit_set_slice_stmt(dst, dst_w, lo, width, &rhs_s, rhs.width());
                    self.line(&stmt);
                }
            }
        }
        Ok(())
    }

    fn read_packed_slice(
        &self,
        sig: FlatSigId,
        total_w: u32,
        lo: u32,
        width: u32,
        scope: &ReadScope<'_>,
    ) -> String {
        if let Some(&ua) = self.unpacked_arrays.get(&sig) {
            let base_s = self.read_sig(sig, scope);
            let ei = lo / ua.elem_w;
            let fl = lo % ua.elem_w;
            if fl == 0 && width == ua.elem_w {
                if self.is_gpu() && gpu::gpu_arr_uses_proxy(ua.elem_w, ua.count) {
                    format!("static_cast<{}>({base_s}[{ei}])", cpp_type(ua.elem_w))
                } else {
                    format!("{base_s}[{ei}]")
                }
            } else {
                self.emit_slice_expr(&format!("{base_s}[{ei}]"), true, ua.elem_w, fl + width - 1, fl)
            }
        } else if lo == 0 && width == total_w {
            self.read_sig(sig, scope)
        } else {
            let base_s = self.read_sig_for_slice(sig, scope);
            self.emit_slice_expr(&base_s, true, total_w, lo + width - 1, lo)
        }
    }

    fn read_sig_for_slice(&self, sig: FlatSigId, scope: &ReadScope<'_>) -> String {
        if self.is_gpu() && !self.unpacked_arrays.contains_key(&sig) && self.flat.signal(sig).width > 64 {
            match scope {
                ReadScope::PureLocal { locals } => {
                    if !locals.contains_key(&sig)
                        && !self.analyzed.ring_output_regs.contains_key(&sig)
                        && self.flat.signal(sig).kind == SignalKind::Reg
                    {
                        return format!("_tile->r_{}.at(_lane)", self.sig_names[sig.0 as usize]);
                    }
                }
                ReadScope::Member { overrides, .. } => {
                    if let Some(ov) = overrides.get(&sig) {
                        if let Some(slot_expr) = ov.strip_suffix(".read()")
                            && slot_expr.starts_with("_tile->")
                        {
                            return slot_expr.to_string();
                        }
                        return ov.clone();
                    }
                    if !self.analyzed.ring_output_regs.contains_key(&sig) {
                        let fs = self.flat.signal(sig);
                        if fs.kind == SignalKind::Reg {
                            return format!("_tile->r_{}.at(_lane)", self.sig_names[sig.0 as usize]);
                        }
                        if fs.kind == SignalKind::Wire
                            && self.cached_state_wire_set.contains(&sig)
                            && !self.cached_wire_is_local(sig)
                        {
                            return format!("_tile->c_{}.at(_lane)", self.sig_names[sig.0 as usize]);
                        }
                    }
                }
            }
        }
        self.read_sig(sig, scope)
    }

    pub(crate) fn read_sig(&self, sig: FlatSigId, scope: &ReadScope<'_>) -> String {
        match scope {
            ReadScope::PureLocal { locals } => {
                if let Some(name) = locals.get(&sig) {
                    name.clone()
                } else {
                    let fs = self.flat.signal(sig);
                    match fs.kind {
                        SignalKind::PortInput => self.port_input_expr(sig),
                        SignalKind::PortOutput => self.port_output_expr(sig),
                        SignalKind::Reg => self.reg_read_expr(sig),
                        SignalKind::Wire => format!("w_{}", self.sig_names[sig.0 as usize]),
                    }
                }
            }
            ReadScope::Member {
                overrides,
                ring_elem_overrides,
            } => {
                if let Some(ov) = overrides.get(&sig) {
                    return ov.clone();
                }
                if let Some(&(island_id, slot)) = self.analyzed.ring_output_regs.get(&sig) {
                    if let Some(ring_expr) = ring_elem_overrides.get(&island_id) {
                        return format!("{ring_expr}.o{slot}");
                    }
                    if self.is_gpu() {
                        return format!(
                            "_tile->pipe_ring_{island_id}.get_o{slot}(_tile->pipe_head_{island_id}.v[_lane], _lane)"
                        );
                    }
                    if self.part_ctx != PartitionEmitMode::None
                        && let Some(pp) = self.active_partition_plan
                        && pp.boundary_islands.contains(&island_id)
                        && let Some(&k) = pp.island_owner.get(&island_id)
                    {
                        let bank = match self.part_ctx {
                            PartitionEmitMode::Serial => "parity_",
                            PartitionEmitMode::ParallelStep { .. } => "_cur",
                            PartitionEmitMode::ParallelPostOut { .. } => "_nxt",
                            PartitionEmitMode::None => unreachable!(),
                        };
                        return format!(
                            "boundary_[{bank}].p{k}.pipe_out_{island_id}.o{slot}"
                        );
                    }
                    let ring = self.pipe_ring_expr(island_id);
                    let head = self.pipe_head_expr(island_id);
                    return format!("{ring}[{head}].o{slot}");
                }
                let fs = self.flat.signal(sig);
                match fs.kind {
                    SignalKind::PortInput => self.port_input_expr(sig),
                    SignalKind::PortOutput => self.port_output_expr(sig),
                    SignalKind::Reg => self.reg_read_expr(sig),
                    SignalKind::Wire => {
                        if self.cached_state_wire_set.contains(&sig) {
                            self.cached_wire_read_expr(sig)
                        } else {
                            format!("w_{}", self.sig_names[sig.0 as usize])
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn emit_expr(&self, expr: &Expr, scope: &ReadScope<'_>) -> Result<String, SimError> {
        let w = expr.width();
        if w == 0 {
            return Ok("uint8_t(0)".to_string());
        }
        Ok(match expr {
            Expr::Const(c) => emit_const(c),
            Expr::Signal { id, .. } => self.read_sig(FlatSigId(id.0), scope),
            Expr::Unary { op, operand, width } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                if ow <= 64 {
                    match op {
                        UnaryOp::BitNot if *width <= 64 && ow == *width => {
                            let ty = cpp_type(*width);
                            let uty = if *width <= 32 { "uint32_t" } else { "uint64_t" };
                            if is_exact_storage_w(*width) {
                                if ty == uty {
                                    format!("(~{uty}({a}))")
                                } else {
                                    format!("{ty}(~{uty}({a}))")
                                }
                            } else {
                                format!("{ty}({uty}({a}) ^ {})", mask_lit_u64(*width))
                            }
                        }
                        UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                        UnaryOp::LogNot => format!("uint8_t(({a}) == 0)"),
                        UnaryOp::RedOr => format!("uint8_t(({a}) != 0)"),
                        UnaryOp::RedAnd => format!("neo_sim::red_and<{ow}>({a})"),
                        UnaryOp::RedXor => format!("neo_sim::red_xor<{ow}>({a})"),
                    }
                } else {
                    match op {
                        UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                        UnaryOp::LogNot => format!("neo_sim::log_not<{ow}>({a})"),
                        UnaryOp::RedAnd => format!("neo_sim::red_and<{ow}>({a})"),
                        UnaryOp::RedOr => format!("neo_sim::red_or<{ow}>({a})"),
                        UnaryOp::RedXor => format!("neo_sim::red_xor<{ow}>({a})"),
                    }
                }
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                if *op == BinaryOp::BitOr
                    && let Some(oh) = match_select_onehot(expr)
                {
                    let mask_slice =
                        self.read_packed_slice(oh.mask_sig, oh.mask_w, oh.mask_lo, oh.count, scope);
                    let guaranteed = self.guaranteed_onehot.contains(&oh.mask_sig);
                    if let Some(&ua) = self.unpacked_arrays.get(&oh.base_sig) {
                        let base_s = self.read_sig(oh.base_sig, scope);
                        return Ok(format!(
                            "neo_sim::select_onehot_array<{}, {}, {}, {}, {}, {guaranteed}>({base_s}, static_cast<uint64_t>({mask_slice}))",
                            ua.elem_w, oh.base_lo, oh.stride, oh.elem_w, oh.count
                        ));
                    }
                    if oh.elem_w == 1 && oh.stride == 1 && oh.count <= 64 {
                        let base_s = if oh.base_lo == 0 && oh.count == oh.base_w {
                            self.read_sig(oh.base_sig, scope)
                        } else {
                            self.read_sig_for_slice(oh.base_sig, scope)
                        };
                        let base_slice = self.emit_slice_expr(
                            &base_s,
                            true,
                            oh.base_w,
                            oh.base_lo + oh.count - 1,
                            oh.base_lo,
                        );
                        return Ok(format!(
                            "uint8_t((static_cast<uint64_t>({base_slice}) & static_cast<uint64_t>({mask_slice})) != 0)"
                        ));
                    }
                    let base_s = self.read_sig_for_slice(oh.base_sig, scope);
                    return Ok(format!(
                        "neo_sim::select_onehot_strided<{}, {}, {}, {}, {}, {guaranteed}>({base_s}, static_cast<uint64_t>({mask_slice}))",
                        oh.base_w, oh.base_lo, oh.stride, oh.elem_w, oh.count
                    ));
                }
                let lw = lhs.width();
                let rw = rhs.width();
                if lw == 0 {
                    return Ok(match op {
                        BinaryOp::Eq
                        | BinaryOp::ULte
                        | BinaryOp::UGte
                        | BinaryOp::SLte
                        | BinaryOp::SGte => "uint8_t(1)".to_string(),
                        _ => "uint8_t(0)".to_string(),
                    });
                }
                if matches!(
                    op,
                    BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Add
                ) && *width > 0
                    && lw == *width
                    && rw == *width
                    && (matches!(
                        lhs.as_ref(),
                        Expr::Binary {
                            op: lo,
                            width: lbw,
                            ..
                        } if lo == op && lbw == width
                    ) || matches!(
                        rhs.as_ref(),
                        Expr::Binary {
                            op: ro,
                            width: rbw,
                            ..
                        } if ro == op && rbw == width
                    ))
                {
                    let mut leaves: Vec<&Expr> = Vec::with_capacity(8);
                    let mut stack: Vec<&Expr> = Vec::with_capacity(8);
                    stack.push(rhs.as_ref());
                    stack.push(lhs.as_ref());
                    while let Some(cur) = stack.pop() {
                        if let Expr::Binary {
                            op: cop,
                            lhs: cl,
                            rhs: cr,
                            width: cw,
                        } = cur
                            && cop == op
                            && cw == width
                            && cl.width() == *width
                            && cr.width() == *width
                            && !(*cop == BinaryOp::BitOr && match_select_onehot(cur).is_some())
                        {
                            stack.push(cr.as_ref());
                            stack.push(cl.as_ref());
                        } else {
                            leaves.push(cur);
                        }
                    }
                    let mut rendered = Vec::with_capacity(leaves.len());
                    for leaf in leaves {
                        rendered.push(self.emit_expr(leaf, scope)?);
                    }
                    if *width <= 64 {
                        let uty = if *width <= 32 { "uint32_t" } else { "uint64_t" };
                        let dty = cpp_type(*width);
                        let op_str = match op {
                            BinaryOp::BitAnd => " & ",
                            BinaryOp::BitOr => " | ",
                            BinaryOp::BitXor => " ^ ",
                            BinaryOp::Add => " + ",
                            _ => unreachable!(),
                        };
                        let mut joined = String::with_capacity(rendered.len() * 12);
                        for (i, r) in rendered.iter().enumerate() {
                            if i > 0 {
                                joined.push_str(op_str);
                            }
                            joined.push_str(uty);
                            joined.push('(');
                            joined.push_str(r);
                            joined.push(')');
                        }
                        return Ok(match op {
                            BinaryOp::Add if !is_exact_storage_w(*width) => {
                                format!("{dty}(({joined}) & {})", mask_lit_u64(*width))
                            }
                            _ if dty == uty => format!("({joined})"),
                            _ => format!("{dty}({joined})"),
                        });
                    } else {
                        let helper = match op {
                            BinaryOp::BitAnd => "neo_sim::bit_and",
                            BinaryOp::BitOr => "neo_sim::bit_or",
                            BinaryOp::BitXor => "neo_sim::bit_xor",
                            BinaryOp::Add => "neo_sim::add",
                            _ => unreachable!(),
                        };
                        let mut cur = rendered;
                        while cur.len() > 1 {
                            let mut next = Vec::with_capacity(cur.len().div_ceil(2));
                            let mut it = cur.into_iter();
                            while let Some(a) = it.next() {
                                if let Some(b) = it.next() {
                                    next.push(format!("{helper}<{width}>({a}, {b})"));
                                } else {
                                    next.push(a);
                                }
                            }
                            cur = next;
                        }
                        return Ok(cur.pop().unwrap());
                    }
                }
                let l = self.emit_expr(lhs, scope)?;
                let r = self.emit_expr(rhs, scope)?;
                let direct_ok = *width <= 64 && lw <= *width && rw <= *width;
                let uty = if *width <= 32 { "uint32_t" } else { "uint64_t" };
                let dty = cpp_type(*width);
                match op {
                    BinaryOp::BitAnd => {
                        if direct_ok {
                            if dty == uty {
                                format!("({uty}({l}) & {uty}({r}))")
                            } else {
                                format!("{dty}({uty}({l}) & {uty}({r}))")
                            }
                        } else {
                            format!("neo_sim::bit_and<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::BitOr => {
                        if direct_ok {
                            if dty == uty {
                                format!("({uty}({l}) | {uty}({r}))")
                            } else {
                                format!("{dty}({uty}({l}) | {uty}({r}))")
                            }
                        } else {
                            format!("neo_sim::bit_or<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::BitXor => {
                        if direct_ok {
                            if dty == uty {
                                format!("({uty}({l}) ^ {uty}({r}))")
                            } else {
                                format!("{dty}({uty}({l}) ^ {uty}({r}))")
                            }
                        } else {
                            format!("neo_sim::bit_xor<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::Add => {
                        if direct_ok {
                            if is_exact_storage_w(*width) {
                                if dty == uty {
                                    format!("({uty}({l}) + {uty}({r}))")
                                } else {
                                    format!("{dty}({uty}({l}) + {uty}({r}))")
                                }
                            } else {
                                format!("{dty}(({uty}({l}) + {uty}({r})) & {})", mask_lit_u64(*width))
                            }
                        } else {
                            format!("neo_sim::add<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::Sub => {
                        if direct_ok {
                            if is_exact_storage_w(*width) {
                                if dty == uty {
                                    format!("({uty}({l}) - {uty}({r}))")
                                } else {
                                    format!("{dty}({uty}({l}) - {uty}({r}))")
                                }
                            } else {
                                format!("{dty}(({uty}({l}) - {uty}({r})) & {})", mask_lit_u64(*width))
                            }
                        } else {
                            format!("neo_sim::sub<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::Mul => format!("neo_sim::mul<{width}>({l}, {r})"),
                    BinaryOp::Div => format!("neo_sim::udiv<{width}>({l}, {r})"),
                    BinaryOp::Rem => format!("neo_sim::urem<{width}>({l}, {r})"),
                    BinaryOp::Shl => {
                        if rw == 0 {
                            l
                        } else {
                            format!("neo_sim::shl<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::LShr => {
                        if rw == 0 {
                            l
                        } else {
                            format!("neo_sim::lshr<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::AShr => {
                        if rw == 0 {
                            l
                        } else {
                            format!("neo_sim::ashr<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::Eq => format!("uint8_t(({l}) == ({r}))"),
                    BinaryOp::Neq => format!("uint8_t(({l}) != ({r}))"),
                    BinaryOp::ULt => format!("uint8_t(({l}) < ({r}))"),
                    BinaryOp::ULte => format!("uint8_t(({l}) <= ({r}))"),
                    BinaryOp::UGt => format!("uint8_t(({l}) > ({r}))"),
                    BinaryOp::UGte => format!("uint8_t(({l}) >= ({r}))"),
                    BinaryOp::SLt => format!("neo_sim::slt<{lw}>({l}, {r})"),
                    BinaryOp::SLte => format!("neo_sim::slte<{lw}>({l}, {r})"),
                    BinaryOp::SGt => format!("neo_sim::sgt<{lw}>({l}, {r})"),
                    BinaryOp::SGte => format!("neo_sim::sgte<{lw}>({l}, {r})"),
                }
            }
            Expr::Slice { operand, hi, lo } => {
                let sw = hi - lo + 1;
                if let Expr::Signal { id, .. } = operand.as_ref() {
                    let sig = FlatSigId(id.0);
                    if let Some(&ua) = self.unpacked_arrays.get(&sig) {
                        let base_s = self.read_sig(sig, scope);
                        let ei = *lo / ua.elem_w;
                        let fl = *lo % ua.elem_w;
                        return Ok(if fl == 0 && sw == ua.elem_w {
                            if self.is_gpu() && gpu::gpu_arr_uses_proxy(ua.elem_w, ua.count) {
                                format!("static_cast<{}>({base_s}[{ei}])", cpp_type(ua.elem_w))
                            } else {
                                format!("{base_s}[{ei}]")
                            }
                        } else {
                            self.emit_slice_expr(
                                &format!("{base_s}[{ei}]"),
                                true,
                                ua.elem_w,
                                fl + sw - 1,
                                fl,
                            )
                        });
                    }
                }
                let ow = operand.width();
                let a = if (*lo != 0 || sw != ow)
                    && let Expr::Signal { id, .. } = operand.as_ref()
                {
                    self.read_sig_for_slice(FlatSigId(id.0), scope)
                } else {
                    self.emit_expr(operand, scope)?
                };
                let is_lval = matches!(operand.as_ref(), Expr::Signal { .. });
                self.emit_slice_expr(&a, is_lval, ow, *hi, *lo)
            }
            Expr::Concat { parts, width } => {
                if let Some(m) = match_highest_one(expr) {
                    let op_w = m.operand.width();
                    let op_s = if m.width < op_w
                        && let Expr::Signal { id, .. } = m.operand
                    {
                        self.read_sig_for_slice(FlatSigId(id.0), scope)
                    } else {
                        self.emit_expr(m.operand, scope)?
                    };
                    let is_lval = matches!(m.operand, Expr::Signal { .. });
                    let sub_s = self.emit_slice_expr(&op_s, is_lval, op_w, m.lo + m.width - 1, m.lo);
                    return Ok(format!(
                        "neo_sim::highest_one<{width}>(static_cast<uint64_t>({sub_s}))"
                    ));
                }
                if let Some(m) = match_bitreverse(expr) {
                    let op_w = m.operand.width();
                    let op_s = if m.width < op_w
                        && let Expr::Signal { id, .. } = m.operand
                    {
                        self.read_sig_for_slice(FlatSigId(id.0), scope)
                    } else {
                        self.emit_expr(m.operand, scope)?
                    };
                    let is_lval = matches!(m.operand, Expr::Signal { .. });
                    let sub_s = self.emit_slice_expr(&op_s, is_lval, op_w, m.lo + m.width - 1, m.lo);
                    return Ok(format!(
                        "neo_sim::bitreverse<{width}>(static_cast<uint64_t>({sub_s}))"
                    ));
                }
                // Parts are MSB-first; build LSB-up via `set_slice` or fast scalar shifts!
                let non_zero: Vec<&Expr> = parts.iter().filter(|p| p.width() > 0).collect();
                if non_zero.is_empty() {
                    format!("{}()", cpp_type(*width))
                } else if non_zero.len() == 1 {
                    let p = self.emit_expr(non_zero[0], scope)?;
                    mask_expr(&p, non_zero[0].width(), *width)
                } else if *width <= 128 {
                    let dst_ty = cpp_type(*width);
                    let mut terms = Vec::with_capacity(non_zero.len());
                    let mut shift = *width;
                    for p in &non_zero {
                        let pw = p.width();
                        shift -= pw;
                        let pe = self.emit_expr(p, scope)?;
                        if shift == 0 {
                            terms.push(format!("static_cast<{dst_ty}>({pe})"));
                        } else {
                            terms.push(format!("(static_cast<{dst_ty}>({pe}) << {shift})"));
                        }
                    }
                    format!("static_cast<{dst_ty}>({})", terms.join(" | "))
                } else {
                    // Wide >128-bit concat via lambda assembling `BitVec<W>`.
                    let mut body = format!("[&]() noexcept {{ {} _c{{}}; ", cpp_type(*width));
                    let mut shift = *width;
                    for p in &non_zero {
                        let pw = p.width();
                        shift -= pw;
                        let pe = self.emit_expr(p, scope)?;
                        let stmt = self.emit_set_slice_stmt("_c", *width, shift, pw, &pe, pw);
                        body.push_str(&stmt);
                        body.push(' ');
                    }
                    body.push_str("return _c; }()");
                    body
                }
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                format!("neo_sim::repeat<{ow}, {count}, {width}>({a})")
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                if ow <= 64 && *width <= 64 {
                    mask_expr(&a, ow, *width)
                } else {
                    format!("neo_sim::zext<{ow}, {width}>({a})")
                }
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                format!("neo_sim::sext<{ow}, {width}>({a})")
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                width,
            } => {
                if let Some(pe) = match_priority_encode(expr) {
                    let op_w = pe.operand.width();
                    let sub_w = pe.end - pe.lo;
                    let op_s = if (pe.lo != 0 || pe.end != op_w)
                        && let Expr::Signal { id, .. } = pe.operand
                    {
                        self.read_sig_for_slice(FlatSigId(id.0), scope)
                    } else {
                        self.emit_expr(pe.operand, scope)?
                    };
                    let is_lval = matches!(pe.operand, Expr::Signal { .. });
                    let sub_s = self.emit_slice_expr(&op_s, is_lval, op_w, pe.end - 1, pe.lo);
                    return Ok(match pe.kind {
                        PriorityKind::Valid => {
                            format!("uint8_t(static_cast<uint64_t>({sub_s}) != 0)")
                        }
                        PriorityKind::Index { base_val } => format!(
                            "neo_sim::priority_index<{sub_w}, {width}, {base_val}>(static_cast<uint64_t>({sub_s}))"
                        ),
                        PriorityKind::Option { base_val } => format!(
                            "neo_sim::priority_option<{sub_w}, {width}, {base_val}>(static_cast<uint64_t>({sub_s}))"
                        ),
                    });
                }
                if matches!(else_val.as_ref(), Expr::Mux { .. }) {
                    let mut arms: Vec<(&Expr, &Expr)> = vec![(cond.as_ref(), then_val.as_ref())];
                    let mut cur = else_val.as_ref();
                    while let Expr::Mux {
                        cond: nc,
                        then_val: nt,
                        else_val: ne,
                        width: nw,
                    } = cur
                    {
                        if *nw != *width || match_priority_encode(cur).is_some() {
                            break;
                        }
                        arms.push((nc.as_ref(), nt.as_ref()));
                        cur = ne.as_ref();
                    }
                    let ty = cpp_type(*width);
                    let mut rendered_arms = Vec::with_capacity(arms.len());
                    for (ac, at) in arms {
                        let c = self.emit_expr(ac, scope)?;
                        let c_bool = to_bool_expr(&c, ac.width());
                        let t = self.emit_expr(at, scope)?;
                        rendered_arms.push((c_bool, t));
                    }
                    let mut acc = self.emit_expr(cur, scope)?;
                    if rendered_arms.len() >= 8 {
                        let mut body = format!("[&]() noexcept -> {ty} {{ ");
                        for (c_bool, t) in rendered_arms {
                            let _ = write!(body, "if ({c_bool}) return static_cast<{ty}>({t}); ");
                        }
                        let _ = write!(body, "return static_cast<{ty}>({acc}); }}()");
                        body
                    } else {
                        for (c_bool, t) in rendered_arms.into_iter().rev() {
                            acc = format!(
                                "(({c_bool}) ? static_cast<{ty}>({t}) : static_cast<{ty}>({acc}))"
                            );
                        }
                        acc
                    }
                } else {
                    let c = self.emit_expr(cond, scope)?;
                    let c_bool = to_bool_expr(&c, cond.width());
                    let t = self.emit_expr(then_val, scope)?;
                    let e = self.emit_expr(else_val, scope)?;
                    let ty = cpp_type(*width);
                    format!("(({c_bool}) ? static_cast<{ty}>({t}) : static_cast<{ty}>({e}))")
                }
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => {
                if elements.is_empty() {
                    format!("{}()", cpp_type(*width))
                } else if elements.len() == 1 && !default_zero {
                    self.emit_expr(&elements[0], scope)?
                } else if index.width() <= 64
                    && let Some(ss) = match_strided_select(elements, *width)
                {
                    let idx_s = self.emit_expr(index, scope)?;
                    let exact_pow2 = index.width() < 32 && ss.count == (1u32 << index.width());
                    if let Some(&ua) = self.unpacked_arrays.get(&ss.sig) {
                        let base_s = self.read_sig(ss.sig, scope);
                        format!(
                            "neo_sim::select_array<{}, {}, {}, {}, {}, {}, {}>({base_s}, static_cast<uint64_t>({idx_s}))",
                            ua.elem_w, ss.base_lo, ss.stride, ss.elem_w, ss.count, default_zero, exact_pow2
                        )
                    } else {
                        let base_s = self.read_sig_for_slice(ss.sig, scope);
                        format!(
                            "neo_sim::select_strided<{}, {}, {}, {}, {}, {}, {}>({base_s}, static_cast<uint64_t>({idx_s}))",
                            ss.base_w, ss.base_lo, ss.stride, ss.elem_w, ss.count, default_zero, exact_pow2
                        )
                    }
                } else {
                    let idx_e = self.emit_expr(index, scope)?;
                    let ty = cpp_type(*width);
                    let mut body = format!("[&]() noexcept -> {ty} {{ switch ({idx_e}) {{ ");
                    for (i, el) in elements.iter().enumerate() {
                        let ee = self.emit_expr(el, scope)?;
                        let _ = write!(body, "case {i}ULL: return {ee}; ");
                    }
                    if *default_zero {
                        let _ = write!(body, "default: return {ty}{{}}; ");
                    } else {
                        let last = self.emit_expr(elements.last().unwrap(), scope)?;
                        let _ = write!(body, "default: return {last}; ");
                    }
                    body.push_str("} }()");
                    body
                }
            }
        })
    }

    pub(crate) fn emit_trace_methods(&mut self, domains: &[ClockDomainAnalysis]) -> Result<(), SimError> {
        self.emit_trace_section(domains, true)
    }

    pub(crate) fn emit_trace_header_decls(&mut self, domains: &[ClockDomainAnalysis]) -> Result<(), SimError> {
        self.emit_trace_section(domains, false)
    }

    fn emit_trace_section(
        &mut self,
        domains: &[ClockDomainAnalysis],
        inline_bodies: bool,
    ) -> Result<(), SimError> {
        let traced_u32: Vec<u32> = self.traced_signals.iter().map(|s| s.0).collect();
        let header = trace::build_header(self.flat, &traced_u32, self.options.fuse_pipelines);
        let header_json = serde_json::to_string(&header)
            .map_err(|e| SimError::new(format!("failed to serialize .neowave header: {e}")))?;

        self.line("// --- Waveform tracing (.neowave & .vcd) + time-travel state snapshots ---");
        self.line("bool trace_enabled = true;");
        self.line("uint64_t trace_cycle = 0;");
        self.line(&format!(
            "static constexpr size_t NUM_TRACED = {};",
            self.traced_signals.len()
        ));
        self.blank();

        if inline_bodies {
            // Embedded .neowave header JSON (line 1 of every .neowave file).
            self.line("static const char* neowave_header_json() noexcept {");
            self.indent += 1;
            self.line(&format!("return R\"NEOWAVE({header_json})NEOWAVE\";"));
            self.indent -= 1;
            self.line("}");
            self.blank();
        } else {
            self.line("static const char* neowave_header_json() noexcept;");
            self.blank();
        }

        // Snapshots include RAM contents and synchronous read outputs.
        self.line("struct StateSnapshot {");
        self.indent += 1;
        for i in 0..self.flat.memories.len() {
            self.line(&format!("Memory_{i} ram_{i};"));
        }
        for p in self.data_inputs.clone() {
            let ident = cpp_ident(&p.name);
            self.line(&format!("{} in_{ident} = {{}};", cpp_type(p.width)));
        }
        for (ident, _) in self.unique_reset_ports() {
            self.line(&format!("uint8_t rst_{ident} = 0;"));
        }
        for dom in domains {
            for &r in &dom.stateful_regs {
                let w = self.flat.signal(r).width;
                let sname = &self.sig_names[r.0 as usize];
                self.line(&format!("{} r_{sname} = {{}};", cpp_type(w)));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "PipeOut_{} pipe_ring_{}[{}] = {{}};",
                    isl.id, isl.id, isl.depth
                ));
                self.line(&format!("uint32_t pipe_head_{} = 0;", isl.id));
            }
        }
        self.line("uint64_t trace_cycle = 0;");
        self.indent -= 1;
        self.line("};");
        self.blank();

        if !inline_bodies {
            self.line("StateSnapshot snapshot_state() const noexcept;");
            self.line("void restore_state(const StateSnapshot& s) noexcept;");
            self.line("void read_traced_hex(std::vector<std::string>& out) const;");
            self.line("void read_traced_bin(std::vector<std::string>& out) const;");
            self.line("bool open_neowave(const char* path);");
            self.line("void close_neowave();");
            self.line("bool open_vcd(const char* path);");
            self.line("void close_vcd();");
            self.line("void trace_record(const char* clk_name, bool rst_active);");
            self.line("void emit_vcd_entry_(size_t idx, const std::string& bin);");
            return Ok(());
        }

        self.line("StateSnapshot snapshot_state() const noexcept {");
        self.indent += 1;
        self.emit_trace_snapshot_state_body(domains);
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line("void restore_state(const StateSnapshot& s) noexcept {");
        self.indent += 1;
        self.emit_trace_restore_state_body(domains);
        self.indent -= 1;
        self.line("}");
        self.blank();

        let traced_exprs = self.collect_traced_exprs();

        // `read_traced_hex(out)`
        self.line("void read_traced_hex(std::vector<std::string>& out) const {");
        self.indent += 1;
        self.emit_trace_read_traced_body(&traced_exprs, "to_hex_into");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // `read_traced_bin(out)`
        self.line("void read_traced_bin(std::vector<std::string>& out) const {");
        self.indent += 1;
        self.emit_trace_read_traced_body(&traced_exprs, "to_bin_into");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // `open_neowave` / `close_neowave`
        self.line("bool open_neowave(const char* path) {");
        self.indent += 1;
        self.emit_trace_open_neowave_body();
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line("void close_neowave() {");
        self.indent += 1;
        self.emit_trace_close_neowave_body();
        self.indent -= 1;
        self.line("}");
        self.blank();

        let vcd_codes: Vec<String> = (0..self.traced_signals.len()).map(trace::vcd_id).collect();
        let vcd_widths: Vec<u32> = self
            .traced_signals
            .iter()
            .map(|&s| self.flat.signal(s).width)
            .collect();
        let vcd_defs = trace::format_vcd_definitions(&header);

        // `open_vcd` / `close_vcd`
        self.line("bool open_vcd(const char* path) {");
        self.indent += 1;
        self.emit_trace_open_vcd_body(&vcd_defs);
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line("void close_vcd() {");
        self.indent += 1;
        self.emit_trace_close_vcd_body();
        self.indent -= 1;
        self.line("}");
        self.blank();

        // `trace_record(clk_name, rst_active)`
        self.line("void trace_record(const char* clk_name, bool rst_active) {");
        self.indent += 1;
        self.emit_trace_record_body();
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Private-ish helper for VCD entry formatting.
        self.line("void emit_vcd_entry_(size_t idx, const std::string& bin) {");
        self.indent += 1;
        self.emit_trace_emit_vcd_entry_body(&vcd_codes, &vcd_widths);
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    pub(crate) fn emit_trace_out_of_line_defs(
        &self,
        domains: &[ClockDomainAnalysis],
    ) -> Result<Vec<(String, String)>, SimError> {
        let traced_u32: Vec<u32> = self.traced_signals.iter().map(|s| s.0).collect();
        let header = trace::build_header(self.flat, &traced_u32, self.options.fuse_pipelines);
        let header_json = serde_json::to_string(&header)
            .map_err(|e| SimError::new(format!("failed to serialize .neowave header: {e}")))?;
        let cls = &self.class_name;
        let traced_exprs = self.collect_traced_exprs();
        let vcd_codes: Vec<String> = (0..self.traced_signals.len()).map(trace::vcd_id).collect();
        let vcd_widths: Vec<u32> = self
            .traced_signals
            .iter()
            .map(|&s| self.flat.signal(s).width)
            .collect();
        let vcd_defs = trace::format_vcd_definitions(&header);

        let mut defs: Vec<(String, String)> = Vec::new();
        let mut push_fn = |name: &str, sig: &str, build: &mut dyn FnMut(&mut Self)| {
            let mut sub = CppEmitter::sub(self.shared, 0);
            sub.line(&format!("{sig} {{"));
            sub.indent += 1;
            build(&mut sub);
            sub.indent -= 1;
            sub.line("}");
            defs.push((name.to_string(), sub.out));
        };

        push_fn(
            "neowave_header_json",
            &format!("const char* {cls}::neowave_header_json() noexcept"),
            &mut |sub| {
                sub.line(&format!("return R\"NEOWAVE({header_json})NEOWAVE\";"));
            },
        );
        push_fn(
            "snapshot_state",
            &format!("{cls}::StateSnapshot {cls}::snapshot_state() const noexcept"),
            &mut |sub| sub.emit_trace_snapshot_state_body(domains),
        );
        push_fn(
            "restore_state",
            &format!("void {cls}::restore_state(const StateSnapshot& s) noexcept"),
            &mut |sub| sub.emit_trace_restore_state_body(domains),
        );
        push_fn(
            "read_traced_hex",
            &format!("void {cls}::read_traced_hex(std::vector<std::string>& out) const"),
            &mut |sub| sub.emit_trace_read_traced_body(&traced_exprs, "to_hex_into"),
        );
        push_fn(
            "read_traced_bin",
            &format!("void {cls}::read_traced_bin(std::vector<std::string>& out) const"),
            &mut |sub| sub.emit_trace_read_traced_body(&traced_exprs, "to_bin_into"),
        );
        push_fn(
            "open_neowave",
            &format!("bool {cls}::open_neowave(const char* path)"),
            &mut |sub| sub.emit_trace_open_neowave_body(),
        );
        push_fn(
            "close_neowave",
            &format!("void {cls}::close_neowave()"),
            &mut |sub| sub.emit_trace_close_neowave_body(),
        );
        push_fn(
            "open_vcd",
            &format!("bool {cls}::open_vcd(const char* path)"),
            &mut |sub| sub.emit_trace_open_vcd_body(&vcd_defs),
        );
        push_fn(
            "close_vcd",
            &format!("void {cls}::close_vcd()"),
            &mut |sub| sub.emit_trace_close_vcd_body(),
        );
        push_fn(
            "trace_record",
            &format!("void {cls}::trace_record(const char* clk_name, bool rst_active)"),
            &mut |sub| sub.emit_trace_record_body(),
        );
        push_fn(
            "emit_vcd_entry_",
            &format!("void {cls}::emit_vcd_entry_(size_t idx, const std::string& bin)"),
            &mut |sub| sub.emit_trace_emit_vcd_entry_body(&vcd_codes, &vcd_widths),
        );

        Ok(defs)
    }

    fn collect_traced_exprs(&self) -> Vec<(u32, String)> {
        self.traced_signals
            .iter()
            .map(|&sig| {
                let fs = self.flat.signal(sig);
                let expr =
                    if let Some(&(island_id, slot)) = self.analyzed.ring_output_regs.get(&sig) {
                        format!("pipe_ring_{island_id}[pipe_head_{island_id}].o{slot}")
                    } else {
                        match fs.kind {
                            SignalKind::PortInput | SignalKind::PortOutput => cpp_ident(&fs.name),
                            SignalKind::Reg => format!("r_{}", self.sig_names[sig.0 as usize]),
                            SignalKind::Wire => format!("tw_{}", self.sig_names[sig.0 as usize]),
                        }
                    };
                (fs.width, expr)
            })
            .collect()
    }

    fn emit_trace_snapshot_state_body(&mut self, domains: &[ClockDomainAnalysis]) {
        self.line("StateSnapshot s{};");
        for i in 0..self.flat.memories.len() {
            self.line(&format!("s.ram_{i} = ram_{i};"));
        }
        for p in self.data_inputs.clone() {
            let ident = cpp_ident(&p.name);
            self.line(&format!("s.in_{ident} = {ident};"));
        }
        for (ident, _) in self.unique_reset_ports() {
            self.line(&format!("s.rst_{ident} = {ident};"));
        }
        for dom in domains {
            for &r in &dom.stateful_regs {
                let sname = &self.sig_names[r.0 as usize];
                self.line(&format!("s.r_{sname} = r_{sname};"));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "for (size_t i = 0; i < {}; ++i) s.pipe_ring_{}[i] = pipe_ring_{}[i];",
                    isl.depth, isl.id, isl.id
                ));
                self.line(&format!("s.pipe_head_{} = pipe_head_{};", isl.id, isl.id));
            }
        }
        self.line("s.trace_cycle = trace_cycle;");
        self.line("return s;");
    }

    fn emit_trace_restore_state_body(&mut self, domains: &[ClockDomainAnalysis]) {
        for i in 0..self.flat.memories.len() {
            self.line(&format!("ram_{i} = s.ram_{i};"));
        }
        for p in self.data_inputs.clone() {
            let ident = cpp_ident(&p.name);
            self.line(&format!("{ident} = s.in_{ident};"));
        }
        for (ident, _) in self.unique_reset_ports() {
            self.line(&format!("{ident} = s.rst_{ident};"));
        }
        for dom in domains {
            for &r in &dom.stateful_regs {
                let sname = &self.sig_names[r.0 as usize];
                self.line(&format!("r_{sname} = s.r_{sname};"));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "for (size_t i = 0; i < {}; ++i) pipe_ring_{}[i] = s.pipe_ring_{}[i];",
                    isl.depth, isl.id, isl.id
                ));
                self.line(&format!("pipe_head_{} = s.pipe_head_{};", isl.id, isl.id));
            }
        }
        self.line("trace_cycle = s.trace_cycle;");
        self.line("eval_comb();");
    }

    fn emit_trace_read_traced_body(&mut self, traced_exprs: &[(u32, String)], helper: &str) {
        self.line("out.resize(NUM_TRACED);");
        for (idx, (w, expr)) in traced_exprs.iter().enumerate() {
            self.line(&format!("neo_sim::{helper}<{w}>({expr}, out[{idx}]);"));
        }
    }

    fn emit_trace_open_neowave_body(&mut self) {
        self.line("close_neowave();");
        self.line("nw_fp_ = std::fopen(path, \"w\");");
        self.line("if (!nw_fp_) return false;");
        self.line("std::fputs(neowave_header_json(), nw_fp_);");
        self.line("std::fputc('\\n', nw_fp_);");
        self.line("read_traced_hex(last_nw_hex_);");
        self.line("std::fprintf(nw_fp_, \"{\\\"c\\\":%llu,\\\"d\\\":[\", (unsigned long long)trace_cycle);");
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) {");
        self.indent += 1;
        self.line("if (i > 0) std::fputc(',', nw_fp_);");
        self.line("std::fprintf(nw_fp_, \"[%zu,\\\"%s\\\"]\", i, last_nw_hex_[i].c_str());");
        self.indent -= 1;
        self.line("}");
        self.line("std::fputs(\"]}\\n\", nw_fp_);");
        self.line("std::fflush(nw_fp_);");
        self.line("return true;");
    }

    fn emit_trace_close_neowave_body(&mut self) {
        self.line("if (nw_fp_) { std::fclose(nw_fp_); nw_fp_ = nullptr; }");
        self.line("last_nw_hex_.clear();");
        self.line("cur_nw_hex_.clear();");
    }

    fn emit_trace_open_vcd_body(&mut self, vcd_defs: &str) {
        self.line("close_vcd();");
        self.line("vcd_fp_ = std::fopen(path, \"w\");");
        self.line("if (!vcd_fp_) return false;");
        self.line("std::fputs(\"$version neo-sim $end\\n$timescale 1ns $end\\n\", vcd_fp_);");
        for def_line in vcd_defs.lines() {
            let escaped = escape_c_str(def_line);
            self.line(&format!("std::fputs(\"{escaped}\\n\", vcd_fp_);"));
        }
        self.line("read_traced_bin(last_vcd_bin_);");
        self.line("std::fprintf(vcd_fp_, \"#%llu\\n$dumpvars\\n\", (unsigned long long)(trace_cycle * 10ULL));");
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) emit_vcd_entry_(i, last_vcd_bin_[i]);");
        self.line("std::fputs(\"$end\\n\", vcd_fp_);");
        self.line("std::fflush(vcd_fp_);");
        self.line("return true;");
    }

    fn emit_trace_close_vcd_body(&mut self) {
        self.line("if (vcd_fp_) { std::fclose(vcd_fp_); vcd_fp_ = nullptr; }");
        self.line("last_vcd_bin_.clear();");
        self.line("cur_vcd_bin_.clear();");
    }

    fn emit_trace_record_body(&mut self) {
        self.line("++trace_cycle;");
        self.line("if (nw_fp_) {");
        self.indent += 1;
        self.line("read_traced_hex(cur_nw_hex_);");
        self.line("std::fprintf(nw_fp_, \"{\\\"c\\\":%llu,\\\"clk\\\":\\\"%s\\\"\", (unsigned long long)trace_cycle, clk_name);");
        self.line("if (rst_active) std::fputs(\",\\\"rst\\\":true\", nw_fp_);");
        self.line("std::fputs(\",\\\"d\\\":[\", nw_fp_);");
        self.line("bool first = true;");
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) {");
        self.indent += 1;
        self.line("if (i >= last_nw_hex_.size() || cur_nw_hex_[i] != last_nw_hex_[i]) {");
        self.indent += 1;
        self.line("if (!first) std::fputc(',', nw_fp_);");
        self.line("first = false;");
        self.line("std::fprintf(nw_fp_, \"[%zu,\\\"%s\\\"]\", i, cur_nw_hex_[i].c_str());");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.line("std::fputs(\"]}\\n\", nw_fp_);");
        self.line("last_nw_hex_.swap(cur_nw_hex_);");
        self.indent -= 1;
        self.line("}");
        self.line("if (vcd_fp_) {");
        self.indent += 1;
        self.line("read_traced_bin(cur_vcd_bin_);");
        self.line(
            "std::fprintf(vcd_fp_, \"#%llu\\n\", (unsigned long long)(trace_cycle * 10ULL));",
        );
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) {");
        self.indent += 1;
        self.line("if (i >= last_vcd_bin_.size() || cur_vcd_bin_[i] != last_vcd_bin_[i]) {");
        self.indent += 1;
        self.line("emit_vcd_entry_(i, cur_vcd_bin_[i]);");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.line("last_vcd_bin_.swap(cur_vcd_bin_);");
        self.indent -= 1;
        self.line("}");
    }

    fn emit_trace_emit_vcd_entry_body(&mut self, vcd_codes: &[String], vcd_widths: &[u32]) {
        if self.traced_signals.is_empty() {
            self.line("(void)idx; (void)bin;");
        } else {
            let codes_arr: Vec<String> = vcd_codes
                .iter()
                .map(|c| format!("\"{}\"", escape_c_str(c)))
                .collect();
            let widths_arr: Vec<String> = vcd_widths.iter().map(|w| w.to_string()).collect();
            self.line(&format!(
                "static constexpr const char* kCodes[NUM_TRACED] = {{{}}};",
                codes_arr.join(", ")
            ));
            self.line(&format!(
                "static constexpr uint32_t kWidths[NUM_TRACED] = {{{}}};",
                widths_arr.join(", ")
            ));
            self.line("if (kWidths[idx] == 1) {");
            self.indent += 1;
            self.line("char b = bin.empty() ? '0' : bin.back();");
            self.line("std::fprintf(vcd_fp_, \"%c%s\\n\", b, kCodes[idx]);");
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.line("std::fprintf(vcd_fp_, \"b%s %s\\n\", bin.c_str(), kCodes[idx]);");
            self.indent -= 1;
            self.line("}");
        }
    }
}

pub(crate) fn island_has_comb_work(isl: &PipelineIsland) -> bool {
    for stage in &isl.stages {
        if !stage.comb_nodes.is_empty() {
            return true;
        }
        for stmt in &stage.seq_stmts {
            match stmt {
                Stmt::Assign {
                    rhs: Expr::Signal { .. } | Expr::Const(_),
                    ..
                } => {}
                _ => return true,
            }
        }
    }
    false
}

pub(crate) fn ram_is_inline(ram: &FlatMemory) -> bool {
    u64::from(ram.depth) * u64::from(ram.width.div_ceil(8)) <= 4096
}

pub(crate) fn ram_addr_in_bounds(ram: &FlatMemory) -> bool {
    let aw = ram.address_width();
    aw == 0 && ram.depth >= 1 || (aw > 0 && aw < 63 && (1u64 << aw) == u64::from(ram.depth))
}

pub(crate) fn escape_c_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn build_case_children(case_sinks: &CaseSinkPlan) -> HashMap<CombNode, Vec<CombNode>> {
    let mut case_children: HashMap<CombNode, Vec<CombNode>> = HashMap::new();
    for (&(tn, _), pnodes) in &case_sinks.arm_prefix_nodes {
        case_children
            .entry(tn)
            .or_default()
            .extend(pnodes.iter().copied());
    }
    case_children
}

#[allow(clippy::too_many_arguments)]
#[derive(Clone)]
pub(crate) struct OwnedCombSliceMuxUpdate {
    pub(crate) dst_sig: FlatSigId,
    pub(crate) src_sig: FlatSigId,
    pub(crate) total_w: u32,
    pub(crate) elem_w: u32,
    pub(crate) count: u32,
    pub(crate) en_expr: Option<Expr>,
    pub(crate) idx_expr: Expr,
    pub(crate) val_expr: Expr,
}

impl From<CombSliceMuxUpdate<'_>> for OwnedCombSliceMuxUpdate {
    fn from(m: CombSliceMuxUpdate<'_>) -> Self {
        Self {
            dst_sig: m.dst_sig,
            src_sig: m.src_sig,
            total_w: m.total_w,
            elem_w: m.elem_w,
            count: m.count,
            en_expr: m.en_expr.cloned(),
            idx_expr: m.idx_expr.clone(),
            val_expr: m.val_expr.clone(),
        }
    }
}

pub(crate) fn collapse_comb_slice_mux_items<I: Copy, G: PartialEq>(
    items: Vec<I>,
    guards_per_pos: Vec<G>,
    as_comb_node: impl Fn(I) -> Option<CombNode>,
    make_slice_mux_item: impl Fn(usize) -> I,
    case_children: &HashMap<CombNode, Vec<CombNode>>,
    flat: &FlatDesign,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
) -> (Vec<I>, Vec<G>, Vec<OwnedCombSliceMuxUpdate>) {
    let mut out_items = Vec::with_capacity(items.len());
    let mut kept_guard_indices = Vec::with_capacity(guards_per_pos.len());
    let mut updates = Vec::new();
    let mut run_nodes = Vec::new();
    let len = items.len();
    let mut i = 0usize;
    while i < len {
        if let Some(cnode @ CombNode::Assign(ai)) = as_comb_node(items[i])
            && !case_children.contains_key(&cnode)
            && let LValue::Slice {
                signal: dst_sig,
                lo: 0,
                width: elem_w,
            } = flat.assigns[ai].lhs
            && (1..=64).contains(&elem_w)
            && matches!(flat.assigns[ai].rhs, Expr::Mux { .. })
        {
            run_nodes.clear();
            run_nodes.push(cnode);
            let mut j = i + 1;
            while j < len && guards_per_pos[j] == guards_per_pos[i] {
                if let Some(next_n @ CombNode::Assign(nai)) = as_comb_node(items[j])
                    && !case_children.contains_key(&next_n)
                    && let LValue::Slice {
                        signal: next_sig,
                        lo: next_lo,
                        width: next_w,
                    } = flat.assigns[nai].lhs
                    && next_sig == dst_sig
                    && next_w == elem_w
                    && next_lo == (run_nodes.len() as u32) * elem_w
                    && matches!(flat.assigns[nai].rhs, Expr::Mux { .. })
                {
                    run_nodes.push(next_n);
                    j += 1;
                } else {
                    break;
                }
            }
            if run_nodes.len() >= 4
                && let Some(m) = match_comb_slice_mux_update(&run_nodes, flat, unpacked_arrays)
            {
                let consumed = m.consumed;
                let uid = updates.len();
                updates.push(OwnedCombSliceMuxUpdate::from(m));
                out_items.push(make_slice_mux_item(uid));
                kept_guard_indices.push(i);
                i += consumed;
                continue;
            }
        }
        out_items.push(items[i]);
        kept_guard_indices.push(i);
        i += 1;
    }

    let mut out_guards = Vec::with_capacity(out_items.len());
    let mut keep_iter = kept_guard_indices.into_iter().peekable();
    for (gi, g) in guards_per_pos.into_iter().enumerate() {
        if keep_iter.peek().copied() == Some(gi) {
            out_guards.push(g);
            keep_iter.next();
        }
    }
    (out_items, out_guards, updates)
}

pub(crate) fn collect_slice_mux_positions(
    u: &OwnedCombSliceMuxUpdate,
    pos: usize,
    dst_map: &HashMap<FlatSigId, String>,
    base_overrides: &HashMap<FlatSigId, String>,
    sig_positions: &mut HashMap<FlatSigId, Vec<usize>>,
    all_written_wires: &mut Vec<FlatSigId>,
) {
    sig_positions.entry(u.dst_sig).or_default().push(pos);
    all_written_wires.push(u.dst_sig);
    let mut record_read = |r: FlatSigId| {
        if !dst_map.contains_key(&r) && !base_overrides.contains_key(&r) {
            sig_positions.entry(r).or_default().push(pos);
        }
    };
    record_read(u.src_sig);
    visit_expr_sigs(&u.idx_expr, &mut record_read);
    visit_expr_sigs(&u.val_expr, &mut record_read);
    if let Some(en) = &u.en_expr {
        visit_expr_sigs(en, &mut record_read);
    }
}

impl<'a> CppEmitter<'a> {
    pub(crate) fn emit_comb_slice_mux_update(
        &mut self,
        u: &OwnedCombSliceMuxUpdate,
        scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let Some(dst_s) = dst_map.get(&u.dst_sig).cloned() else {
            return Ok(());
        };
        let src_s = self.read_sig(u.src_sig, scope);
        let idx_s = self.emit_expr(&u.idx_expr, scope)?;
        let val_s = self.emit_expr(&u.val_expr, scope)?;
        let ep2 = u.idx_expr.width() < 32 && u.count == (1u32 << u.idx_expr.width());
        let ep2_s = if ep2 { ", true" } else { "" };
        self.line(&format!("{dst_s} = {src_s};"));
        let call = format!(
            "neo_sim::set_slice_strided<{}, 0, {}, {}, {}{ep2_s}>({dst_s}, static_cast<uint64_t>({idx_s}), {val_s});",
            u.total_w, u.elem_w, u.elem_w, u.count
        );
        if let Some(en) = &u.en_expr {
            let en_s = self.emit_expr(en, scope)?;
            let en_bool = to_bool_expr(&en_s, 1);
            self.line(&format!("if ({en_bool}) {call}"));
        } else {
            self.line(&call);
        }
        Ok(())
    }
}

pub(crate) fn collect_case_subtree_positions(
    cnode: CombNode,
    pos: usize,
    case_children: &HashMap<CombNode, Vec<CombNode>>,
    flat: &FlatDesign,
    dst_map: &HashMap<FlatSigId, String>,
    base_overrides: &HashMap<FlatSigId, String>,
    sig_positions: &mut HashMap<FlatSigId, Vec<usize>>,
    all_written_wires: &mut Vec<FlatSigId>,
) {
    let mut ws = Vec::new();
    let mut rs = HashSet::new();
    let mut stack = vec![cnode];
    let mut seen = HashSet::new();
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        collect_comb_node_written_sigs(cur, flat, &mut ws);
        collect_comb_node_read_sigs(cur, flat, &mut rs);
        if let Some(children) = case_children.get(&cur) {
            stack.extend(children.iter().copied());
        }
    }
    for &w in &ws {
        sig_positions.entry(w).or_default().push(pos);
    }
    for &r in &rs {
        if !dst_map.contains_key(&r) && !base_overrides.contains_key(&r) {
            sig_positions.entry(r).or_default().push(pos);
        }
    }
    all_written_wires.extend(ws);
}

pub(crate) struct GuardSpanIndex<'a> {
    guards_per_pos: &'a [&'a [FlatSigId]],
    run_start: Vec<Vec<u32>>,
    run_end: Vec<Vec<u32>>,
}

impl<'a> GuardSpanIndex<'a> {
    pub(crate) fn build(guards_per_pos: &'a [&'a [FlatSigId]]) -> Self {
        let p = guards_per_pos.len();
        let mut run_start = Vec::with_capacity(p);
        let mut cur_start: Vec<u32> = Vec::new();
        for pos in 0..p {
            let cur = guards_per_pos[pos];
            let c = if pos == 0 {
                0
            } else {
                cur.iter()
                    .zip(guards_per_pos[pos - 1].iter())
                    .take_while(|(a, b)| a == b)
                    .count()
            };
            cur_start.resize(cur.len(), pos as u32);
            for slot in &mut cur_start[c..] {
                *slot = pos as u32;
            }
            run_start.push(cur_start.clone());
        }

        let mut run_end = vec![Vec::new(); p];
        let mut cur_end: Vec<u32> = Vec::new();
        for pos in (0..p).rev() {
            let cur = guards_per_pos[pos];
            let c = if pos + 1 == p {
                0
            } else {
                cur.iter()
                    .zip(guards_per_pos[pos + 1].iter())
                    .take_while(|(a, b)| a == b)
                    .count()
            };
            cur_end.resize(cur.len(), pos as u32);
            for slot in &mut cur_end[c..] {
                *slot = pos as u32;
            }
            run_end[pos] = cur_end.clone();
        }
        Self {
            guards_per_pos,
            run_start,
            run_end,
        }
    }

    pub(crate) fn span_open_and_depth(
        &self,
        positions: Option<&Vec<usize>>,
    ) -> Option<(usize, usize)> {
        let positions = positions?;
        if positions.is_empty() {
            return None;
        }
        let first_pos = *positions.iter().min().unwrap();
        let last_pos = *positions.iter().max().unwrap();
        let depth = self.run_end[first_pos].partition_point(|&e| (e as usize) >= last_pos);
        if depth == 0 {
            None
        } else {
            Some((self.run_start[first_pos][depth - 1] as usize, depth))
        }
    }

    pub(crate) fn span_lcp(&self, positions: Option<&Vec<usize>>) -> Option<&'a [FlatSigId]> {
        let (open_pos, depth) = self.span_open_and_depth(positions)?;
        Some(&self.guards_per_pos[open_pos][..depth])
    }

    #[inline]
    pub(crate) fn open_pos_at_depth(&self, first_pos: usize, depth: usize) -> usize {
        if depth == 0 {
            first_pos
        } else {
            self.run_start[first_pos][depth - 1] as usize
        }
    }
}

impl<'a> CppEmitter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn plan_gpu_wide_wire_aliases(
        &self,
        item_nodes: &[Option<CombNode>],
        item_extra_writes: &HashMap<usize, Vec<FlatSigId>>,
        guards_per_pos: &[&[FlatSigId]],
        case_children: &HashMap<CombNode, Vec<CombNode>>,
        sig_positions: &HashMap<FlatSigId, Vec<usize>>,
        depth0_set: &HashSet<FlatSigId>,
        excluded_sigs: &HashSet<FlatSigId>,
        allow_cached_local: bool,
        base_overrides: &HashMap<FlatSigId, String>,
        allow_port_input: bool,
        wide_only: bool,
    ) -> GpuAliasPlan {
        let mut node_write_counts: HashMap<FlatSigId, usize> = HashMap::new();
        let mut seen_nodes = HashSet::new();
        let mut stack: Vec<CombNode> = item_nodes.iter().filter_map(|n| *n).collect();
        while let Some(cur) = stack.pop() {
            if !seen_nodes.insert(cur) {
                continue;
            }
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cur, self.flat, &mut ws);
            ws.sort();
            ws.dedup();
            for s in ws {
                *node_write_counts.entry(s).or_insert(0) += 1;
            }
            if let Some(children) = case_children.get(&cur) {
                stack.extend(children.iter().copied());
            }
        }
        for ws in item_extra_writes.values() {
            for &s in ws {
                *node_write_counts.entry(s).or_insert(0) += 1;
            }
        }

        let first_access = build_first_access_map(sig_positions, guards_per_pos);
        let mut plan = GpuAliasPlan::default();
        let mut single_written_before: HashSet<FlatSigId> = HashSet::new();
        for (pos, &maybe_node) in item_nodes.iter().enumerate() {
            let mut aliased = false;
            if let Some(cnode) = maybe_node
                && guards_per_pos[pos].is_empty()
                && !case_children.contains_key(&cnode)
                && let CombNode::Assign(ai) = cnode
            {
                let a = &self.flat.assigns[ai];
                if matches!(a.lhs, LValue::Whole { .. })
                    && let Expr::Signal { id: src_id, .. } = &a.rhs
                {
                    let dst = FlatSigId(a.lhs.signal().0);
                    let src = FlatSigId(src_id.0);
                    let dfs = self.flat.signal(dst);
                    let sfs = self.flat.signal(src);
                    if dst != src
                        && dfs.kind == SignalKind::Wire
                        && (!wide_only || dfs.width > 64)
                        && sfs.width == dfs.width
                        && !self.cached_state_wire_set.contains(&dst)
                        && !excluded_sigs.contains(&dst)
                        && !base_overrides.contains_key(&dst)
                        && !self.unpacked_arrays.contains_key(&dst)
                        && !self.unpacked_arrays.contains_key(&src)
                        && node_write_counts.get(&dst).copied().unwrap_or(0) == 1
                        && first_access.get(&dst) == Some(&pos)
                    {
                        let resolved: Option<(String, Option<FlatSigId>)> =
                            if let Some(ex) = plan.alias_exprs.get(&src) {
                                Some((ex.clone(), plan.alias_src_sig.get(&src).copied()))
                            } else if let Some(b) = base_overrides.get(&src)
                                && !b.contains("_tile->")
                            {
                                Some((b.clone(), None))
                            } else if allow_port_input
                                && sfs.kind == SignalKind::PortInput
                                && !self.reset_port_sigs.contains(&src)
                            {
                                Some((self.port_input_expr(src), None))
                            } else if sfs.kind == SignalKind::Wire
                                && !excluded_sigs.contains(&src)
                                && single_written_before.contains(&src)
                                && node_write_counts.get(&src).copied().unwrap_or(0) == 1
                            {
                                if !self.cached_state_wire_set.contains(&src)
                                    && depth0_set.contains(&src)
                                {
                                    Some((format!("w_{}", self.sig_names[src.0 as usize]), Some(src)))
                                } else if allow_cached_local
                                    && self.cached_state_wire_set.contains(&src)
                                    && (!self.is_gpu()
                                        || sfs.width <= gpu::GPU_LOCAL_CACHED_WIRE_MAX_W)
                                {
                                    Some((format!("c_{}", self.sig_names[src.0 as usize]), None))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                        if let Some((ex, root_w)) = resolved {
                            plan.alias_nodes.insert(cnode);
                            plan.alias_exprs.insert(dst, ex);
                            if let Some(rw) = root_w {
                                plan.alias_src_sig.insert(dst, rw);
                            }
                            aliased = true;
                        }
                    }
                }
            }
            if !aliased
                && let Some(cnode) = maybe_node
                && !case_children.contains_key(&cnode)
            {
                let mut ws = Vec::new();
                collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
                for w in ws {
                    single_written_before.insert(w);
                }
            }
        }
        plan
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_gpu_deferred_depth0(
        &self,
        sig_positions: &HashMap<FlatSigId, Vec<usize>>,
        guards_per_pos: &[&[FlatSigId]],
        guard_span: &GuardSpanIndex<'_>,
        depth0_wires: &[FlatSigId],
        node_at_pos: impl Fn(usize) -> Option<CombNode>,
        case_children: &HashMap<CombNode, Vec<CombNode>>,
        alias_nodes: &HashSet<CombNode>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> GpuDeferredDeclPlan {
        let first_access = build_first_access_map(sig_positions, guards_per_pos);
        let mut plan = GpuDeferredDeclPlan::default();
        for &sig in depth0_wires {
            let Some(&first_pos) = first_access.get(&sig) else {
                plan.top_decls.push(sig);
                continue;
            };
            let decl_pos = if guards_per_pos[first_pos].is_empty() {
                first_pos
            } else {
                guard_span.open_pos_at_depth(first_pos, 1)
            };
            let expected_name = format!("w_{}", self.sig_names[sig.0 as usize]);
            let can_inline = decl_pos == first_pos
                && guards_per_pos[first_pos].is_empty()
                && !plan.inline_init_pos.contains_key(&first_pos)
                && !self.unpacked_arrays.contains_key(&sig)
                && dst_map.get(&sig).is_some_and(|d| d == &expected_name)
                && node_at_pos(first_pos).is_some_and(|cnode| {
                    if case_children.contains_key(&cnode) || alias_nodes.contains(&cnode) {
                        return false;
                    }
                    let CombNode::Assign(ai) = cnode else {
                        return false;
                    };
                    let a = &self.flat.assigns[ai];
                    if FlatSigId(a.lhs.signal().0) != sig {
                        return false;
                    }
                    let whole = match a.lhs {
                        LValue::Whole { .. } => true,
                        LValue::Slice { lo: 0, width, .. } => {
                            width == self.flat.signal(sig).width
                        }
                        LValue::Slice { .. } => false,
                    };
                    if !whole {
                        return false;
                    }
                    let mut rhs_reads = HashSet::new();
                    collect_expr_sigs(&a.rhs, &mut rhs_reads);
                    !rhs_reads.contains(&sig)
                });
            if can_inline {
                plan.inline_init_pos.insert(first_pos, sig);
            } else {
                plan.deferred_decls.entry(decl_pos).or_default().push(sig);
            }
        }
        plan
    }

    fn emit_slice_expr(
        &self,
        src_expr: &str,
        src_is_simple_lval: bool,
        src_w: u32,
        hi: u32,
        lo: u32,
    ) -> String {
        let sw = hi - lo + 1;
        if lo == 0 && sw == src_w {
            return src_expr.to_string();
        }
        if src_w <= 64 {
            if self.is_gpu()
                && src_expr.contains(".view(")
                && (33..=48).contains(&src_w)
                && (hi < 32 || lo >= 32)
            {
                return format!("neo_sim::slice<{src_w}, {hi}, {lo}>({src_expr})");
            }
            let shift_ty = if src_w <= 32 { "uint32_t" } else { "uint64_t" };
            let shifted = if lo == 0 {
                format!("{shift_ty}({src_expr})")
            } else {
                format!("({shift_ty}({src_expr}) >> {lo})")
            };
            let dst_ty = cpp_type(sw);
            if is_exact_storage_w(sw) || lo + sw >= storage_bits(src_w) {
                return format!("{dst_ty}({shifted})");
            }
            let mask_lit = mask_lit_u64(sw);
            return format!("{dst_ty}(({shifted}) & {mask_lit})");
        }
        if src_w > 128 && hi < src_w && sw <= 64 && src_is_simple_lval && !is_gpu_tile_slot(src_expr) {
            if self.bitvec_limb_bits() == 64 {
                let ws = lo / 64;
                let bs = lo % 64;
                let dst_ty = cpp_type(sw);
                let raw_word = if bs == 0 {
                    format!("({src_expr}).w[{ws}]")
                } else if bs + sw <= 64 {
                    format!("(({src_expr}).w[{ws}] >> {bs})")
                } else {
                    let rem = 64 - bs;
                    format!(
                        "((({src_expr}).w[{ws}] >> {bs}) | (({src_expr}).w[{}] << {rem}))",
                        ws + 1
                    )
                };
                if is_exact_storage_w(sw) || bs + sw == 64 {
                    return format!("{dst_ty}({raw_word})");
                }
                let mask_lit = mask_lit_u64(sw);
                return format!("{dst_ty}(({raw_word}) & {mask_lit})");
            } else if sw <= 32 {
                let ws = lo / 32;
                let bs = lo % 32;
                let dst_ty = cpp_type(sw);
                let raw_word = if bs == 0 {
                    format!("({src_expr}).w[{ws}]")
                } else if bs + sw <= 32 {
                    format!("(({src_expr}).w[{ws}] >> {bs})")
                } else {
                    let rem = 32 - bs;
                    format!(
                        "((({src_expr}).w[{ws}] >> {bs}) | (({src_expr}).w[{}] << {rem}))",
                        ws + 1
                    )
                };
                if is_exact_storage_w(sw) || bs + sw == 32 {
                    return format!("{dst_ty}({raw_word})");
                }
                let mask_lit = mask_lit_u64(sw);
                return format!("{dst_ty}(({raw_word}) & {mask_lit})");
            } else if lo.is_multiple_of(32) {
                let ws = lo / 32;
                let dst_ty = cpp_type(sw);
                let raw64 = format!(
                    "(static_cast<uint64_t>(({src_expr}).w[{ws}]) | (static_cast<uint64_t>(({src_expr}).w[{}]) << 32))",
                    ws + 1
                );
                if sw == 64 {
                    return raw64;
                }
                let mask_lit = mask_lit_u64(sw);
                return format!("{dst_ty}({raw64} & {mask_lit})");
            }
        }
        format!("neo_sim::slice<{src_w}, {hi}, {lo}>({src_expr})")
    }

    fn emit_set_slice_stmt(
        &self,
        dst: &str,
        dst_w: u32,
        lo: u32,
        sw: u32,
        rhs_s: &str,
        rhs_w: u32,
    ) -> String {
        if lo + sw <= dst_w && rhs_w <= 128 {
            if dst_w <= 64 {
                let dty = cpp_type(dst_w);
                let uty = if dst_w <= 32 { "uint32_t" } else { "uint64_t" };
                if lo == 0 && sw == dst_w {
                    let val = mask_expr(rhs_s, rhs_w, dst_w);
                    return format!("{dst} = {val};");
                }
                let sm: u64 = if sw == 64 { u64::MAX } else { (1u64 << sw) - 1 };
                let dm: u64 = if dst_w == 64 { u64::MAX } else { (1u64 << dst_w) - 1 };
                let cleared_mask = (!(sm << lo)) & dm;
                let cm_lit = if dst_w <= 32 {
                    format!("0x{cleared_mask:X}U")
                } else {
                    format!("0x{cleared_mask:X}ULL")
                };
                let val_u = if rhs_w <= sw {
                    format!("{uty}({rhs_s})")
                } else {
                    format!("({uty}({rhs_s}) & {})", mask_lit_u64(sw))
                };
                let inserted = if lo == 0 {
                    val_u
                } else {
                    format!("({val_u} << {lo})")
                };
                return format!("{dst} = {dty}(({uty}({dst}) & {cm_lit}) | {inserted});");
            }
            if dst_w > 128 && sw <= 64 && !is_gpu_tile_slot(dst) {
                if self.bitvec_limb_bits() == 64 {
                    let ws = lo / 64;
                    let bs = lo % 64;
                    let val_u = if rhs_w <= sw {
                        format!("uint64_t({rhs_s})")
                    } else {
                        format!("(uint64_t({rhs_s}) & {})", mask_lit_u64(sw))
                    };
                    if bs == 0 && sw == 64 {
                        return format!("{dst}.w[{ws}] = {val_u};");
                    }
                    if bs + sw <= 64 {
                        let sm: u64 = if sw == 64 { u64::MAX } else { (1u64 << sw) - 1 };
                        let keep_mask = !(sm << bs);
                        let shifted = if bs == 0 {
                            val_u
                        } else {
                            format!("({val_u} << {bs})")
                        };
                        return format!(
                            "{dst}.w[{ws}] = ({dst}.w[{ws}] & 0x{keep_mask:X}ULL) | {shifted};"
                        );
                    }
                    return format!(
                        "neo_sim::set_bv_u64_split({dst}.w[{ws}], {dst}.w[{}], {bs}, {sw}, {val_u});",
                        ws + 1
                    );
                } else if sw <= 32 {
                    let ws = lo / 32;
                    let bs = lo % 32;
                    let val_u = if rhs_w <= sw || sw == 32 {
                        format!("uint32_t({rhs_s})")
                    } else {
                        format!("(uint32_t({rhs_s}) & {})", mask_lit_u64(sw))
                    };
                    if bs == 0 && sw == 32 {
                        return format!("{dst}.w[{ws}] = {val_u};");
                    }
                    if bs + sw <= 32 {
                        let sm: u32 = if sw == 32 { u32::MAX } else { (1u32 << sw) - 1 };
                        let keep_mask = !(sm << bs);
                        let shifted = if bs == 0 {
                            val_u
                        } else {
                            format!("({val_u} << {bs})")
                        };
                        return format!(
                            "{dst}.w[{ws}] = ({dst}.w[{ws}] & 0x{keep_mask:X}U) | {shifted};"
                        );
                    }
                    return format!(
                        "neo_sim::set_bv_u32_split({dst}.w[{ws}], {dst}.w[{}], {bs}, {sw}, {val_u});",
                        ws + 1
                    );
                } else if sw == 64 && lo.is_multiple_of(32) {
                    let ws = lo / 32;
                    let val_u = format!("uint64_t({rhs_s})");
                    return format!(
                        "neo_sim::set_bv_u64_aligned32({dst}.w[{ws}], {dst}.w[{}], {val_u});",
                        ws + 1
                    );
                }
            }
        }
        format!("neo_sim::set_slice_in_place<{dst_w}, {lo}, {sw}>({dst}, {rhs_s});")
    }

    pub(crate) fn emit_inline_gpu_whole_assign(
        &mut self,
        sig: FlatSigId,
        cnode: CombNode,
        scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let CombNode::Assign(ai) = cnode else {
            return Err(SimError::new("inline GPU init requires CombNode::Assign"));
        };
        let a = &self.flat.assigns[ai];
        let dst_w = self.flat.signal(sig).width;
        let dst = &dst_map[&sig];
        let rhs_s = self.emit_expr(&a.rhs, scope)?;
        let val = mask_expr(&rhs_s, a.rhs.width(), dst_w);
        self.line(&format!("{} {dst} = {val};", cpp_type(dst_w)));
        Ok(())
    }
}

#[derive(Default)]
struct GpuAliasPlan {
    alias_nodes: HashSet<CombNode>,
    alias_exprs: HashMap<FlatSigId, String>,
    alias_src_sig: HashMap<FlatSigId, FlatSigId>,
}

#[derive(Default)]
struct GpuDeferredDeclPlan {
    top_decls: Vec<FlatSigId>,
    deferred_decls: HashMap<usize, Vec<FlatSigId>>,
    inline_init_pos: HashMap<usize, FlatSigId>,
}

fn build_first_access_map(
    sig_positions: &HashMap<FlatSigId, Vec<usize>>,
    guards_per_pos: &[&[FlatSigId]],
) -> HashMap<FlatSigId, usize> {
    let mut first_access: HashMap<FlatSigId, usize> = HashMap::new();
    for (&sig, positions) in sig_positions {
        if let Some(&min_p) = positions.iter().min() {
            first_access.insert(sig, min_p);
        }
    }
    for (pos, gs) in guards_per_pos.iter().enumerate() {
        for &g in *gs {
            first_access
                .entry(g)
                .and_modify(|cur| *cur = (*cur).min(pos))
                .or_insert(pos);
        }
    }
    first_access
}

fn ring_wrap_expr(isl: &PipelineIsland, offset: &str) -> String {
    if isl.depth.is_power_of_two() {
        format!("((_base_head_{} + {offset}) & {}U)", isl.id, isl.depth - 1)
    } else {
        format!("((_base_head_{} + {offset}) % {}U)", isl.id, isl.depth)
    }
}

pub(crate) fn split_early_late_base_pre_nodes(
    flat: &FlatDesign,
    dom: &ClockDomainAnalysis,
    steady_plan: &DomainSteadyPlan,
    early_needed_sigs: &HashSet<FlatSigId>,
    cached_state_wire_set: &HashSet<FlatSigId>,
) -> (Vec<CombNode>, Vec<CombNode>) {
    if steady_plan.groups.is_empty() || steady_plan.base_pre_nodes.is_empty() {
        return (steady_plan.base_pre_nodes.clone(), Vec::new());
    }
    let n = steady_plan.base_pre_nodes.len();
    let mut g_owned_mems: HashSet<usize> = HashSet::new();
    let mut g_owned_island_regs: HashSet<FlatSigId> = HashSet::new();
    let mut g_written_regs: HashSet<FlatSigId> = HashSet::new();
    let mut tmp_rs = HashSet::new();
    for grp in &steady_plan.groups {
        g_owned_mems.extend(grp.memories.iter().copied());
        for &ii in &grp.island_indices {
            g_owned_island_regs.extend(dom.fused_islands[ii].output_regs.iter().copied());
        }
        collect_stmt_sig_io(&grp.seq_stmts, &mut g_written_regs, &mut tmp_rs);
    }
    let cross_shadow_set: HashSet<FlatSigId> = steady_plan.cross_shadows.iter().copied().collect();

    let mut node_writes: Vec<Vec<FlatSigId>> = Vec::with_capacity(n);
    let mut node_reads: Vec<Vec<FlatSigId>> = Vec::with_capacity(n);
    let mut writers_of: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    let mut r_set = HashSet::new();
    for (idx, &cnode) in steady_plan.base_pre_nodes.iter().enumerate() {
        let mut ws = Vec::new();
        collect_comb_node_written_sigs(cnode, flat, &mut ws);
        ws.sort();
        ws.dedup();
        for &w in &ws {
            writers_of.entry(w).or_default().push(idx);
        }
        r_set.clear();
        collect_comb_node_read_sigs(cnode, flat, &mut r_set);
        if let Some(gs) = steady_plan.guard_plan.node_guards.get(&cnode) {
            r_set.extend(gs.iter().copied());
        }
        node_writes.push(ws);
        node_reads.push(r_set.iter().copied().collect());
    }

    let mut is_early = vec![false; n];
    let mut queue: Vec<usize> = Vec::new();
    for (idx, &cnode) in steady_plan.base_pre_nodes.iter().enumerate() {
        let seed = node_writes[idx].iter().any(|w| {
            early_needed_sigs.contains(w)
                || flat.signal(*w).kind == SignalKind::PortOutput
                || cached_state_wire_set.contains(w)
        }) || matches!(
            cnode,
            CombNode::MemoryRead { memory, .. } if g_owned_mems.contains(&memory)
        ) || node_reads[idx].iter().any(|r| {
            g_owned_island_regs.contains(r)
                || (g_written_regs.contains(r) && !cross_shadow_set.contains(r))
        });
        if seed {
            is_early[idx] = true;
            queue.push(idx);
        }
    }
    while let Some(idx) = queue.pop() {
        for &w in &node_writes[idx] {
            if let Some(ws) = writers_of.get(&w) {
                for &wi in ws {
                    if !is_early[wi] {
                        is_early[wi] = true;
                        queue.push(wi);
                    }
                }
            }
        }
        for &r in &node_reads[idx] {
            if let Some(ws) = writers_of.get(&r) {
                for &wi in ws {
                    if !is_early[wi] {
                        is_early[wi] = true;
                        queue.push(wi);
                    }
                }
            }
        }
    }

    let mut early = Vec::new();
    let mut late = Vec::new();
    for (idx, &cnode) in steady_plan.base_pre_nodes.iter().enumerate() {
        if is_early[idx] {
            early.push(cnode);
        } else {
            late.push(cnode);
        }
    }
    (early, late)
}

pub(crate) fn collect_comb_node_written_sigs(node: CombNode, flat: &FlatDesign, out: &mut Vec<FlatSigId>) {
    match node {
        CombNode::MemoryRead { memory, .. } => out.push(flat.memories[memory].rdata),
        CombNode::Assign(ai) => {
            let sig = FlatSigId(flat.assigns[ai].lhs.signal().0);
            if flat.signal(sig).width > 0 {
                out.push(sig);
            }
        }
        CombNode::CombBlock(bi) => {
            let mut ws = HashSet::new();
            let mut rs = HashSet::new();
            collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut ws, &mut rs);
            for s in ws {
                if flat.signal(s).width > 0 {
                    out.push(s);
                }
            }
        }
    }
}

pub(crate) fn cpp_type(width: u32) -> String {
    match width {
        0..=8 => "uint8_t".to_string(),
        9..=16 => "uint16_t".to_string(),
        17..=32 => "uint32_t".to_string(),
        33..=64 => "uint64_t".to_string(),
        65..=128 => "neo_sim::u128_t".to_string(),
        w => format!("neo_sim::BitVec<{w}>"),
    }
}

fn extract_const_slice(c: &BitConst, lo: u32, width: u32) -> BitConst {
    let bytes = c.bits.as_bytes();
    let len = bytes.len();
    let mut bits = String::with_capacity(width as usize);
    for b in (0..width).rev() {
        let bit_pos = (lo + b) as usize;
        if bit_pos < len && bytes[len - 1 - bit_pos] == b'1' {
            bits.push('1');
        } else {
            bits.push('0');
        }
    }
    BitConst { width, bits }
}

pub(crate) fn emit_const(c: &BitConst) -> String {
    let w = c.width;
    if w == 0 {
        return "uint8_t(0)".to_string();
    }
    if w <= 8 {
        let v = c.as_u64().unwrap_or(0) & ((1u64 << w) - 1);
        format!("uint8_t({v})")
    } else if w <= 16 {
        let v = c.as_u64().unwrap_or(0) & ((1u64 << w) - 1);
        format!("uint16_t({v})")
    } else if w <= 32 {
        let v = c.as_u64().unwrap_or(0) & ((1u64 << w) - 1);
        format!("uint32_t({v}U)")
    } else if w <= 64 {
        let v = c.as_u64().unwrap_or(0);
        format!("uint64_t({v}ULL)")
    } else if w <= 128 {
        let v = c.as_u128().unwrap_or(0);
        let lo = v as u64;
        let hi = (v >> 64) as u64;
        format!("neo_sim::make_u128({hi}ULL, {lo}ULL)")
    } else {
        let num_words = (w as usize).div_ceil(64);
        let mut words = vec![0u64; num_words];
        let len = c.bits.len();
        for (idx, b) in c.bits.bytes().enumerate() {
            if b == b'1' {
                let bit_pos = len - 1 - idx;
                words[bit_pos / 64] |= 1u64 << (bit_pos % 64);
            }
        }
        let ws: Vec<String> = words.iter().map(|&x| format!("{x}ULL")).collect();
        format!("neo_sim::BitVec<{w}>::from_words({{{}}})", ws.join(", "))
    }
}

#[inline]
fn is_gpu_tile_slot(expr: &str) -> bool {
    expr.starts_with("_tile->") || expr.contains(".view(")
}

#[inline]
fn storage_bits(w: u32) -> u32 {
    if w <= 8 {
        8
    } else if w <= 16 {
        16
    } else if w <= 32 {
        32
    } else {
        64
    }
}

#[inline]
fn is_exact_storage_w(w: u32) -> bool {
    matches!(w, 8 | 16 | 32 | 64)
}

#[inline]
fn mask_lit_u64(w: u32) -> String {
    debug_assert!((1..=63).contains(&w));
    let m = (1u64 << w) - 1;
    if w <= 32 {
        format!("0x{m:X}U")
    } else {
        format!("0x{m:X}ULL")
    }
}

fn mask_expr(expr: &str, src_w: u32, dst_w: u32) -> String {
    if src_w == dst_w {
        expr.to_string()
    } else if src_w <= 64 && dst_w <= 64 {
        let dty = cpp_type(dst_w);
        if dst_w >= src_w {
            if dty == cpp_type(src_w) {
                expr.to_string()
            } else {
                format!("{dty}({expr})")
            }
        } else if is_exact_storage_w(dst_w) {
            format!("{dty}({expr})")
        } else {
            let uty = if dst_w <= 32 { "uint32_t" } else { "uint64_t" };
            format!("{dty}({uty}({expr}) & {})", mask_lit_u64(dst_w))
        }
    } else {
        format!("neo_sim::zext<{src_w}, {dst_w}>({expr})")
    }
}

pub(crate) fn to_bool_expr(expr: &str, width: u32) -> String {
    if width <= 128 {
        format!("(({expr}) != 0)")
    } else {
        format!("({expr}).nonzero()")
    }
}

pub(crate) fn cpp_ident(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len() + 2);
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    if s.is_empty() || s.as_bytes()[0].is_ascii_digit() {
        s.insert(0, '_');
    }
    if is_cpp_keyword(&s) {
        s.push('_');
    }
    s
}

fn is_cpp_keyword(s: &str) -> bool {
    matches!(
        s,
        "alignas"
            | "alignof"
            | "and"
            | "and_eq"
            | "asm"
            | "auto"
            | "bitand"
            | "bitor"
            | "bool"
            | "break"
            | "case"
            | "catch"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "class"
            | "compl"
            | "concept"
            | "const"
            | "consteval"
            | "constexpr"
            | "constinit"
            | "const_cast"
            | "continue"
            | "co_await"
            | "co_return"
            | "co_yield"
            | "decltype"
            | "default"
            | "delete"
            | "do"
            | "double"
            | "dynamic_cast"
            | "else"
            | "enum"
            | "explicit"
            | "export"
            | "extern"
            | "false"
            | "float"
            | "for"
            | "friend"
            | "goto"
            | "if"
            | "inline"
            | "int"
            | "long"
            | "mutable"
            | "namespace"
            | "new"
            | "noexcept"
            | "not"
            | "not_eq"
            | "nullptr"
            | "operator"
            | "or"
            | "or_eq"
            | "private"
            | "protected"
            | "public"
            | "register"
            | "reinterpret_cast"
            | "requires"
            | "return"
            | "short"
            | "signed"
            | "sizeof"
            | "static"
            | "static_assert"
            | "static_cast"
            | "struct"
            | "switch"
            | "template"
            | "this"
            | "thread_local"
            | "throw"
            | "true"
            | "try"
            | "typedef"
            | "typeid"
            | "typename"
            | "union"
            | "unsigned"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "wchar_t"
            | "while"
            | "xor"
            | "xor_eq"
            | "in"
            | "out"
            | "step"
            | "eval_comb"
            | "eval_state_comb"
            | "Inputs"
            | "Outputs"
    )
}

pub(crate) const CPP_RUNTIME_HELPERS: &str = r#"#ifndef NEO_SIM_RUNTIME_DEFINED
#define NEO_SIM_RUNTIME_DEFINED
#if defined(__GNUC__) || defined(__clang__)
#define NEO_SIM_NOINLINE [[gnu::noinline]]
#elif defined(_MSC_VER)
#define NEO_SIM_NOINLINE __declspec(noinline)
#else
#define NEO_SIM_NOINLINE
#endif
namespace neo_sim {

using u128_t = unsigned __int128;
using i128_t = __int128;

constexpr u128_t make_u128(uint64_t hi, uint64_t lo) noexcept {
  return (static_cast<u128_t>(hi) << 64) | static_cast<u128_t>(lo);
}

template <uint32_t W>
struct BitVec {
  static constexpr size_t NW = (W + 63) / 64;
  static constexpr uint64_t TOP_MASK = (W % 64 == 0) ? ~uint64_t(0) : ((uint64_t(1) << (W % 64)) - 1);
  uint64_t w[NW]{};

  static constexpr BitVec from_words(std::array<uint64_t, NW> arr) noexcept {
    BitVec r{};
    for (size_t i = 0; i < NW; ++i) r.w[i] = arr[i];
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  static constexpr BitVec from_u64(uint64_t v) noexcept {
    BitVec r{};
    r.w[0] = v;
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  static constexpr BitVec from_u128(u128_t v) noexcept {
    BitVec r{};
    r.w[0] = static_cast<uint64_t>(v);
    if constexpr (NW > 1) r.w[1] = static_cast<uint64_t>(v >> 64);
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  constexpr void mask_top() noexcept { w[NW - 1] &= TOP_MASK; }

  constexpr bool nonzero() const noexcept {
    uint64_t acc = 0;
    for (size_t i = 0; i < NW; ++i) acc |= w[i];
    return acc != 0;
  }

  constexpr bool get_bit(uint32_t pos) const noexcept {
    return (pos < W) ? (((w[pos / 64] >> (pos % 64)) & 1ULL) != 0) : false;
  }

  constexpr void set_bit(uint32_t pos, bool v) noexcept {
    if (pos < W) {
      if (v) w[pos / 64] |= (1ULL << (pos % 64));
      else w[pos / 64] &= ~(1ULL << (pos % 64));
    }
  }

  constexpr bool sign_bit() const noexcept { return get_bit(W - 1); }

  constexpr bool operator==(const BitVec& o) const noexcept {
    for (size_t i = 0; i < NW; ++i) if (w[i] != o.w[i]) return false;
    return true;
  }
  constexpr bool operator!=(const BitVec& o) const noexcept { return !(*this == o); }
  constexpr bool operator<(const BitVec& o) const noexcept {
    for (size_t i = NW; i-- > 0;) {
      if (w[i] != o.w[i]) return w[i] < o.w[i];
    }
    return false;
  }
  constexpr bool operator<=(const BitVec& o) const noexcept { return !(o < *this); }
  constexpr bool operator>(const BitVec& o) const noexcept { return o < *this; }
  constexpr bool operator>=(const BitVec& o) const noexcept { return !(*this < o); }
};

template <uint32_t W>
struct Storage {
  using type = std::conditional_t<(W <= 8), uint8_t,
               std::conditional_t<(W <= 16), uint16_t,
               std::conditional_t<(W <= 32), uint32_t,
               std::conditional_t<(W <= 64), uint64_t,
               std::conditional_t<(W <= 128), u128_t, BitVec<W>>>>>>;
};
template <uint32_t W> using storage_t = typename Storage<W>::type;
template <uint32_t W>
using param_t = std::conditional_t<(W <= 128), storage_t<W>, const BitVec<W>&>;

template <uint32_t W>
constexpr storage_t<W> mask(storage_t<W> x) noexcept {
  if constexpr (W == 0) {
    return 0;
  } else if constexpr (W <= 64) {
    if constexpr (W == 64) return x;
    else return static_cast<storage_t<W>>(x & ((uint64_t(1) << W) - 1));
  } else if constexpr (W <= 128) {
    if constexpr (W == 128) return x;
    else return x & ((u128_t(1) << W) - 1);
  } else {
    x.mask_top();
    return x;
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_not(param_t<W> a) noexcept {
  if constexpr (W <= 128) {
    return mask<W>(static_cast<storage_t<W>>(~a));
  } else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = ~a.w[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr uint8_t log_not(param_t<W> a) noexcept {
  if constexpr (W <= 128) return uint8_t(a == 0);
  else return uint8_t(!a.nonzero());
}

template <uint32_t W>
constexpr uint8_t red_and(param_t<W> a) noexcept {
  if constexpr (W == 0) return 1;
  else if constexpr (W <= 64) {
    constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
    return uint8_t(static_cast<uint64_t>(a) == m);
  } else if constexpr (W <= 128) {
    constexpr u128_t m = (W == 128) ? ~u128_t(0) : ((u128_t(1) << W) - 1);
    return uint8_t(a == m);
  } else {
    for (size_t i = 0; i + 1 < BitVec<W>::NW; ++i) if (a.w[i] != ~uint64_t(0)) return 0;
    return uint8_t(a.w[BitVec<W>::NW - 1] == BitVec<W>::TOP_MASK);
  }
}

template <uint32_t W>
constexpr uint8_t red_or(param_t<W> a) noexcept {
  if constexpr (W <= 128) return uint8_t(a != 0);
  else return uint8_t(a.nonzero());
}

template <uint32_t W>
constexpr uint8_t red_xor(param_t<W> a) noexcept {
  if constexpr (W <= 64) {
    return uint8_t(__builtin_parityll(static_cast<unsigned long long>(a)));
  } else if constexpr (W <= 128) {
    uint64_t x = static_cast<uint64_t>(a) ^ static_cast<uint64_t>(a >> 64);
    return uint8_t(__builtin_parityll(x));
  } else {
    uint64_t x = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) x ^= a.w[i];
    return uint8_t(__builtin_parityll(x));
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_and(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a & b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] & b.w[i];
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_or(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a | b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] | b.w[i];
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_xor(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a ^ b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] ^ b.w[i];
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> add(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a + b));
  else {
    BitVec<W> r{};
    u128_t carry = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      u128_t s = u128_t(a.w[i]) + u128_t(b.w[i]) + carry;
      r.w[i] = static_cast<uint64_t>(s);
      carry = s >> 64;
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> sub(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a - b));
  else {
    BitVec<W> r{};
    u128_t borrow = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      u128_t av = u128_t(a.w[i]);
      u128_t bv = u128_t(b.w[i]) + borrow;
      r.w[i] = static_cast<uint64_t>(av - bv);
      borrow = (av < bv) ? 1 : 0;
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> mul(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a * b));
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      u128_t carry = 0;
      for (size_t j = 0; i + j < BitVec<W>::NW; ++j) {
        u128_t prod = u128_t(a.w[i]) * u128_t(b.w[j]) + u128_t(r.w[i + j]) + carry;
        r.w[i + j] = static_cast<uint64_t>(prod);
        carry = prod >> 64;
      }
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> udiv(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) {
    return (b == 0) ? storage_t<W>(0) : static_cast<storage_t<W>>(a / b);
  } else {
    if (!b.nonzero()) return BitVec<W>{};
    BitVec<W> q{}, rem{};
    for (uint32_t i = W; i-- > 0;) {
      for (size_t k = BitVec<W>::NW; k-- > 0;) {
        rem.w[k] = (rem.w[k] << 1) | ((k > 0) ? (rem.w[k - 1] >> 63) : 0);
      }
      rem.w[0] |= uint64_t(a.get_bit(i));
      rem.mask_top();
      if (rem >= b) {
        rem = sub<W>(rem, b);
        q.set_bit(i, true);
      }
    }
    return q;
  }
}

template <uint32_t W>
constexpr storage_t<W> urem(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) {
    return (b == 0) ? storage_t<W>(0) : static_cast<storage_t<W>>(a % b);
  } else {
    if (!b.nonzero()) return BitVec<W>{};
    BitVec<W> rem{};
    for (uint32_t i = W; i-- > 0;) {
      for (size_t k = BitVec<W>::NW; k-- > 0;) {
        rem.w[k] = (rem.w[k] << 1) | ((k > 0) ? (rem.w[k - 1] >> 63) : 0);
      }
      rem.w[0] |= uint64_t(a.get_bit(i));
      rem.mask_top();
      if (rem >= b) rem = sub<W>(rem, b);
    }
    return rem;
  }
}

template <typename ShT>
constexpr uint64_t to_shift_amt(const ShT& s) noexcept {
  if constexpr (std::is_integral_v<ShT> || std::is_same_v<ShT, u128_t>) {
    return (s >= 0x1000000ULL) ? 0x1000000ULL : static_cast<uint64_t>(s);
  } else {
    for (size_t i = 1; i < ShT::NW; ++i) if (s.w[i] != 0) return 0x1000000ULL;
    return s.w[0];
  }
}

template <uint32_t W, typename ShT>
constexpr storage_t<W> shl(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if (sh >= W) return storage_t<W>{};
  if constexpr (W <= 128) {
    return mask<W>(static_cast<storage_t<W>>(a << sh));
  } else {
    BitVec<W> r{};
    uint32_t ws = static_cast<uint32_t>(sh / 64);
    uint32_t bs = static_cast<uint32_t>(sh % 64);
    for (size_t i = ws; i < BitVec<W>::NW; ++i) {
      r.w[i] = a.w[i - ws] << bs;
      if (bs != 0 && i > ws) r.w[i] |= a.w[i - ws - 1] >> (64 - bs);
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, typename ShT>
constexpr storage_t<W> lshr(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if (sh >= W) return storage_t<W>{};
  if constexpr (W <= 128) {
    return static_cast<storage_t<W>>(a >> sh);
  } else {
    BitVec<W> r{};
    uint32_t ws = static_cast<uint32_t>(sh / 64);
    uint32_t bs = static_cast<uint32_t>(sh % 64);
    for (size_t i = 0; i + ws < BitVec<W>::NW; ++i) {
      r.w[i] = a.w[i + ws] >> bs;
      if (bs != 0 && i + ws + 1 < BitVec<W>::NW) r.w[i] |= a.w[i + ws + 1] << (64 - bs);
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, typename ShT>
constexpr storage_t<W> ashr(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if constexpr (W <= 64) {
    constexpr uint32_t shift_top = 64 - W;
    int64_t s = static_cast<int64_t>(static_cast<uint64_t>(a) << shift_top) >> shift_top;
    if (sh >= W) return mask<W>(static_cast<storage_t<W>>(s < 0 ? ~uint64_t(0) : uint64_t(0)));
    return mask<W>(static_cast<storage_t<W>>(s >> sh));
  } else if constexpr (W <= 128) {
    constexpr uint32_t shift_top = 128 - W;
    i128_t s = static_cast<i128_t>(a << shift_top) >> shift_top;
    if (sh >= W) return mask<W>(s < 0 ? ~u128_t(0) : u128_t(0));
    return mask<W>(static_cast<u128_t>(s >> sh));
  } else {
    // Sign-extend the partial top word before shifting across word boundaries.
    // Shifting by W-1 already produces the all-sign-bits result for larger shifts.
    constexpr size_t top = BitVec<W>::NW - 1;
    constexpr uint32_t pad = BitVec<W>::NW * 64 - W;
    const int64_t high = static_cast<int64_t>(a.w[top] << pad) >> pad;
    if (sh >= W) sh = W - 1;
    const size_t ws = sh / 64;
    const unsigned bs = sh % 64;
    const size_t last = top - ws;
    BitVec<W> r{};
    for (size_t i = 0; i < last; ++i) {
      const size_t j = i + ws;
      const uint64_t upper = j + 1 == top ? static_cast<uint64_t>(high) : a.w[j + 1];
      r.w[i] = static_cast<uint64_t>(make_u128(upper, a.w[j]) >> bs);
    }
    r.w[last] = static_cast<uint64_t>(high >> bs);
    for (size_t i = last + 1; i <= top; ++i) r.w[i] = static_cast<uint64_t>(high >> 63);
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr uint8_t slt(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 64) {
    constexpr uint32_t st = 64 - W;
    int64_t sa = static_cast<int64_t>(static_cast<uint64_t>(a) << st) >> st;
    int64_t sb = static_cast<int64_t>(static_cast<uint64_t>(b) << st) >> st;
    return uint8_t(sa < sb);
  } else if constexpr (W <= 128) {
    constexpr uint32_t st = 128 - W;
    i128_t sa = static_cast<i128_t>(a << st) >> st;
    i128_t sb = static_cast<i128_t>(b << st) >> st;
    return uint8_t(sa < sb);
  } else {
    bool na = a.sign_bit(), nb = b.sign_bit();
    if (na != nb) return uint8_t(na);
    return uint8_t(a < b);
  }
}
template <uint32_t W> constexpr uint8_t slte(param_t<W> a, param_t<W> b) noexcept { return uint8_t(!slt<W>(b, a)); }
template <uint32_t W> constexpr uint8_t sgt(param_t<W> a, param_t<W> b) noexcept { return slt<W>(b, a); }
template <uint32_t W> constexpr uint8_t sgte(param_t<W> a, param_t<W> b) noexcept { return uint8_t(!slt<W>(a, b)); }

template <uint32_t FromW, uint32_t ToW>
constexpr storage_t<ToW> zext(param_t<FromW> a) noexcept {
  if constexpr (FromW <= 128 && ToW <= 128) {
    return mask<ToW>(static_cast<storage_t<ToW>>(a));
  } else if constexpr (FromW <= 64 && ToW > 128) {
    return BitVec<ToW>::from_u64(static_cast<uint64_t>(a));
  } else if constexpr (FromW <= 128 && ToW > 128) {
    return BitVec<ToW>::from_u128(static_cast<u128_t>(a));
  } else if constexpr (FromW > 128 && ToW <= 64) {
    return mask<ToW>(static_cast<storage_t<ToW>>(a.w[0]));
  } else if constexpr (FromW > 128 && ToW <= 128) {
    return mask<ToW>(make_u128(a.w[1], a.w[0]));
  } else {
    BitVec<ToW> r{};
    constexpr size_t n = (BitVec<FromW>::NW < BitVec<ToW>::NW) ? BitVec<FromW>::NW : BitVec<ToW>::NW;
    for (size_t i = 0; i < n; ++i) r.w[i] = a.w[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t FromW, uint32_t ToW>
constexpr storage_t<ToW> sext(param_t<FromW> a) noexcept {
  if constexpr (ToW <= FromW) {
    return zext<FromW, ToW>(a);
  } else if constexpr (FromW <= 64 && ToW <= 64) {
    constexpr uint32_t st = 64 - FromW;
    int64_t s = static_cast<int64_t>(static_cast<uint64_t>(a) << st) >> st;
    return mask<ToW>(static_cast<storage_t<ToW>>(s));
  } else if constexpr (FromW <= 128 && ToW <= 128) {
    constexpr uint32_t st = 128 - FromW;
    i128_t s = static_cast<i128_t>(static_cast<u128_t>(a) << st) >> st;
    return mask<ToW>(static_cast<storage_t<ToW>>(s));
  } else {
    auto r = zext<FromW, ToW>(a);
    bool neg = false;
    if constexpr (FromW <= 64) neg = ((static_cast<uint64_t>(a) >> (FromW - 1)) & 1ULL) != 0;
    else if constexpr (FromW <= 128) neg = ((static_cast<u128_t>(a) >> (FromW - 1)) & 1) != 0;
    else neg = a.sign_bit();
    if (neg) {
      if constexpr (ToW <= 128) {
        r = mask<ToW>(static_cast<storage_t<ToW>>(r | (~u128_t(0) << FromW)));
      } else {
        for (uint32_t b = FromW; b < ToW; ++b) r.set_bit(b, true);
      }
    }
    return r;
  }
}

template <uint32_t SrcW, uint32_t Hi, uint32_t Lo>
constexpr storage_t<Hi - Lo + 1> slice(param_t<SrcW> a) noexcept {
  constexpr uint32_t OutW = Hi - Lo + 1;
  if constexpr (SrcW <= 128 && OutW <= 128) {
    return mask<OutW>(static_cast<storage_t<OutW>>(a >> Lo));
  } else {
    constexpr size_t ws = Lo / 64;
    constexpr uint32_t bs = Lo % 64;
    if constexpr (OutW <= 64) {
      uint64_t w0 = a.w[ws] >> bs;
      if constexpr (bs + OutW > 64 && ws + 1 < BitVec<SrcW>::NW) {
        w0 |= a.w[ws + 1] << (64 - bs);
      }
      return mask<OutW>(static_cast<storage_t<OutW>>(w0));
    } else if constexpr (OutW <= 128) {
      uint64_t w0 = a.w[ws] >> bs;
      if constexpr (bs != 0 && ws + 1 < BitVec<SrcW>::NW) {
        w0 |= a.w[ws + 1] << (64 - bs);
      }
      uint64_t w1 = 0;
      if constexpr (ws + 1 < BitVec<SrcW>::NW) {
        w1 = a.w[ws + 1] >> bs;
        if constexpr (bs + OutW > 128 && ws + 2 < BitVec<SrcW>::NW) {
          w1 |= a.w[ws + 2] << (64 - bs);
        }
      }
      return mask<OutW>(make_u128(w1, w0));
    } else {
      BitVec<OutW> r{};
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
        if (ws + i < BitVec<SrcW>::NW) {
          uint64_t word = a.w[ws + i] >> bs;
          if constexpr (bs != 0) {
            if (ws + i + 1 < BitVec<SrcW>::NW) {
              word |= a.w[ws + i + 1] << (64 - bs);
            }
          }
          r.w[i] = word;
        }
      }
      r.mask_top();
      return r;
    }
  }
}

template <uint32_t DstW, uint32_t Lo, uint32_t SW>
constexpr void set_slice_in_place(storage_t<DstW>& dst, param_t<SW> val) noexcept {
  if constexpr (DstW <= 64) {
    constexpr uint64_t sm = (SW == 64) ? ~uint64_t(0) : ((uint64_t(1) << SW) - 1);
    uint64_t cleared = static_cast<uint64_t>(dst) & ~(sm << Lo);
    uint64_t inserted = (static_cast<uint64_t>(val) & sm) << Lo;
    dst = mask<DstW>(static_cast<storage_t<DstW>>(cleared | inserted));
  } else if constexpr (DstW <= 128) {
    constexpr u128_t sm = (SW == 128) ? ~u128_t(0) : ((u128_t(1) << SW) - 1);
    u128_t cleared = dst & ~(sm << Lo);
    u128_t inserted = (static_cast<u128_t>(val) & sm) << Lo;
    dst = mask<DstW>(cleared | inserted);
  } else {
    constexpr size_t ws = Lo / 64;
    constexpr uint32_t bs = Lo % 64;
    if constexpr (SW <= 64) {
      constexpr uint64_t sm = (SW == 64) ? ~uint64_t(0) : ((uint64_t(1) << SW) - 1);
      uint64_t v = static_cast<uint64_t>(val) & sm;
      if constexpr (bs + SW <= 64) {
        if constexpr (ws < BitVec<DstW>::NW) {
          constexpr uint64_t m0 = sm << bs;
          dst.w[ws] = (dst.w[ws] & ~m0) | (v << bs);
        }
      } else {
        constexpr uint32_t lo_bits = 64 - bs;
        constexpr uint32_t hi_bits = SW - lo_bits;
        constexpr uint64_t m0 = ~uint64_t(0) << bs;
        constexpr uint64_t m1 = (uint64_t(1) << hi_bits) - 1;
        if constexpr (ws < BitVec<DstW>::NW) {
          dst.w[ws] = (dst.w[ws] & ~m0) | (v << bs);
        }
        if constexpr (ws + 1 < BitVec<DstW>::NW) {
          dst.w[ws + 1] = (dst.w[ws + 1] & ~m1) | (v >> lo_bits);
        }
      }
    } else if constexpr (SW <= 128) {
      set_slice_in_place<DstW, Lo, 64>(dst, static_cast<uint64_t>(val));
      set_slice_in_place<DstW, Lo + 64, SW - 64>(
          dst, static_cast<storage_t<SW - 64>>(val >> 64));
    } else {
      constexpr size_t full = SW / 64;
      constexpr uint32_t rem = SW % 64;
      for (size_t i = 0; i < full; ++i) {
        uint64_t v = val.w[i];
        if constexpr (bs == 0) {
          if (ws + i < BitVec<DstW>::NW) dst.w[ws + i] = v;
        } else {
          constexpr uint64_t m0 = ~uint64_t(0) << bs;
          if (ws + i < BitVec<DstW>::NW) {
            dst.w[ws + i] = (dst.w[ws + i] & ~m0) | (v << bs);
          }
          if (ws + i + 1 < BitVec<DstW>::NW) {
            dst.w[ws + i + 1] = (dst.w[ws + i + 1] & m0) | (v >> (64 - bs));
          }
        }
      }
      if constexpr (rem != 0) {
        set_slice_in_place<DstW, Lo + static_cast<uint32_t>(full * 64), rem>(
            dst, static_cast<storage_t<rem>>(val.w[full]));
      }
    }
    if constexpr (Lo + SW > DstW) dst.mask_top();
  }
}

[[gnu::always_inline]] inline constexpr void set_bv_u64_split(
    uint64_t& w0, uint64_t& w1, uint32_t bs, uint32_t sw, uint64_t v) noexcept {
  uint32_t lo_bits = 64U - bs;
  uint32_t hi_bits = sw - lo_bits;
  uint64_t m0 = ~uint64_t(0) << bs;
  uint64_t m1 = (uint64_t(1) << hi_bits) - 1;
  w0 = (w0 & ~m0) | (v << bs);
  w1 = (w1 & ~m1) | (v >> lo_bits);
}

template <uint32_t DstW, uint32_t Lo, uint32_t SW>
constexpr storage_t<DstW> set_slice(storage_t<DstW> dst, param_t<SW> val) noexcept {
  set_slice_in_place<DstW, Lo, SW>(dst, val);
  return dst;
}

template <uint32_t ElemW, uint32_t Count, uint32_t OutW>
constexpr storage_t<OutW> repeat(param_t<ElemW> a) noexcept {
  storage_t<OutW> r{};
  for (uint32_t i = 0; i < Count; ++i) {
    if constexpr (OutW <= 128) {
      r = static_cast<storage_t<OutW>>(r | (static_cast<storage_t<OutW>>(a) << (i * ElemW)));
    } else {
      for (uint32_t b = 0; b < ElemW; ++b) {
        bool bit = false;
        if constexpr (ElemW <= 64) bit = ((static_cast<uint64_t>(a) >> b) & 1ULL) != 0;
        else if constexpr (ElemW <= 128) bit = ((static_cast<u128_t>(a) >> b) & 1) != 0;
        else bit = a.get_bit(b);
        r.set_bit(i * ElemW + b, bit);
      }
    }
  }
  return mask<OutW>(r);
}

template <uint32_t SrcW, uint32_t OutW>
constexpr storage_t<OutW> runtime_slice(param_t<SrcW> a, uint32_t lo) noexcept {
  if constexpr (SrcW <= 128 && OutW <= 128) {
    return mask<OutW>(static_cast<storage_t<OutW>>(a >> lo));
  } else {
    uint32_t ws = lo >> 6;
    uint32_t bs = lo & 63u;
    if constexpr (OutW <= 64) {
      uint64_t w0 = a.w[ws] >> bs;
      if (bs + OutW > 64u && ws + 1 < BitVec<SrcW>::NW) {
        w0 |= a.w[ws + 1] << (64u - bs);
      }
      return mask<OutW>(static_cast<storage_t<OutW>>(w0));
    } else if constexpr (OutW <= 128) {
      uint64_t w0 = a.w[ws] >> bs;
      if (bs != 0 && ws + 1 < BitVec<SrcW>::NW) {
        w0 |= a.w[ws + 1] << (64u - bs);
      }
      uint64_t w1 = (ws + 1 < BitVec<SrcW>::NW) ? (a.w[ws + 1] >> bs) : 0;
      if (bs + OutW > 128u && ws + 2 < BitVec<SrcW>::NW) {
        w1 |= a.w[ws + 2] << (64u - bs);
      }
      return mask<OutW>(make_u128(w1, w0));
    } else {
      BitVec<OutW> r{};
      if (bs == 0) {
        for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
          if (ws + i < BitVec<SrcW>::NW) r.w[i] = a.w[ws + i];
        }
      } else {
        for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
          uint64_t word = (ws + i < BitVec<SrcW>::NW) ? (a.w[ws + i] >> bs) : 0;
          if (ws + i + 1 < BitVec<SrcW>::NW) word |= a.w[ws + i + 1] << (64u - bs);
          r.w[i] = word;
        }
      }
      r.mask_top();
      return r;
    }
  }
}

template <uint32_t DstW>
constexpr void set_word_bits_at(BitVec<DstW>& dst, uint32_t bit, uint64_t v, uint32_t w) noexcept {
  uint32_t wi = bit >> 6;
  uint32_t bo = bit & 63u;
  uint64_t m = (w == 64) ? ~uint64_t(0) : ((uint64_t(1) << w) - 1);
  v &= m;
  if (bo == 0) {
    if (w == 64) {
      if (wi < BitVec<DstW>::NW) dst.w[wi] = v;
    } else if (wi < BitVec<DstW>::NW) {
      dst.w[wi] = (dst.w[wi] & ~m) | v;
    }
  } else if (bo + w <= 64u) {
    if (wi < BitVec<DstW>::NW) {
      dst.w[wi] = (dst.w[wi] & ~(m << bo)) | (v << bo);
    }
  } else {
    uint64_t m0 = ~uint64_t(0) << bo;
    uint32_t rem = bo + w - 64u;
    uint64_t hi_mask = (rem == 64) ? ~uint64_t(0) : ((uint64_t(1) << rem) - 1);
    if (wi < BitVec<DstW>::NW) dst.w[wi] = (dst.w[wi] & ~m0) | (v << bo);
    if (wi + 1 < BitVec<DstW>::NW) dst.w[wi + 1] = (dst.w[wi + 1] & ~hi_mask) | (v >> (64u - bo));
  }
}

template <uint32_t DstW, uint32_t SW>
constexpr void runtime_set_slice_in_place(storage_t<DstW>& dst, uint32_t lo, param_t<SW> val) noexcept {
  if constexpr (DstW <= 128) {
    constexpr storage_t<DstW> elem_mask = (SW >= DstW) ? ~storage_t<DstW>(0)
        : ((storage_t<DstW>(1) << SW) - 1);
    storage_t<DstW> v = static_cast<storage_t<DstW>>(val) & elem_mask;
    dst = static_cast<storage_t<DstW>>((dst & ~(elem_mask << lo)) | (v << lo));
  } else if constexpr (SW <= 64) {
    set_word_bits_at<DstW>(dst, lo, static_cast<uint64_t>(val), SW);
  } else if constexpr (SW <= 128) {
    set_word_bits_at<DstW>(dst, lo, static_cast<uint64_t>(val), 64);
    set_word_bits_at<DstW>(dst, lo + 64u, static_cast<uint64_t>(val >> 64), SW - 64);
  } else {
    constexpr size_t full = SW / 64;
    constexpr uint32_t rem = SW % 64;
    for (size_t i = 0; i < full; ++i) {
      set_word_bits_at<DstW>(dst, lo + static_cast<uint32_t>(i * 64), val.w[i], 64);
    }
    if constexpr (rem != 0) {
      set_word_bits_at<DstW>(dst, lo + static_cast<uint32_t>(full * 64), val.w[full], rem);
    }
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool DefaultZero, bool ExactPow2 = false>
constexpr storage_t<ElemW> select_strided(param_t<W> base, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) {
      if constexpr (DefaultZero) return storage_t<ElemW>{};
      else idx = N - 1;
    }
  }
  if constexpr (W <= 128) {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return mask<ElemW>(static_cast<storage_t<ElemW>>(base >> bit));
  } else if constexpr (ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    return static_cast<uint32_t>(base.w[slot >> 1] >> ((slot & 1u) * 32u));
  } else if constexpr (ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    return base.w[(BaseLo / 64) + static_cast<uint32_t>(idx)];
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return runtime_slice<W, ElemW>(base, bit);
  }
}

template <uint32_t DstW, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool ExactPow2 = false>
constexpr void set_slice_strided(storage_t<DstW>& dst, uint64_t idx, param_t<ElemW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) return;
  }
  uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
  if constexpr (DstW > 128 && ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    uint32_t wi = slot >> 1;
    uint32_t sh = (slot & 1u) * 32u;
    dst.w[wi] = (dst.w[wi] & ~(0xFFFFFFFFULL << sh)) | (static_cast<uint64_t>(static_cast<uint32_t>(val)) << sh);
  } else if constexpr (DstW > 128 && ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    dst.w[(BaseLo / 64) + static_cast<uint32_t>(idx)] = static_cast<uint64_t>(val);
  } else {
    runtime_set_slice_in_place<DstW, ElemW>(dst, bit, val);
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool GuaranteedOneHot>
constexpr storage_t<ElemW> select_onehot_strided(param_t<W> base, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<ElemW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<ElemW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx);
    }
    storage_t<ElemW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = neo_sim::bit_or<ElemW>(acc, select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx));
    }
    return acc;
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool DefaultZero, bool ExactPow2 = false, size_t N>
[[gnu::always_inline]] inline constexpr storage_t<SubW> select_array(
    const std::array<storage_t<ElemW>, N>& arr, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) {
      if constexpr (DefaultZero) return storage_t<SubW>{};
      else idx = Count - 1;
    }
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    constexpr bool Pow2Mask = ExactPow2 && (Count > 0u) && ((Count & (Count - 1u)) == 0u);
    const uint32_t safe_idx = Pow2Mask ? (static_cast<uint32_t>(idx) & (Count - 1u))
                                       : static_cast<uint32_t>(idx);
    const auto v = arr[Elem0 + safe_idx * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) {
      return v;
    } else {
      return slice<ElemW, FieldLo + SubW - 1, FieldLo>(v);
    }
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    uint32_t ei = bit / ElemW;
    uint32_t fl = bit % ElemW;
    return runtime_slice<ElemW, SubW>(arr[ei], fl);
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool ExactPow2 = false, size_t N>
[[gnu::always_inline]] inline constexpr void set_array_strided(
    std::array<storage_t<ElemW>, N>& arr, uint64_t idx, param_t<SubW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) return;
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    auto& dst = arr[Elem0 + static_cast<uint32_t>(idx) * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) {
      dst = mask<ElemW>(static_cast<storage_t<ElemW>>(val));
    } else {
      set_slice_in_place<ElemW, FieldLo, SubW>(dst, val);
    }
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    uint32_t ei = bit / ElemW;
    uint32_t fl = bit % ElemW;
    runtime_set_slice_in_place<ElemW, SubW>(arr[ei], fl, val);
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool GuaranteedOneHot, size_t N>
[[gnu::always_inline]] inline constexpr storage_t<SubW> select_onehot_array(
    const std::array<storage_t<ElemW>, N>& arr, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<SubW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<SubW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
    }
    storage_t<SubW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = neo_sim::bit_or<SubW>(acc, select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx));
    }
    return acc;
  }
}

template <uint32_t InW, uint32_t OutW, uint32_t BaseVal>
constexpr storage_t<OutW> priority_index(uint64_t x) noexcept {
  if (x == 0) return storage_t<OutW>{};
  return mask<OutW>(static_cast<storage_t<OutW>>(BaseVal + static_cast<uint32_t>(std::countr_zero(x))));
}

template <uint32_t InW, uint32_t OutW, uint32_t BaseVal>
constexpr storage_t<OutW> priority_option(uint64_t x) noexcept {
  if (x == 0) return storage_t<OutW>{};
  uint64_t idx = BaseVal + static_cast<uint32_t>(std::countr_zero(x));
  return mask<OutW>(static_cast<storage_t<OutW>>((idx << 1) | 1ULL));
}

template <uint32_t W>
constexpr storage_t<W> bitreverse(uint64_t x) noexcept {
  static_assert(W >= 1 && W <= 64);
  constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
  x &= m;
#if defined(__clang__) && defined(__has_builtin)
#if __has_builtin(__builtin_bitreverse64)
  uint64_t r = __builtin_bitreverse64(x);
#else
  uint64_t r = x;
  r = ((r & 0x5555555555555555ULL) << 1) | ((r >> 1) & 0x5555555555555555ULL);
  r = ((r & 0x3333333333333333ULL) << 2) | ((r >> 2) & 0x3333333333333333ULL);
  r = ((r & 0x0F0F0F0F0F0F0F0FULL) << 4) | ((r >> 4) & 0x0F0F0F0F0F0F0F0FULL);
  r = ((r & 0x00FF00FF00FF00FFULL) << 8) | ((r >> 8) & 0x00FF00FF00FF00FFULL);
  r = ((r & 0x0000FFFF0000FFFFULL) << 16) | ((r >> 16) & 0x0000FFFF0000FFFFULL);
  r = (r << 32) | (r >> 32);
#endif
#else
  uint64_t r = x;
  r = ((r & 0x5555555555555555ULL) << 1) | ((r >> 1) & 0x5555555555555555ULL);
  r = ((r & 0x3333333333333333ULL) << 2) | ((r >> 2) & 0x3333333333333333ULL);
  r = ((r & 0x0F0F0F0F0F0F0F0FULL) << 4) | ((r >> 4) & 0x0F0F0F0F0F0F0F0FULL);
  r = ((r & 0x00FF00FF00FF00FFULL) << 8) | ((r >> 8) & 0x00FF00FF00FF00FFULL);
  r = ((r & 0x0000FFFF0000FFFFULL) << 16) | ((r >> 16) & 0x0000FFFF0000FFFFULL);
  r = (r << 32) | (r >> 32);
#endif
  return static_cast<storage_t<W>>(r >> (64U - W));
}

template <uint32_t W>
constexpr storage_t<W> highest_one(uint64_t x) noexcept {
  static_assert(W >= 1 && W <= 64);
  constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
  x &= m;
  if (x == 0) return storage_t<W>{};
  return static_cast<storage_t<W>>(1ULL << (63U - static_cast<uint32_t>(std::countl_zero(x))));
}

[[gnu::always_inline]] inline constexpr uint64_t expand_byte_mask8(uint8_t m) noexcept {
  uint64_t x = static_cast<uint64_t>(m);
  x = (x | (x << 28)) & 0x0000000F0000000FULL;
  x = (x | (x << 14)) & 0x0003000300030003ULL;
  x = (x | (x << 7)) & 0x0101010101010101ULL;
  return x * 0xFFULL;
}

template <uint32_t W>
[[gnu::always_inline]] inline constexpr void write_masked_bytes(
    storage_t<W>& dst, param_t<W> data, uint64_t wm) noexcept {
  static_assert(W >= 8 && (W % 8) == 0 && W <= 512);
  if constexpr (W <= 64) {
    uint64_t bm = expand_byte_mask8(static_cast<uint8_t>(wm));
    if constexpr (W < 64) bm &= ((uint64_t(1) << W) - 1);
    dst = static_cast<storage_t<W>>((static_cast<uint64_t>(dst) & ~bm) |
                                    (static_cast<uint64_t>(data) & bm));
  } else if constexpr (W <= 128) {
    u128_t bm = static_cast<u128_t>(expand_byte_mask8(static_cast<uint8_t>(wm))) |
                (static_cast<u128_t>(expand_byte_mask8(static_cast<uint8_t>(wm >> 8))) << 64);
    if constexpr (W < 128) bm &= ((u128_t(1) << W) - 1);
    dst = (dst & ~bm) | (data & bm);
  } else {
    for (size_t wi = 0; wi < BitVec<W>::NW && (wi * 8U) < 64U; ++wi) {
      uint8_t bmask = static_cast<uint8_t>(wm >> (wi * 8U));
      if (bmask != 0) {
        uint64_t bm = expand_byte_mask8(bmask);
        if (wi + 1 == BitVec<W>::NW) bm &= BitVec<W>::TOP_MASK;
        dst.w[wi] = (dst.w[wi] & ~bm) | (data.w[wi] & bm);
      }
    }
  }
}

} // namespace neo_sim
#endif // NEO_SIM_RUNTIME_DEFINED
"#;

pub(crate) const CPP_TRACE_HELPERS: &str = r#"
#ifndef NEO_SIM_TRACE_HELPERS_DEFINED
#define NEO_SIM_TRACE_HELPERS_DEFINED
namespace neo_sim {

template <uint32_t W>
inline void to_hex_into(param_t<W> v, std::string& out) {
  static constexpr char kHex[] = "0123456789abcdef";
  if constexpr (W <= 64) {
    uint64_t x = static_cast<uint64_t>(v);
    if (x == 0) {
      out.assign(1, '0');
      return;
    }
    char buf[16];
    int n = 0;
    while (x != 0) {
      buf[n++] = kHex[x & 0xFU];
      x >>= 4;
    }
    out.resize(static_cast<size_t>(n));
    for (int i = 0; i < n; ++i) out[i] = buf[n - 1 - i];
  } else if constexpr (W <= 128) {
    u128_t x = static_cast<u128_t>(v);
    if (x == 0) {
      out.assign(1, '0');
      return;
    }
    char buf[32];
    int n = 0;
    while (x != 0) {
      buf[n++] = kHex[static_cast<unsigned>(x & 0xFU)];
      x >>= 4;
    }
    out.resize(static_cast<size_t>(n));
    for (int i = 0; i < n; ++i) out[i] = buf[n - 1 - i];
  } else {
    constexpr uint32_t nibbles = (W + 3) / 4;
    out.clear();
    if (out.capacity() < nibbles) out.reserve(nibbles);
    bool started = false;
    for (uint32_t ni = nibbles; ni-- > 0;) {
      unsigned nib = 0;
      for (uint32_t b = 0; b < 4; ++b) {
        uint32_t bit = ni * 4 + b;
        if (bit < W && v.get_bit(bit)) nib |= (1U << b);
      }
      if (nib != 0 || started || ni == 0) {
        started = true;
        out.push_back(kHex[nib]);
      }
    }
  }
}

template <uint32_t W>
inline std::string to_hex(param_t<W> v) {
  std::string s;
  to_hex_into<W>(v, s);
  return s;
}

template <uint32_t W>
inline void to_bin_into(param_t<W> v, std::string& out) {
  out.resize(W);
  if constexpr (W <= 64) {
    uint64_t x = static_cast<uint64_t>(v);
    for (uint32_t i = 0; i < W; ++i) {
      out[W - 1 - i] = ((x >> i) & 1ULL) ? '1' : '0';
    }
  } else if constexpr (W <= 128) {
    u128_t x = static_cast<u128_t>(v);
    for (uint32_t i = 0; i < W; ++i) {
      out[W - 1 - i] = ((x >> i) & 1U) ? '1' : '0';
    }
  } else {
    for (uint32_t i = 0; i < W; ++i) {
      out[W - 1 - i] = v.get_bit(i) ? '1' : '0';
    }
  }
}

template <uint32_t W>
inline std::string to_bin(param_t<W> v) {
  std::string s;
  to_bin_into<W>(v, s);
  return s;
}

template <uint32_t W>
inline storage_t<W> from_hex(const char* hex) noexcept {
  if (!hex) return storage_t<W>{};
  if (hex[0] == '0' && (hex[1] == 'x' || hex[1] == 'X')) hex += 2;
  auto hex_val = [](char c) noexcept -> int {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
  };
  if constexpr (W <= 64) {
    uint64_t x = 0;
    for (const char* p = hex; *p; ++p) {
      int d = hex_val(*p);
      if (d >= 0) x = (x << 4) | static_cast<uint64_t>(d);
    }
    return mask<W>(static_cast<storage_t<W>>(x));
  } else if constexpr (W <= 128) {
    u128_t x = 0;
    for (const char* p = hex; *p; ++p) {
      int d = hex_val(*p);
      if (d >= 0) x = (x << 4) | static_cast<u128_t>(d);
    }
    return mask<W>(x);
  } else {
    BitVec<W> r{};
    // Collect valid hex digits, then place LSB-first.
    std::string digits;
    for (const char* p = hex; *p; ++p) {
      int d = hex_val(*p);
      if (d >= 0) digits.push_back(static_cast<char>(d));
    }
    uint32_t bit = 0;
    for (size_t i = digits.size(); i-- > 0 && bit < W;) {
      unsigned nib = static_cast<unsigned>(digits[i]);
      for (uint32_t b = 0; b < 4 && bit < W; ++b, ++bit) {
        if ((nib >> b) & 1U) r.set_bit(bit, true);
      }
    }
    r.mask_top();
    return r;
  }
}

} // namespace neo_sim
#endif // NEO_SIM_TRACE_HELPERS_DEFINED
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::analyze_design;
    use crate::flatten::{
        ClockId, FlatClock, FlatDesign, FlatPort, FlatReset, FlatScope, FlatSeqBlock, FlatSignal,
        FlatTiming,
    };
    use neo_ir::{CaseItem, ClockEdge, IrAssign, SignalId};

    fn make_sig(id: u32, name: &str, kind: SignalKind, hw_type: HwType) -> FlatSignal {
        let width = hw_type.width();
        FlatSignal {
            id: FlatSigId(id),
            name: name.to_string(),
            path: vec![name.to_string()],
            kind,
            width,
            hw_type,
            timing: None,
        }
    }

    fn empty_flat() -> FlatDesign {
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
            signals: vec![],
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

    #[test]
    fn comb_idx_expr_width_and_unary_lowering() {
        let mut flat = empty_flat();
        flat.signals = vec![
            make_sig(0, "s4", SignalKind::Reg, HwType::Bits { width: 16 }),
            make_sig(1, "s16", SignalKind::Reg, HwType::Bits { width: 64 }),
            make_sig(2, "s80", SignalKind::Reg, HwType::Bits { width: 320 }),
            make_sig(3, "tbl160", SignalKind::Reg, HwType::Bits { width: 640 }),
            make_sig(4, "inv160", SignalKind::Reg, HwType::Bits { width: 160 }),
            make_sig(5, "idx_arr", SignalKind::Reg, HwType::Bits { width: 8 }),
        ];
        let analyzed = analyze_design(&flat, true).expect("analyze");
        let opts = SimOptions::default();
        let indep = ClockIndependenceInfo::empty(0);
        let shared = EmitShared::new_with_mt(&flat, &analyzed, &opts, None, &indep, &[]);
        let em = CppEmitter::new(&shared);
        let empty = HashMap::new();
        let empty_ring = HashMap::new();
        let scope = ReadScope::Member {
            overrides: &empty,
            ring_elem_overrides: &empty_ring,
        };

        let ss4 = CombIdxExpr::StridedSlice {
            sig: FlatSigId(0),
            base_w: 16,
            base_lo: 0,
            stride: 4,
            elem_w: 4,
        };
        let ss16 = CombIdxExpr::StridedSlice {
            sig: FlatSigId(1),
            base_w: 64,
            base_lo: 0,
            stride: 16,
            elem_w: 16,
        };
        let ss80 = CombIdxExpr::StridedSlice {
            sig: FlatSigId(2),
            base_w: 320,
            base_lo: 0,
            stride: 80,
            elem_w: 80,
        };
        let idx_slice = CombIdxExpr::StridedSlice {
            sig: FlatSigId(5),
            base_w: 8,
            base_lo: 0,
            stride: 2,
            elem_w: 2,
        };
        let dyn160 = CombIdxExpr::DynamicSelect {
            sig: FlatSigId(3),
            base_w: 640,
            base_lo: 0,
            stride: 160,
            elem_w: 160,
            count: 4,
            default_zero: false,
            exact_pow2: true,
            index: Box::new(idx_slice.clone()),
        };
        let inv160 = CombIdxExpr::Invariant(Expr::Signal {
            id: SignalId(4),
            width: 160,
        });

        assert_eq!(ss4.width(), 4);
        assert_eq!(dyn160.width(), 160);
        assert_eq!(inv160.width(), 160);
        assert_eq!(CombIdxExpr::LoopIndex { width: 3 }.width(), 3);

        let u_red_and = CombIdxExpr::Unary {
            op: UnaryOp::RedAnd,
            operand: Box::new(ss4.clone()),
            width: 1,
        };
        let u_red_xor16 = CombIdxExpr::Unary {
            op: UnaryOp::RedXor,
            operand: Box::new(ss16),
            width: 1,
        };
        let u_red_xor80 = CombIdxExpr::Unary {
            op: UnaryOp::RedXor,
            operand: Box::new(ss80),
            width: 1,
        };
        let u_log_not_dyn = CombIdxExpr::Unary {
            op: UnaryOp::LogNot,
            operand: Box::new(dyn160.clone()),
            width: 1,
        };
        let u_red_or_dyn = CombIdxExpr::Unary {
            op: UnaryOp::RedOr,
            operand: Box::new(dyn160),
            width: 1,
        };
        let u_log_not_inv = CombIdxExpr::Unary {
            op: UnaryOp::LogNot,
            operand: Box::new(inv160.clone()),
            width: 1,
        };
        let u_red_or_inv = CombIdxExpr::Unary {
            op: UnaryOp::RedOr,
            operand: Box::new(inv160),
            width: 1,
        };
        let u_bit_not = CombIdxExpr::Unary {
            op: UnaryOp::BitNot,
            operand: Box::new(ss4),
            width: 4,
        };
        assert_eq!(u_red_and.width(), 1);
        assert_eq!(u_bit_not.width(), 4);

        let s_ra = em.emit_comb_idx_expr(&u_red_and, "ci", 4, &scope).unwrap();
        assert!(s_ra.starts_with("neo_sim::red_and<4>("), "got: {s_ra}");
        assert!(!s_ra.contains("red_and<1>"), "got: {s_ra}");

        let s_rx16 = em.emit_comb_idx_expr(&u_red_xor16, "ci", 4, &scope).unwrap();
        assert!(s_rx16.starts_with("neo_sim::red_xor<16>("), "got: {s_rx16}");
        assert!(!s_rx16.contains("red_xor<1>"), "got: {s_rx16}");

        let s_rx80 = em.emit_comb_idx_expr(&u_red_xor80, "ci", 4, &scope).unwrap();
        assert!(s_rx80.starts_with("neo_sim::red_xor<80>("), "got: {s_rx80}");
        assert!(!s_rx80.contains("red_xor<1>"), "got: {s_rx80}");

        let s_lnd = em.emit_comb_idx_expr(&u_log_not_dyn, "ci", 4, &scope).unwrap();
        assert!(s_lnd.starts_with("neo_sim::log_not<160>("), "got: {s_lnd}");
        assert!(!s_lnd.contains("== 0"), "got: {s_lnd}");

        let s_rod = em.emit_comb_idx_expr(&u_red_or_dyn, "ci", 4, &scope).unwrap();
        assert!(s_rod.starts_with("neo_sim::red_or<160>("), "got: {s_rod}");
        assert!(!s_rod.contains("!= 0"), "got: {s_rod}");

        let s_lni = em.emit_comb_idx_expr(&u_log_not_inv, "ci", 4, &scope).unwrap();
        assert_eq!(s_lni, "neo_sim::log_not<160>(r_inv160)");

        let s_roi = em.emit_comb_idx_expr(&u_red_or_inv, "ci", 4, &scope).unwrap();
        assert_eq!(s_roi, "neo_sim::red_or<160>(r_inv160)");

        let s_bn = em.emit_comb_idx_expr(&u_bit_not, "ci", 4, &scope).unwrap();
        assert!(s_bn.starts_with("neo_sim::bit_not<4>("), "got: {s_bn}");
    }

    fn build_popcount_lte1_expr(hit_id: u32, p_count: u32, sum_w: u32) -> Expr {
        let leaves: Vec<Expr> = (0..p_count)
            .map(|b| {
                let sl = Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(hit_id),
                        width: p_count,
                    }),
                    hi: b,
                    lo: b,
                };
                if sum_w > 1 {
                    Expr::ZeroExtend {
                        operand: Box::new(sl),
                        width: sum_w,
                    }
                } else {
                    sl
                }
            })
            .collect();
        fn tree(slice: &[Expr], w: u32) -> Expr {
            if slice.len() == 1 {
                slice[0].clone()
            } else {
                let mid = slice.len() / 2;
                Expr::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(tree(&slice[..mid], w)),
                    rhs: Box::new(tree(&slice[mid..], w)),
                    width: w,
                }
            }
        }
        Expr::Binary {
            op: BinaryOp::ULte,
            lhs: Box::new(tree(&leaves, sum_w)),
            rhs: Box::new(Expr::Const(BitConst::from_u64(1, sum_w))),
            width: 1,
        }
    }

    #[test]
    fn extract_popcount_hit_sig_rejects_wrapping_sum_widths() {
        let hit = FlatSigId(7);
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 2, 1)),
            None
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 2, 2)),
            Some(hit)
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 3, 2)),
            Some(hit)
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 4, 2)),
            None
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 4, 3)),
            Some(hit)
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 63, 6)),
            Some(hit)
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 64, 6)),
            None
        );
        assert_eq!(
            CppEmitter::extract_popcount_hit_sig(&build_popcount_lte1_expr(7, 64, 7)),
            Some(hit)
        );

        // Nested narrower `Add` (`width = 1`) inside a `width = 2` `Add` must not flatten.
        let s0 = Expr::Slice {
            operand: Box::new(Expr::Signal {
                id: SignalId(7),
                width: 3,
            }),
            hi: 0,
            lo: 0,
        };
        let s1 = Expr::Slice {
            operand: Box::new(Expr::Signal {
                id: SignalId(7),
                width: 3,
            }),
            hi: 1,
            lo: 1,
        };
        let s2 = Expr::ZeroExtend {
            operand: Box::new(Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(7),
                    width: 3,
                }),
                hi: 2,
                lo: 2,
            }),
            width: 2,
        };
        let narrow_inner = Expr::ZeroExtend {
            operand: Box::new(Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(s0),
                rhs: Box::new(s1),
                width: 1,
            }),
            width: 2,
        };
        let mixed_expr = Expr::Binary {
            op: BinaryOp::ULte,
            lhs: Box::new(Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(narrow_inner),
                rhs: Box::new(s2),
                width: 2,
            }),
            rhs: Box::new(Expr::Const(BitConst::from_u64(1, 2))),
            width: 1,
        };
        assert_eq!(CppEmitter::extract_popcount_hit_sig(&mixed_expr), None);
    }

    #[test]
    fn shared_reset_port_across_two_clocks_deduplicates_members_and_snapshot() {
        let mut flat = empty_flat();
        let clk_a = FlatSigId(0);
        let clk_b = FlatSigId(1);
        let rst = FlatSigId(2);
        let reg_a = FlatSigId(3);
        let reg_b = FlatSigId(4);
        let out_a = FlatSigId(5);
        let out_b = FlatSigId(6);

        let mut s_clk_a = make_sig(0, "clk_a", SignalKind::PortInput, HwType::Clock);
        s_clk_a.timing = Some(FlatTiming::Constant);
        let mut s_clk_b = make_sig(1, "clk_b", SignalKind::PortInput, HwType::Clock);
        s_clk_b.timing = Some(FlatTiming::Constant);
        let mut s_rst = make_sig(2, "rst", SignalKind::PortInput, HwType::Bits { width: 1 });
        s_rst.timing = Some(FlatTiming::Constant);
        let mut s_reg_a = make_sig(3, "reg_a", SignalKind::Reg, HwType::Bits { width: 8 });
        s_reg_a.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });
        let mut s_reg_b = make_sig(4, "reg_b", SignalKind::Reg, HwType::Bits { width: 8 });
        s_reg_b.timing = Some(FlatTiming::Dynamic { clock: ClockId(1) });
        let mut s_out_a = make_sig(5, "out_a", SignalKind::PortOutput, HwType::Bits { width: 8 });
        s_out_a.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });
        let mut s_out_b = make_sig(6, "out_b", SignalKind::PortOutput, HwType::Bits { width: 8 });
        s_out_b.timing = Some(FlatTiming::Dynamic { clock: ClockId(1) });

        flat.signals = vec![
            s_clk_a, s_clk_b, s_rst, s_reg_a, s_reg_b, s_out_a, s_out_b,
        ];
        flat.clocks = vec![
            FlatClock {
                id: ClockId(0),
                name: "clk_a".to_string(),
                signal: clk_a,
                reset_port_signal: Some(rst),
                reset_port_name: Some("rst".to_string()),
                reset_active_high_signal: Some(rst),
                reset_kind: Some(IrResetKind::Sync),
                reset_active_low: false,
            },
            FlatClock {
                id: ClockId(1),
                name: "clk_b".to_string(),
                signal: clk_b,
                reset_port_signal: Some(rst),
                reset_port_name: Some("rst".to_string()),
                reset_active_high_signal: Some(rst),
                reset_kind: Some(IrResetKind::Sync),
                reset_active_low: false,
            },
        ];
        flat.ports = vec![
            FlatPort {
                signal: clk_a,
                name: "clk_a".to_string(),
                dir: PortDir::Input,
                width: 1,
                is_clock: true,
                is_reset: false,
            },
            FlatPort {
                signal: clk_b,
                name: "clk_b".to_string(),
                dir: PortDir::Input,
                width: 1,
                is_clock: true,
                is_reset: false,
            },
            FlatPort {
                signal: rst,
                name: "rst".to_string(),
                dir: PortDir::Input,
                width: 1,
                is_clock: false,
                is_reset: true,
            },
            FlatPort {
                signal: out_a,
                name: "out_a".to_string(),
                dir: PortDir::Output,
                width: 8,
                is_clock: false,
                is_reset: false,
            },
            FlatPort {
                signal: out_b,
                name: "out_b".to_string(),
                dir: PortDir::Output,
                width: 8,
                is_clock: false,
                is_reset: false,
            },
        ];
        flat.assigns = vec![
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(out_a.0),
                },
                rhs: Expr::Signal {
                    id: SignalId(reg_a.0),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(out_b.0),
                },
                rhs: Expr::Signal {
                    id: SignalId(reg_b.0),
                    width: 8,
                },
            },
        ];
        flat.seq_blocks = vec![
            FlatSeqBlock {
                clock: ClockId(0),
                edge: ClockEdge::Posedge,
                reset: Some(FlatReset {
                    signal: rst,
                    kind: IrResetKind::Sync,
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: SignalId(reg_a.0),
                        },
                        rhs: Expr::Const(BitConst::zero(8)),
                    }],
                }),
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(reg_a.0),
                    },
                    rhs: Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Signal {
                            id: SignalId(reg_a.0),
                            width: 8,
                        }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(1, 8))),
                        width: 8,
                    },
                }],
            },
            FlatSeqBlock {
                clock: ClockId(1),
                edge: ClockEdge::Posedge,
                reset: Some(FlatReset {
                    signal: rst,
                    kind: IrResetKind::Sync,
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: SignalId(reg_b.0),
                        },
                        rhs: Expr::Const(BitConst::zero(8)),
                    }],
                }),
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(reg_b.0),
                    },
                    rhs: Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Signal {
                            id: SignalId(reg_b.0),
                            width: 8,
                        }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(2, 8))),
                        width: 8,
                    },
                }],
            },
        ];

        let analyzed = analyze_design(&flat, true).expect("analyze");

        let untraced = emit_cpp(&flat, &analyzed, &SimOptions::default()).expect("emit untraced");
        assert_eq!(untraced.matches("uint8_t rst = 0;").count(), 1);

        let traced = emit_cpp(
            &flat,
            &analyzed,
            &SimOptions {
                enable_trace: true,
                ..SimOptions::default()
            },
        )
        .expect("emit traced");
        assert_eq!(traced.matches("uint8_t rst = 0;").count(), 1);
        assert_eq!(traced.matches("uint8_t rst_rst = 0;").count(), 1);
        assert_eq!(traced.matches("s.rst_rst = rst;").count(), 1);
        assert_eq!(traced.matches("rst = s.rst_rst;").count(), 1);
    }

    #[test]
    fn case_1bit_2arm_skips_ternary_for_unpacked_array_and_duplicate_patterns() {
        let mut flat = empty_flat();
        let clk = FlatSigId(0);
        let sel = FlatSigId(1);
        let arr = FlatSigId(2);
        let sc_reg = FlatSigId(3);
        let out_elem = FlatSigId(4);
        let out_sc = FlatSigId(5);

        let mut s_clk = make_sig(0, "clk", SignalKind::PortInput, HwType::Clock);
        s_clk.timing = Some(FlatTiming::Constant);
        let mut s_sel = make_sig(1, "sel", SignalKind::PortInput, HwType::Bits { width: 1 });
        s_sel.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });
        let mut s_arr = make_sig(
            2,
            "arr",
            SignalKind::Reg,
            HwType::Array {
                element: Box::new(HwType::Bits { width: 16 }),
                length: 4,
            },
        );
        s_arr.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });
        let mut s_sc = make_sig(3, "sc_reg", SignalKind::Reg, HwType::Bits { width: 8 });
        s_sc.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });
        let mut s_out_el = make_sig(
            4,
            "out_elem",
            SignalKind::PortOutput,
            HwType::Bits { width: 16 },
        );
        s_out_el.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });
        let mut s_out_sc = make_sig(
            5,
            "out_sc",
            SignalKind::PortOutput,
            HwType::Bits { width: 8 },
        );
        s_out_sc.timing = Some(FlatTiming::Dynamic { clock: ClockId(0) });

        flat.signals = vec![s_clk, s_sel, s_arr, s_sc, s_out_el, s_out_sc];
        flat.clocks = vec![FlatClock {
            id: ClockId(0),
            name: "clk".to_string(),
            signal: clk,
            reset_port_signal: None,
            reset_port_name: None,
            reset_active_high_signal: None,
            reset_kind: None,
            reset_active_low: false,
        }];
        flat.ports = vec![
            FlatPort {
                signal: clk,
                name: "clk".to_string(),
                dir: PortDir::Input,
                width: 1,
                is_clock: true,
                is_reset: false,
            },
            FlatPort {
                signal: sel,
                name: "sel".to_string(),
                dir: PortDir::Input,
                width: 1,
                is_clock: false,
                is_reset: false,
            },
            FlatPort {
                signal: out_elem,
                name: "out_elem".to_string(),
                dir: PortDir::Output,
                width: 16,
                is_clock: false,
                is_reset: false,
            },
            FlatPort {
                signal: out_sc,
                name: "out_sc".to_string(),
                dir: PortDir::Output,
                width: 8,
                is_clock: false,
                is_reset: false,
            },
        ];
        flat.assigns = vec![
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(out_elem.0),
                },
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(arr.0),
                        width: 64,
                    }),
                    hi: 15,
                    lo: 0,
                },
            },
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(out_sc.0),
                },
                rhs: Expr::Signal {
                    id: SignalId(sc_reg.0),
                    width: 8,
                },
            },
        ];
        flat.seq_blocks = vec![FlatSeqBlock {
            clock: ClockId(0),
            edge: ClockEdge::Posedge,
            reset: None,
            stmts: vec![
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(sel.0),
                        width: 1,
                    },
                    items: vec![
                        CaseItem {
                            patterns: vec![BitConst::from_u64(0, 1)],
                            stmts: vec![Stmt::Assign {
                                lhs: LValue::Whole {
                                    signal: SignalId(arr.0),
                                },
                                rhs: Expr::Const(BitConst::from_u64(0x1111_2222_3333_4444, 64)),
                            }],
                        },
                        CaseItem {
                            patterns: vec![BitConst::from_u64(1, 1)],
                            stmts: vec![Stmt::Assign {
                                lhs: LValue::Whole {
                                    signal: SignalId(arr.0),
                                },
                                rhs: Expr::Const(BitConst::from_u64(0x5555_5555_5555_5555, 64)),
                            }],
                        },
                    ],
                    default: vec![],
                    unique: true,
                },
                // Duplicate 1-bit patterns (`0` and `0`): must NOT lower to ternary!
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(sel.0),
                        width: 1,
                    },
                    items: vec![
                        CaseItem {
                            patterns: vec![BitConst::from_u64(0, 1)],
                            stmts: vec![Stmt::Assign {
                                lhs: LValue::Whole {
                                    signal: SignalId(sc_reg.0),
                                },
                                rhs: Expr::Const(BitConst::from_u64(0x12, 8)),
                            }],
                        },
                        CaseItem {
                            patterns: vec![BitConst::from_u64(0, 1)],
                            stmts: vec![Stmt::Assign {
                                lhs: LValue::Whole {
                                    signal: SignalId(sc_reg.0),
                                },
                                rhs: Expr::Const(BitConst::from_u64(0x34, 8)),
                            }],
                        },
                    ],
                    default: vec![],
                    unique: false,
                },
            ],
        }];

        let analyzed = analyze_design(&flat, true).expect("analyze");
        let cpp = emit_cpp(&flat, &analyzed, &SimOptions::default()).expect("emit_cpp");
        assert!(
            cpp.contains("std::array<uint16_t, 4> r_arr"),
            "expected unpacked array r_arr"
        );
        assert!(
            !cpp.contains("r_arr = ("),
            "must not emit ternary assignment for unpacked array:\n{cpp}"
        );
        assert!(
            !cpp.contains("r_sc_reg = ("),
            "must not emit ternary assignment when 1-bit case patterns are duplicated:\n{cpp}"
        );
        assert!(cpp.contains("switch (sel)"));
        assert!(cpp.contains("r_arr.fill("));
        assert!(cpp.contains("r_arr = {"));
    }
}
