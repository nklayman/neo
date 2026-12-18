//! Dependency, clock-domain, and pipeline-island analysis for `neo-sim`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use neo_ir::{
    BitConst, ClockEdge, Expr, HwType, IrResetKind, LValue, PortDir, SignalId, SignalKind, Stmt,
    fold_const_expr,
};

use crate::SimError;
use crate::fast_hash::{FastMap, FastSet};
use crate::flatten::{ClockId, FlatClock, FlatDesign, FlatSeqBlock, FlatSigId, FlatTiming};

/// A combinational evaluation unit in the flattened design.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CombNode {
    Assign(usize),
    CombBlock(usize),
    /// One read port per node, so separate ports have independent dependencies.
    MemoryRead {
        memory: usize,
        port: u32,
    },
}

/// Reset behavior of a fused pipeline island.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IslandResetPolicy {
    /// No register in the island has a reset (even during active reset, the pipeline shifts).
    None,
    /// Every register in the island has an explicit constant reset on the clock's reset signal.
    AllConstReset,
}

/// A single register stage inside a [`PipelineIsland`].
#[derive(Debug, Clone)]
pub struct PipelineStage {
    pub offset: i64,
    /// Ordered registers belonging to this stage.
    pub regs: Vec<FlatSigId>,
    /// Combinational nodes required to compute this stage's next-state expressions
    /// (in topological order, excluding nodes already emitted in earlier stages).
    pub comb_nodes: Vec<CombNode>,
    /// Filtered sequential statements assigning this stage's registers.
    pub seq_stmts: Vec<Stmt>,
    /// Constant reset statements for this stage's registers (non-empty only if `AllConstReset`).
    pub reset_stmts: Vec<Stmt>,
}

/// Statically proved input-tag short-circuit for a [`PipelineIsland`].
///
/// Proved by a conservative partial-constant abstract interpretation over all stages of the
/// island: whenever `input_signals[input_idx]` has its low `tag_width` bits equal to
/// `invalid_tag` (e.g., `Option::Invalid` with tag `0`, or any payload-less union variant),
/// every output register in `output_regs` evaluates to `output_consts[slot]` regardless of
/// upper payload bits or other inputs.
///
/// Because the analysis is conservative, expressions where only one operand is constant
/// (such as `unknown & 0`) are treated as `Unknown`, so it may miss valid short-circuits
/// but will never accept an unsound one.
#[derive(Debug, Clone)]
pub struct InvalidGuard {
    pub input_idx: usize,
    pub input_sig: FlatSigId,
    pub tag_width: u32,
    pub invalid_tag: u64,
    /// Constant output values matching `PipelineIsland::output_regs` 1-to-1.
    pub output_consts: Vec<BitConst>,
}

/// A structurally verified, pure feed-forward pipeline island eligible for
/// stage fusion (temporal collapse) and time-parallel SIMD batching.
///
/// Although `IrTiming` metadata carried from elaboration guides candidate grouping,
/// [`analyze_design`] independently re-verifies every stage-by-stage structural precondition
/// (unconditional full-width writes, previous-stage-only reads, zero external consumers of
/// internal stages, and consistent reset policy) before creating a [`PipelineIsland`].
#[derive(Debug, Clone)]
pub struct PipelineIsland {
    pub id: usize,
    pub clock: ClockId,
    /// Flattened timing trigger, or a fresh ID for a structurally inferred Dynamic chain.
    pub trigger: u32,
    pub start_offset: i64,
    pub end_offset: i64,
    /// Number of register stages (`end_offset - start_offset + 1 >= 2`).
    pub depth: usize,
    pub reset_policy: IslandResetPolicy,
    /// Stages ordered from `start_offset` (index 0) to `end_offset` (index `depth - 1`).
    pub stages: Vec<PipelineStage>,
    /// Pre-edge inputs to the pure kernel, including sampled wires and RAM outputs.
    pub input_signals: Vec<FlatSigId>,
    /// Registers at `end_offset` whose values form the island's output boundary.
    pub output_regs: Vec<FlatSigId>,
    /// All internal registers (`start_offset .. end_offset`) eliminated from model state by fusion.
    pub internal_regs: Vec<FlatSigId>,
    /// All combinational nodes exclusively owned by internal stages (no external consumers).
    pub owned_comb_nodes: HashSet<CombNode>,
    /// Optional statically-proved `Option(T)` / tagged-union invalid-token short-circuit.
    pub invalid_guard: Option<InvalidGuard>,
    /// Shared enable of a stallable pipeline. Every stage is written as `if gate { .. }` with
    /// no else, so the island advances (and its ring rotates) only on edges where the gate,
    /// read before the edge, is true. The gate never reads the island's own registers.
    pub gate: Option<Expr>,
    /// Combinational nodes computing the gate's wires, in topological order.
    pub gate_comb_nodes: Vec<CombNode>,
    /// The gate depends only on top-level inputs (through `gate_comb_nodes`).
    pub gate_reads_only_ports: bool,
}

/// Execution strategy for a clock domain's `step_batch_<clk>` kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchStrategy {
    /// Single pure open-loop fused pipeline of depth `depth`, zero stateful regs on this clock,
    /// with all island inputs coming from top-level input ports and a clean set of domain outputs:
    /// enables a pure vectorizable map loop `out[i + L - 1] = eval_pipe(in[i])`.
    OpenLoopVectorized { island_id: usize, depth: usize },
    /// One or more fused pipeline islands (coupled with stateful `Dynamic` registers, split
    /// across intermediate taps, or paired with direct combinational input-to-output bypasses):
    /// enables a `k_min`-lane super-step where `k_min = min(depth)` across all fused islands on
    /// this clock.
    ///
    /// **Why `k_min = min(depth)` is always a sound batch bound even across chained or parallel
    /// islands:** every fused island `j` has been verified by `has_external_consumer` to have zero
    /// external consumers of its internal stages `0 .. L_j - 2`. Therefore, no value entering
    /// island `j` at cycle `cur + lane` (`0 <= lane < k_min`) can become observable outside island
    /// `j` before cycle `cur + lane + L_j >= cur + k_min` — strictly after the entire `k_min`-cycle
    /// Phase-1 window completes. Meanwhile, all non-fused `stateful_regs` and combinational
    /// feedthroughs are evaluated cycle-by-cycle during Phase 1 using the pre-buffered outputs
    /// already sitting in each island's ring buffer.
    ClosedLoopSuperStep { k_min: usize },
    /// Standard tight batched loop (hoisted reset, zero convergence overhead).
    StandardLoop,
}

/// Analysis result for a single top-level clock domain.
#[derive(Debug, Clone)]
pub struct ClockDomainAnalysis {
    pub clock: ClockId,
    /// Fused pure feed-forward pipeline islands on this clock.
    pub fused_islands: Vec<PipelineIsland>,
    /// Remaining non-fused registers on this clock (stateful `Dynamic`, single-stage, or unfused).
    pub stateful_regs: Vec<FlatSigId>,
    /// Resettable subset of `stateful_regs` with their reset statements.
    pub stateful_reset_stmts: Vec<Stmt>,
    /// Asynchronous reset statements in other clock domains triggered transitively when this
    /// clock's primary reset is asserted (e.g. via `withResetFrom`).
    pub cascaded_async_reset_stmts: Vec<Stmt>,
    /// Unreset subset of `stateful_regs` (still advance during synchronous reset!).
    pub stateful_unreset_regs: HashSet<FlatSigId>,
    /// Sequential statements updating `stateful_regs` (in original block order, split by reset).
    pub stateful_reset_seq_stmts: Vec<Stmt>,
    pub stateful_unreset_seq_stmts: Vec<Stmt>,
    /// Combinational nodes (in topological order) needed before sampling this clock's seq blocks
    /// (excluding internal-only nodes of fused islands).
    pub pre_seq_comb_nodes: Vec<CombNode>,
    /// Whether any `stateful_regs` have write-after-read hazards requiring NBA shadow copies.
    pub needs_shadow_regs: Vec<FlatSigId>,
    /// Top-level output ports driven exclusively by this clock domain's fused island (if any).
    pub domain_output_ports: Vec<FlatSigId>,
    /// Combinational nodes needed to materialize `domain_output_ports`.
    pub domain_output_comb_nodes: Vec<CombNode>,
    /// Recommended batch execution strategy for this clock domain.
    pub batch_strategy: BatchStrategy,
}

/// Whether `sb`'s reset uses `clk`'s primary clock reset signal.
fn is_primary_clock_reset(clk: &FlatClock, sb: &FlatSeqBlock) -> bool {
    sb.reset
        .as_ref()
        .is_some_and(|rst| clk.reset_active_high_signal == Some(rst.signal))
}

/// Complete analyzed representation driving C++20 code generation.
#[derive(Debug, Clone)]
pub struct AnalyzedDesign {
    /// Global topological order of all combinational nodes in the design.
    pub comb_topo: Vec<CombNode>,
    /// Combinational nodes needed to compute top-level outputs (excluding fused-internal nodes).
    pub output_comb_nodes: Vec<CombNode>,
    /// Subset of `output_comb_nodes` depending solely on register/sync-RAM state (never on top-level
    /// inputs), evaluated once after each state transition (`eval_state_comb`).
    pub state_output_comb_nodes: Vec<CombNode>,
    /// Remaining input-dependent nodes in `output_comb_nodes` (`eval_comb`).
    pub input_output_comb_nodes: Vec<CombNode>,
    /// Internal wire signals produced by `state_output_comb_nodes` and consumed by either
    /// `input_output_comb_nodes` or any clock domain's `step_*` body; cached as `c_<name>` fields.
    pub cached_state_wires: Vec<FlatSigId>,
    /// Per-clock-domain analysis (aligned with `FlatDesign.clocks`).
    pub domains: Vec<ClockDomainAnalysis>,
    /// Set of all registers eliminated from model state by pipeline stage fusion.
    pub eliminated_regs: HashSet<FlatSigId>,
    /// Set of all registers that are outputs of a fused pipeline island (read from ring buffer).
    pub ring_output_regs: HashMap<FlatSigId, (usize, usize)>, // sig -> (island_id, slot_idx)
}

/// Analyzes `flat` into clock domains, combinational schedules, and fusible pipeline islands.
pub fn analyze_design(flat: &FlatDesign, enable_fusion: bool) -> Result<AnalyzedDesign, SimError> {
    // 1. Build bit-accurate combinational dependency graph and topological order.
    let num_assigns = flat.assigns.len();
    let all_nodes: Vec<CombNode> = (0..num_assigns)
        .map(CombNode::Assign)
        .chain((0..flat.comb_blocks.len()).map(CombNode::CombBlock))
        .chain(flat.memories.iter().enumerate().flat_map(|(memory, ram)| {
            (0..ram.reads).map(move |port| CombNode::MemoryRead { memory, port })
        }))
        .collect();
    let num_nodes = all_nodes.len();

    let mut node_writes: Vec<Vec<(FlatSigId, u32, u32)>> = vec![Vec::new(); num_nodes];
    let mut node_reads: Vec<Vec<(FlatSigId, u32, u32)>> = vec![Vec::new(); num_nodes];

    for (idx, &node) in all_nodes.iter().enumerate() {
        match node {
            CombNode::Assign(ai) => {
                let a = &flat.assigns[ai];
                if let Some(iv) = lvalue_interval(&a.lhs, flat) {
                    node_writes[idx].push(iv);
                }
                collect_expr_intervals(&a.rhs, flat, &mut node_reads[idx]);
            }
            CombNode::CombBlock(bi) => {
                let cb = &flat.comb_blocks[bi];
                collect_stmt_comb_io(&cb.stmts, flat, &mut node_writes[idx], &mut node_reads[idx]);
            }
            CombNode::MemoryRead { memory, port } => {
                let ram = &flat.memories[memory];
                let aw = ram.address_width();
                node_writes[idx].push((ram.rdata, port * ram.width, (port + 1) * ram.width));
                if !ram.synchronous && aw > 0 {
                    node_reads[idx].push((ram.raddr, port * aw, (port + 1) * aw));
                }
            }
        }
    }

    // Index writers by signal for fast edge construction.
    let mut writers_by_sig: HashMap<FlatSigId, Vec<(usize, u32, u32)>> = HashMap::new();
    for (idx, writes) in node_writes.iter().enumerate() {
        for &(sig, lo, hi) in writes {
            writers_by_sig.entry(sig).or_default().push((idx, lo, hi));
        }
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); num_nodes];
    let mut indeg: Vec<usize> = vec![0; num_nodes];
    for (dst_idx, reads) in node_reads.iter().enumerate() {
        let mut seen_preds: HashSet<usize> = HashSet::new();
        for &(sig, rlo, rhi) in reads {
            if flat.signal(sig).kind == SignalKind::Reg {
                continue;
            }
            if let Some(ws) = writers_by_sig.get(&sig) {
                for &(src_idx, wlo, whi) in ws {
                    if src_idx != dst_idx && wlo < rhi && rlo < whi && seen_preds.insert(src_idx) {
                        adj[src_idx].push(dst_idx);
                        indeg[dst_idx] += 1;
                    }
                }
            }
        }
    }

    // Deterministic Kahn topological sort (preserve lowest node index first).
    let mut ready: BTreeSet<usize> = BTreeSet::new();
    for (idx, &d) in indeg.iter().enumerate() {
        if d == 0 {
            ready.insert(idx);
        }
    }
    let mut comb_topo_indices: Vec<usize> = Vec::with_capacity(num_nodes);
    while let Some(u) = ready.pop_first() {
        comb_topo_indices.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.insert(v);
            }
        }
    }
    if comb_topo_indices.len() != num_nodes {
        return Err(SimError::new(
            "combinational dependency cycle detected during simulation scheduling",
        ));
    }
    let comb_topo: Vec<CombNode> = comb_topo_indices.iter().map(|&i| all_nodes[i]).collect();

    // Reverse lookup: CombNode -> position in comb_topo.
    let mut topo_pos: HashMap<CombNode, usize> = HashMap::new();
    for (pos, &node) in comb_topo.iter().enumerate() {
        topo_pos.insert(node, pos);
    }

    // Map signal -> combinational nodes that write to it.
    let mut comb_drivers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    for (idx, writes) in node_writes.iter().enumerate() {
        let mut seen = HashSet::new();
        for &(sig, _, _) in writes {
            if seen.insert(sig) {
                comb_drivers_by_sig.entry(sig).or_default().push(idx);
            }
        }
    }

    // Collect all external reads of signals from top-level output ports.
    let top_output_sigs: HashSet<FlatSigId> = flat
        .ports
        .iter()
        .filter(|p| p.dir == PortDir::Output && p.width > 0)
        .map(|p| p.signal)
        .collect();

    // RAM inputs, assertion predicates, and submodule inputs are observable even without a top-level port.
    let mut observed = top_output_sigs.clone();
    for ram in &flat.memories {
        observed.extend([ram.raddr, ram.waddr, ram.wmask, ram.wdata]);
        observed.extend(ram.enable);
        observed.extend(ram.read_enable);
    }
    observed.extend(flat.assertions.iter().map(|a| a.predicate));
    for inst in &flat.submodule_insts {
        observed.extend(inst.comb_out_input_sigs.iter().copied());
        observed.extend(inst.edge_input_sigs.iter().copied());
        if let Some(rsig) = inst.reset_sig {
            observed.insert(rsig);
        }
    }
    let memory_outputs: HashSet<_> = flat.memories.iter().map(|m| m.rdata).collect();
    let submodule_outputs: HashSet<_> = flat
        .submodule_insts
        .iter()
        .flat_map(|inst| {
            inst.state_out_sigs
                .iter()
                .chain(inst.comb_out_sigs.iter())
                .flatten()
                .copied()
        })
        .collect();

    // Helper: backward combinational cone from a seed set of signals.
    // Returns `(comb_node_indices_in_topo_order, leaf_regs_and_inputs)`.
    let backward_cone =
        |seeds: &HashSet<FlatSigId>, pure: bool| -> (Vec<usize>, HashSet<FlatSigId>) {
            let mut visited_nodes: HashSet<usize> = HashSet::new();
            let mut visited_sigs: HashSet<FlatSigId> = HashSet::new();
            let mut leaves: HashSet<FlatSigId> = HashSet::new();
            let mut queue: VecDeque<FlatSigId> = VecDeque::new();

            for &s in seeds {
                if visited_sigs.insert(s) {
                    queue.push_back(s);
                }
            }
            while let Some(sig) = queue.pop_front() {
                let kind = flat.signal(sig).kind;
                // A pure kernel can sample RAM or submodule outputs, but cannot execute them.
                if kind == SignalKind::Reg
                    || kind == SignalKind::PortInput
                    || (pure
                        && (memory_outputs.contains(&sig) || submodule_outputs.contains(&sig)))
                {
                    leaves.insert(sig);
                    continue;
                }
                if let Some(drivers) = comb_drivers_by_sig.get(&sig) {
                    for &nidx in drivers {
                        if visited_nodes.insert(nidx) {
                            for &(rsig, _, _) in &node_reads[nidx] {
                                if visited_sigs.insert(rsig) {
                                    queue.push_back(rsig);
                                }
                            }
                        }
                    }
                }
            }
            let mut nodes: Vec<usize> = visited_nodes.into_iter().collect();
            nodes.sort_by_key(|&i| topo_pos[&all_nodes[i]]);
            (nodes, leaves)
        };

    // Map each signal to all comb nodes that read it.
    let mut comb_readers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    for (idx, reads) in node_reads.iter().enumerate() {
        let mut seen = HashSet::new();
        for &(sig, _, _) in reads {
            if seen.insert(sig) {
                comb_readers_by_sig.entry(sig).or_default().push(idx);
            }
        }
    }

    // Index exact sequential consumers once, including branch conditions. This
    // keeps a large block of shifts from being re-filtered for every pair of stages.
    let mut seq_consumers: HashMap<FlatSigId, HashSet<FlatSigId>> = HashMap::new();
    let mut updates = HashMap::new();
    if enable_fusion {
        for (index, block) in flat.seq_blocks.iter().enumerate() {
            let mut writes = HashSet::new();
            collect_stmt_sig_io(&block.stmts, &mut writes, &mut HashSet::new());
            if let Some(reset) = &block.reset {
                collect_stmt_sig_io(&reset.stmts, &mut writes, &mut observed);
            }
        let mut by_reg = split_stmts_by_reg(&block.stmts);
        for dest in writes {
            let stmts = by_reg.remove(&dest).unwrap_or_default();
            let mut reads = HashSet::new();
            collect_stmt_sig_io(&stmts, &mut HashSet::new(), &mut reads);
            for &src in &reads {
                seq_consumers.entry(src).or_default().insert(dest);
            }
            updates.insert((index, dest), (stmts, reads));
        }
        }
    }

    // Keep the public trigger namespace unique across all clock domains.
    let triggers: HashSet<_> = flat
        .signals
        .iter()
        .filter_map(|s| match s.timing {
            Some(FlatTiming::SingleCycle { trigger, .. }) => Some(trigger),
            _ => None,
        })
        .collect();
    let mut inferred_ids = (0..=u32::MAX).filter(|id| !triggers.contains(id));

    // 2. Analyze each clock domain independently.
    let mut domains: Vec<ClockDomainAnalysis> = Vec::with_capacity(flat.clocks.len());
    let mut all_eliminated_regs: HashSet<FlatSigId> = HashSet::new();
    let mut all_ring_output_regs: HashMap<FlatSigId, (usize, usize)> = HashMap::new();
    let mut all_owned_comb_nodes: HashSet<CombNode> = HashSet::new();
    let mut next_island_id = 0usize;

    for clk in &flat.clocks {
        let clk_id = clk.id;
        let clk_seq_indices: Vec<usize> = flat
            .seq_blocks
            .iter()
            .enumerate()
            .filter(|(_, sb)| sb.clock == clk_id)
            .map(|(i, _)| i)
            .collect();

        // Collect all registers driven on this clock and which seq_blocks write them.
        let mut regs_on_clk: BTreeSet<FlatSigId> = BTreeSet::new();
        let mut reg_seq_blocks: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
        let mut reg_has_reset: HashMap<FlatSigId, Vec<Stmt>> = HashMap::new();

        for &sbi in &clk_seq_indices {
            let sb = &flat.seq_blocks[sbi];
            let mut ws = HashSet::new();
            let mut dummy_r = HashSet::new();
            collect_stmt_sig_io(&sb.stmts, &mut ws, &mut dummy_r);
            if let Some(ref rst) = sb.reset {
                let mut rws = HashSet::new();
                collect_stmt_sig_io(&rst.stmts, &mut rws, &mut dummy_r);
                let mut rst_by_reg = split_stmts_by_reg(&rst.stmts);
                for r in &rws {
                    if let Some(filtered) = rst_by_reg.remove(r)
                        && !filtered.is_empty()
                    {
                        reg_has_reset.entry(*r).or_default().extend(filtered);
                    }
                }
                ws.extend(rws);
            }
            for r in ws {
                if flat.signal(r).kind == SignalKind::Reg && flat.signal(r).width > 0 {
                    regs_on_clk.insert(r);
                    reg_seq_blocks.entry(r).or_default().push(sbi);
                }
            }
        }

        // 2a. Both annotated and inferred stages must pass the same assignment checks.
        // Group by (trigger -> offset -> Vec<FlatSigId>).
        let mut candidates: BTreeMap<u32, BTreeMap<i64, Vec<FlatSigId>>> = BTreeMap::new();
        let mut dynamic = BTreeSet::new();
        let mut reg_full_const_reset: HashMap<FlatSigId, bool> = HashMap::new();
        // Enables of registers written only as `if gate { <full write> }`.
        let mut reg_gate: HashMap<FlatSigId, Expr> = HashMap::new();
        let mut uncond_by_sbi: FastMap<usize, FastMap<FlatSigId, Vec<(u32, u32)>>> =
            FastMap::default();

        for &r in &regs_on_clk {
            let sig = flat.signal(r);
            let Some(timing) = &sig.timing else { continue };
            if !enable_fusion || timing.clock() != Some(clk_id) {
                continue;
            }
            let Some(sbis) = reg_seq_blocks.get(&r) else {
                continue;
            };
            if sbis.len() != 1 {
                continue;
            }
            let sb = &flat.seq_blocks[sbis[0]];
            if sb.edge != ClockEdge::Posedge {
                continue;
            }
            if sb.reset.is_some() && !is_primary_clock_reset(clk, sb) {
                continue;
            }
            // Must be unconditionally overwritten on every path covering all bits [0..width),
            // or fully overwritten under a single enable that otherwise holds the register.
            // A gated stage is checked as its inner write; the island keeps the gate.
            let uncond_map = uncond_by_sbi
                .entry(sbis[0])
                .or_insert_with(|| compute_unconditional_writes_for(&sb.stmts, None, flat));
            let is_uncond = sig.width == 0
                || uncond_map
                    .get(&r)
                    .is_some_and(|ranges| covered_bits(ranges, sig.width) == sig.width);
            if !is_uncond {
                let key = (sbis[0], r);
                let Some((gate, inner)) = split_gate(&updates[&key].0, r, sig.width) else {
                    continue;
                };
                let mut reads = HashSet::new();
                collect_stmt_sig_io(&inner, &mut HashSet::new(), &mut reads);
                updates.insert(key, (inner, reads));
                reg_gate.insert(r, gate);
            }
            // Check reset status: either no reset, or full constant reset covering [0..width).
            let has_rst = reg_has_reset.contains_key(&r);
            let is_full_const_rst = if let Some(rst_stmts) = reg_has_reset.get(&r) {
                is_unconditionally_assigned(rst_stmts, r, sig.width)
                    && stmts_are_const_only(rst_stmts)
            } else {
                false
            };
            if has_rst && !is_full_const_rst {
                continue;
            }
            reg_full_const_reset.insert(r, is_full_const_rst);
            match *timing {
                FlatTiming::SingleCycle {
                    trigger, offset, ..
                } => {
                    candidates
                        .entry(trigger)
                        .or_default()
                        .entry(offset)
                        .or_default()
                        .push(r);
                }
                FlatTiming::Dynamic { .. } => {
                    dynamic.insert(r);
                }
                FlatTiming::Constant => {}
            }
        }

        // 2b. Propose linear Dynamic chains, then apply the normal stage proofs to both kinds.
        let inferred = dynamic_chains(&dynamic, |r| {
            let (_, reads) = &updates[&(reg_seq_blocks[&r][0], r)];
            backward_cone(reads, true).1
        });
        candidates.extend(inferred_ids.by_ref().take(inferred.len()).zip(inferred));
        let mut fused_islands: Vec<PipelineIsland> = Vec::new();
        let mut fused_reg_set: HashSet<FlatSigId> = HashSet::new();

        // Edge effects require the ordered lane loop even when all registers fuse.
        let has_submod = flat
            .submodule_insts
            .iter()
            .any(|inst| inst.clock == Some(clk_id));
        let has_edge_effects = flat.memories.iter().any(|m| m.active_on_clock(clk_id))
            || flat.assertions.iter().any(|a| a.clock == clk_id)
            || has_submod;
        if enable_fusion {
            for (&trigger, by_offset) in &candidates {
                let offsets: Vec<i64> = by_offset.keys().copied().collect();
                // Partition into contiguous offset runs [run_start ..= run_end].
                let mut runs: Vec<(i64, i64)> = Vec::new();
                for &o in &offsets {
                    if let Some(last) = runs.last_mut()
                        && o == last.1 + 1
                    {
                        last.1 = o;
                    } else {
                        runs.push((o, o));
                    }
                }

                // Refine each contiguous run into maximal valid sub-runs with depth >= 2.
                for (run_start, run_end) in runs {
                    if run_end - run_start + 1 < 2 {
                        continue;
                    }
                    // Precompute backward leaf sets for every stage in the run.
                    let mut stage_leaves: HashMap<i64, HashSet<FlatSigId>> = HashMap::new();
                    let mut stage_comb: HashMap<i64, Vec<usize>> = HashMap::new();
                    let mut stage_seq: HashMap<i64, Vec<Stmt>> = HashMap::new();

                    for off in run_start..=run_end {
                        let mut stmts_all = Vec::new();
                        let mut direct_reads = HashSet::new();
                        for &r in &by_offset[&off] {
                            let sbi = reg_seq_blocks[&r][0];
                            let (stmts, reads) = &updates[&(sbi, r)];
                            direct_reads.extend(reads.iter().copied());
                            stmts_all.extend_from_slice(stmts);
                        }
                        // Walk backward from direct_reads through combinational wires.
                        let (c_nodes, leaves) = backward_cone(&direct_reads, true);
                        stage_comb.insert(off, c_nodes);
                        stage_leaves.insert(off, leaves);
                        stage_seq.insert(off, stmts_all);
                    }

                    // Determine valid stage transitions: `off - 1 -> off` is fusable if:
                    // 1. Every leaf read by stage `off` is a candidate reg at `off - 1`
                    //    (no mid-pipeline external inputs or cross-stage skip edges!).
                    // 2. No reg at `off - 1` is read outside stage `off` (no external taps,
                    //    no top-level output reads, no skip edges to off + 1 or other domains!).
                    // 3. Reset policies match (both no-reset, or both full-const-reset) if
                    //    this clock has an active reset signal.
                    let clk_has_reset =
                        clk.reset_active_high_signal.is_some() || clk.reset_port_signal.is_some();

                    // A stage's shared enable: `Some(None)` when ungated, `None` when its
                    // registers disagree (such a stage cannot join an island).
                    let stage_gate = |off: i64| -> Option<Option<&Expr>> {
                        let mut gates = by_offset[&off].iter().map(|r| reg_gate.get(r));
                        let first = gates.next()?;
                        gates.all(|g| g == first).then_some(first)
                    };

                    let mut cut_after: HashSet<i64> = HashSet::new();
                    let mut stage_owned = HashMap::new();
                    for off in (run_start + 1)..=run_end {
                        let prev_regs: HashSet<FlatSigId> =
                            by_offset[&(off - 1)].iter().copied().collect();
                        let leaves = &stage_leaves[&off];

                        // Condition 1: stage `off` reads ONLY regs from `off - 1`.
                        let inputs_only_prev = leaves.iter().all(|l| prev_regs.contains(l));
                        if !inputs_only_prev {
                            cut_after.insert(off - 1);
                            continue;
                        }

                        // Condition 4: both stages advance on the same edges.
                        let prev_gate = stage_gate(off - 1);
                        if prev_gate.is_none() || prev_gate != stage_gate(off) {
                            cut_after.insert(off - 1);
                            continue;
                        }

                        // Condition 3: reset policy compatibility when clock has reset.
                        if clk_has_reset {
                            let prev_rst = by_offset[&(off - 1)]
                                .iter()
                                .all(|r| reg_full_const_reset[r]);
                            let prev_norst = by_offset[&(off - 1)]
                                .iter()
                                .all(|r| !reg_full_const_reset[r]);
                            let cur_rst = by_offset[&off].iter().all(|r| reg_full_const_reset[r]);
                            let cur_norst =
                                by_offset[&off].iter().all(|r| !reg_full_const_reset[r]);
                            let compatible = (prev_rst && cur_rst) || (prev_norst && cur_norst);
                            if !compatible {
                                cut_after.insert(off - 1);
                                continue;
                            }
                        }

                        // Condition 2: regs at `off - 1` have NO consumers outside stage `off`!
                        // Check forward combinational cone of `prev_regs`.
                        let stage_off_comb: HashSet<usize> =
                            stage_comb[&off].iter().copied().collect();
                        let stage_off_regs: HashSet<FlatSigId> =
                            by_offset[&off].iter().copied().collect();
                        if let Some(owned) = exclusive_consumers(
                            &prev_regs,
                            &stage_off_comb,
                            &stage_off_regs,
                            &all_nodes,
                            &node_writes,
                            &comb_readers_by_sig,
                            &observed,
                            &seq_consumers,
                        ) {
                            stage_owned.insert(off, owned);
                        } else {
                            cut_after.insert(off - 1);
                        }
                    }

                    // Split `[run_start ..= run_end]` at every `cut_after`.
                    let mut sub_start = run_start;
                    for off in run_start..=run_end {
                        let is_end = off == run_end || cut_after.contains(&off);
                        if !is_end {
                            continue;
                        }
                        let sub_end = off;
                        let depth = (sub_end - sub_start + 1) as usize;
                        if depth >= 2 {
                            // Verify stage `sub_start` doesn't read any reg inside `[sub_start..=sub_end]`.
                            let mut all_island_regs: HashSet<FlatSigId> = HashSet::new();
                            for o in sub_start..=sub_end {
                                all_island_regs.extend(by_offset[&o].iter().copied());
                            }
                            let stage0_clean = stage_leaves[&sub_start]
                                .iter()
                                .all(|l| !all_island_regs.contains(l));

                            // The enable is sampled before the edge, outside the kernel, so it
                            // cannot depend on the registers the kernel eliminates.
                            let gate = stage_gate(sub_start).flatten().cloned();
                            let mut gate_sigs = HashSet::new();
                            if let Some(g) = &gate {
                                collect_expr_sigs(g, &mut gate_sigs);
                            }
                            let (gate_node_idx, gate_leaves) = backward_cone(&gate_sigs, false);
                            let gate_clean = gate_sigs
                                .iter()
                                .chain(gate_leaves.iter())
                                .all(|s| !all_island_regs.contains(s));
                            let gate_comb_nodes: Vec<CombNode> =
                                gate_node_idx.iter().map(|&i| all_nodes[i]).collect();
                            let gate_reads_only_ports = gate_leaves
                                .iter()
                                .all(|&s| flat.signal(s).kind == SignalKind::PortInput);

                            // Check consistent reset policy across the whole sub-run.
                            let all_const_rst =
                                all_island_regs.iter().all(|r| reg_full_const_reset[r]);
                            let all_no_rst =
                                all_island_regs.iter().all(|r| !reg_full_const_reset[r]);
                            let reset_policy = if all_no_rst {
                                Some(IslandResetPolicy::None)
                            } else if all_const_rst {
                                Some(IslandResetPolicy::AllConstReset)
                            } else if !clk_has_reset {
                                Some(IslandResetPolicy::None)
                            } else {
                                None
                            };

                            if stage0_clean
                                && gate_clean
                                && let Some(reset_policy) = reset_policy
                            {
                                let island_id = next_island_id;
                                next_island_id += 1;

                                let mut stages = Vec::with_capacity(depth);
                                let mut internal_regs = Vec::new();
                                let mut owned_comb_nodes = HashSet::new();
                                for o in sub_start..=sub_end {
                                    let regs = by_offset[&o].clone();
                                    let comb_nodes: Vec<CombNode> =
                                        stage_comb[&o].iter().map(|&i| all_nodes[i]).collect();
                                    if o > sub_start {
                                        owned_comb_nodes.extend(stage_owned.remove(&o).unwrap());
                                    }
                                    if o < sub_end {
                                        internal_regs.extend(regs.iter().copied());
                                    }
                                    let reset_stmts = if reset_policy
                                        == IslandResetPolicy::AllConstReset
                                    {
                                        regs.iter()
                                            .flat_map(|r| {
                                                reg_has_reset.get(r).cloned().unwrap_or_default()
                                            })
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };
                                    stages.push(PipelineStage {
                                        offset: o,
                                        regs,
                                        comb_nodes,
                                        seq_stmts: stage_seq[&o].clone(),
                                        reset_stmts,
                                    });
                                }

                                // A Dynamic head can be fed by a large shared state machine.
                                // Sample its pre-edge wires instead of rebuilding it in the kernel.
                                let mut input_signals: Vec<FlatSigId> =
                                    if !triggers.contains(&trigger) {
                                        stages[0].comb_nodes.clear();
                                        let mut reads = HashSet::new();
                                        collect_stmt_sig_io(
                                            &stages[0].seq_stmts,
                                            &mut HashSet::new(),
                                            &mut reads,
                                        );
                                        reads.into_iter().collect()
                                    } else {
                                        stage_leaves[&sub_start].iter().copied().collect()
                                    };
                                input_signals.sort();

                                let output_regs = by_offset[&sub_end].clone();
                                for (slot, &oreg) in output_regs.iter().enumerate() {
                                    all_ring_output_regs.insert(oreg, (island_id, slot));
                                }
                                all_eliminated_regs.extend(internal_regs.iter().copied());
                                all_owned_comb_nodes.extend(owned_comb_nodes.iter().copied());
                                fused_reg_set.extend(all_island_regs);

                                let invalid_guard = prove_invalid_guard(
                                    &input_signals,
                                    &output_regs,
                                    &stages,
                                    flat,
                                );

                                fused_islands.push(PipelineIsland {
                                    id: island_id,
                                    clock: clk_id,
                                    trigger,
                                    start_offset: sub_start,
                                    end_offset: sub_end,
                                    depth,
                                    reset_policy,
                                    stages,
                                    input_signals,
                                    output_regs,
                                    internal_regs,
                                    owned_comb_nodes,
                                    invalid_guard,
                                    gate,
                                    gate_comb_nodes,
                                    gate_reads_only_ports,
                                });
                            }
                        }
                        sub_start = off + 1;
                    }
                }
            }
        }

        // 2c. Partition remaining non-fused registers on this clock.
        let stateful_regs: Vec<FlatSigId> = regs_on_clk
            .iter()
            .copied()
            .filter(|r| !fused_reg_set.contains(r))
            .collect();
        let stateful_set: HashSet<FlatSigId> = stateful_regs.iter().copied().collect();

        let mut stateful_reset_stmts = Vec::new();
        let mut stateful_reset_seq_stmts = Vec::new();
        let mut stateful_unreset_seq_stmts = Vec::new();
        let mut stateful_reset_regs: HashSet<FlatSigId> = HashSet::new();

        for &sbi in &clk_seq_indices {
            let sb = &flat.seq_blocks[sbi];
            let filtered_seq = filter_stmts_for_regs(&sb.stmts, &stateful_set);
            if let Some(ref rst) = sb.reset {
                let filtered_rst = filter_stmts_for_regs(&rst.stmts, &stateful_set);
                if is_primary_clock_reset(clk, sb) {
                    if !filtered_rst.is_empty() {
                        let mut rws = HashSet::new();
                        let mut dummy = HashSet::new();
                        collect_stmt_sig_io(&filtered_rst, &mut rws, &mut dummy);
                        stateful_reset_regs.extend(rws);
                        stateful_reset_stmts.extend(filtered_rst);
                    }
                    stateful_reset_seq_stmts.extend(filtered_seq);
                } else if !filtered_rst.is_empty() || !filtered_seq.is_empty() {
                    // Derived or foreign resets (such as `withResetFrom`) execute synchronously
                    // on this clock by branching on `rst.signal`; async assertion is handled via
                    // `cascaded_async_reset_stmts` on the originating reset clock.
                    stateful_unreset_seq_stmts.push(Stmt::If {
                        cond: Expr::Signal {
                            id: SignalId(rst.signal.0),
                            width: 1,
                        },
                        then_stmts: filtered_rst,
                        else_stmts: filtered_seq,
                    });
                }
            } else {
                stateful_unreset_seq_stmts.extend(filtered_seq);
            }
        }
        let stateful_unreset_regs: HashSet<FlatSigId> = stateful_regs
            .iter()
            .copied()
            .filter(|r| !stateful_reset_regs.contains(r))
            .collect();

        // Collect all combinational nodes needed before evaluating this clock's seq blocks
        // (for stateful regs AND stage-0 inputs of fused islands).
        let mut seq_read_seeds: HashSet<FlatSigId> = HashSet::new();
        for ram in &flat.memories {
            if ram.clock == clk_id {
                seq_read_seeds.extend([ram.waddr, ram.wdata, ram.wmask]);
                seq_read_seeds.extend(ram.enable);
            }
            if ram.synchronous && ram.read_clock == clk_id {
                seq_read_seeds.insert(ram.raddr);
                seq_read_seeds.extend(ram.read_enable);
            }
        }
        for check in flat.assertions.iter().filter(|a| a.clock == clk_id) {
            seq_read_seeds.insert(check.predicate);
        }
        for inst in flat
            .submodule_insts
            .iter()
            .filter(|inst| inst.clock == Some(clk_id))
        {
            seq_read_seeds.extend(inst.edge_input_sigs.iter().copied());
            if !inst.reset_matches_parent_primary
                && let Some(rsig) = inst.reset_sig
            {
                seq_read_seeds.insert(rsig);
            }
        }
        let mut dummy_w = HashSet::new();
        collect_stmt_sig_io(&stateful_reset_seq_stmts, &mut dummy_w, &mut seq_read_seeds);
        collect_stmt_sig_io(
            &stateful_unreset_seq_stmts,
            &mut dummy_w,
            &mut seq_read_seeds,
        );
        for island in &fused_islands {
            for &cnode in &island.stages[0].comb_nodes {
                let idx = comb_topo_indices[topo_pos[&cnode]];
                for &(rsig, _, _) in &node_reads[idx] {
                    seq_read_seeds.insert(rsig);
                }
            }
            collect_stmt_sig_io(
                &island.stages[0].seq_stmts,
                &mut dummy_w,
                &mut seq_read_seeds,
            );
            if let Some(gate) = &island.gate {
                collect_expr_sigs(gate, &mut seq_read_seeds);
            }
        }
        let (pre_seq_indices, _) = backward_cone(&seq_read_seeds, false);
        let pre_seq_comb_nodes: Vec<CombNode> = pre_seq_indices
            .into_iter()
            .map(|i| all_nodes[i])
            .filter(|n| !all_owned_comb_nodes.contains(n))
            .collect();

        // Reorder independent top-level seq statements so readers of wide registers run before
        // writers whenever WAW order allows (eliminating NBA shadow copies like `_old_rename`).
        reorder_seq_stmts_to_reduce_shadows(&mut stateful_reset_seq_stmts, flat, &stateful_set);
        reorder_seq_stmts_to_reduce_shadows(&mut stateful_unreset_seq_stmts, flat, &stateful_set);

        // Compute which stateful regs genuinely need NBA shadow copies: only those where a
        // stateful register bit is read after an earlier write to overlapping bits in seq order
        // (never counting `pre_seq_comb_nodes`, which already execute before snapshots are taken).
        let mut shadow_set: HashSet<FlatSigId> = HashSet::new();
        {
            let mut written: HashMap<FlatSigId, Vec<(u32, u32)>> = HashMap::new();
            collect_seq_shadow_needs(
                &stateful_reset_seq_stmts,
                &mut written,
                &mut shadow_set,
                flat,
                &stateful_set,
            );
            collect_seq_shadow_needs(
                &stateful_unreset_seq_stmts,
                &mut written,
                &mut shadow_set,
                flat,
                &stateful_set,
            );
        }
        {
            let mut written: HashMap<FlatSigId, Vec<(u32, u32)>> = HashMap::new();
            collect_seq_shadow_needs(
                &stateful_reset_stmts,
                &mut written,
                &mut shadow_set,
                flat,
                &stateful_set,
            );
            collect_seq_shadow_needs(
                &stateful_unreset_seq_stmts,
                &mut written,
                &mut shadow_set,
                flat,
                &stateful_set,
            );
        }
        let mut needs_shadow_regs: Vec<FlatSigId> = stateful_regs
            .iter()
            .copied()
            .filter(|r| shadow_set.contains(r))
            .collect();
        needs_shadow_regs.sort();

        // Compute domain-specific outputs (ports whose backward cone reads only this domain's island).
        let mut domain_output_ports = Vec::new();
        let mut domain_output_comb_nodes = Vec::new();
        let batch_strategy = if has_submod {
            BatchStrategy::StandardLoop
        } else if fused_islands.len() == 1 {
            let isl = &fused_islands[0];
            // A gated kernel batches only in single-clock designs, where it owns every port.
            let all_inputs_are_ports = isl
                .input_signals
                .iter()
                .all(|&s| flat.signal(s).kind == SignalKind::PortInput)
                && (isl.gate.is_none() || (isl.gate_reads_only_ports && flat.clocks.len() == 1));
            let out_reg_set: HashSet<FlatSigId> = isl.output_regs.iter().copied().collect();

            if !has_edge_effects
                && stateful_regs.is_empty()
                && all_inputs_are_ports
                && isl.depth >= 2
            {
                // Find all top-level output ports driven exclusively by this island's output_regs.
                let mut dom_out_seeds = HashSet::new();
                let mut total_nonzero_outputs = 0usize;
                for p in &flat.ports {
                    if p.dir == PortDir::Output && p.width > 0 {
                        total_nonzero_outputs += 1;
                        let (_, leaves) = backward_cone(&HashSet::from([p.signal]), false);
                        if !leaves.is_empty() && leaves.iter().all(|l| out_reg_set.contains(l)) {
                            domain_output_ports.push(p.signal);
                            dom_out_seeds.insert(p.signal);
                        }
                    }
                }
                // For single-clock designs, `step_batch_soa` writes EVERY top-level output port,
                // so `OpenLoopVectorized` is valid iff ALL non-zero outputs come solely from this
                // island (no direct combinational input-to-output bypasses). For multi-clock
                // designs, `step_batch_<clk>_domain_soa` writes only `domain_output_ports`.
                let open_loop_ok = if flat.clocks.len() == 1 {
                    !domain_output_ports.is_empty()
                        && domain_output_ports.len() == total_nonzero_outputs
                } else {
                    !domain_output_ports.is_empty()
                };
                if open_loop_ok {
                    let (dom_comb_idx, _) = backward_cone(&dom_out_seeds, false);
                    domain_output_comb_nodes = dom_comb_idx
                        .into_iter()
                        .map(|i| all_nodes[i])
                        .filter(|n| !all_owned_comb_nodes.contains(n))
                        .collect();
                    BatchStrategy::OpenLoopVectorized {
                        island_id: isl.id,
                        depth: isl.depth,
                    }
                } else if flat.clocks.len() == 1 && isl.depth >= 2 {
                    // Single-clock design with combinational input-to-output feedthrough alongside
                    // a fused island: `ClosedLoopSuperStep` evaluates the combinational outputs
                    // cycle-by-cycle in Phase 1 while still batch-vectorizing the fused island!
                    BatchStrategy::ClosedLoopSuperStep { k_min: isl.depth }
                } else {
                    BatchStrategy::StandardLoop
                }
            } else if flat.clocks.len() == 1 && isl.depth >= 2 {
                // Closed-loop hybrid: stateful FSM + pure pipeline of depth L >= 2!
                BatchStrategy::ClosedLoopSuperStep { k_min: isl.depth }
            } else {
                BatchStrategy::StandardLoop
            }
        } else if !fused_islands.is_empty() && flat.clocks.len() == 1 {
            // Multiple fused islands (e.g., multi-tap split pipeline or parallel pipelines + FSM):
            // super-step at `k_min = min(island.depth)` across all islands on this clock!
            let k_min = fused_islands.iter().map(|i| i.depth).min().unwrap_or(0);
            if k_min >= 2 {
                BatchStrategy::ClosedLoopSuperStep { k_min }
            } else {
                BatchStrategy::StandardLoop
            }
        } else {
            BatchStrategy::StandardLoop
        };

        // Super-stepping assumes every ring rotates on every edge; a gated ring does not.
        let batch_strategy = match batch_strategy {
            BatchStrategy::ClosedLoopSuperStep { .. }
                if fused_islands.iter().any(|i| i.gate.is_some()) =>
            {
                BatchStrategy::StandardLoop
            }
            other => other,
        };

        domains.push(ClockDomainAnalysis {
            clock: clk_id,
            fused_islands,
            stateful_regs,
            stateful_reset_stmts,
            cascaded_async_reset_stmts: Vec::new(),
            stateful_unreset_regs,
            stateful_reset_seq_stmts,
            stateful_unreset_seq_stmts,
            pre_seq_comb_nodes,
            needs_shadow_regs,
            domain_output_ports,
            domain_output_comb_nodes,
            batch_strategy,
        });
    }

    // 2b. Propagate asynchronous resets transitively across clock domains (`withResetFrom`).
    let valid_reg_set: HashSet<FlatSigId> = flat
        .signals
        .iter()
        .filter(|s| s.kind == SignalKind::Reg && s.width > 0)
        .map(|s| s.id)
        .collect();
    for dom in &mut domains {
        let clk = &flat.clocks[dom.clock.0 as usize];
        let Some(root_rst) = clk.reset_active_high_signal else {
            continue;
        };
        let mut active_async_sigs: HashSet<FlatSigId> = HashSet::from([root_rst]);
        let mut visited_sbs: HashSet<usize> = HashSet::new();
        let mut cascaded: Vec<Stmt> = Vec::new();
        loop {
            let mut progressed = false;
            for (sbi, sb) in flat.seq_blocks.iter().enumerate() {
                if visited_sbs.contains(&sbi) {
                    continue;
                }
                let Some(ref rst) = sb.reset else {
                    continue;
                };
                if rst.kind != IrResetKind::Async {
                    continue;
                }
                if sb.clock == clk.id && is_primary_clock_reset(clk, sb) {
                    continue;
                }
                if active_async_sigs.contains(&rst.signal) {
                    visited_sbs.insert(sbi);
                    progressed = true;
                    let filtered = filter_stmts_for_regs(&rst.stmts, &valid_reg_set);
                    for stmt in &filtered {
                        if let Stmt::Assign {
                            lhs: LValue::Whole { signal },
                            rhs: Expr::Const(c),
                        } = stmt
                            && c.as_u128() == Some(1)
                        {
                            let sig = FlatSigId(signal.0);
                            if flat.signal(sig).width == 1 {
                                active_async_sigs.insert(sig);
                            }
                        }
                    }
                    cascaded.extend(filtered);
                }
            }
            if !progressed {
                break;
            }
        }
        dom.cascaded_async_reset_stmts = cascaded;
    }

    // 3. Compute combinational nodes needed to materialize all top-level outputs.
    let (out_comb_indices, _) = backward_cone(&top_output_sigs, false);
    let output_comb_nodes: Vec<CombNode> = out_comb_indices
        .into_iter()
        .map(|i| all_nodes[i])
        .filter(|n| !all_owned_comb_nodes.contains(n))
        .collect();

    // 4. Partition `output_comb_nodes` into state-only (`eval_state_comb`) vs. input-dependent
    //    (`eval_comb`) so state-only logic is evaluated once per cycle instead of twice.
    let mut input_dep_sigs: HashSet<FlatSigId> = flat
        .signals
        .iter()
        .filter(|s| s.kind == SignalKind::PortInput)
        .map(|s| s.id)
        .collect();
    let mut state_only_set: HashSet<CombNode> = HashSet::new();
    for &cnode in &comb_topo {
        let idx = comb_topo_indices[topo_pos[&cnode]];
        let reads_input = match cnode {
            CombNode::MemoryRead { memory, .. } if flat.memories[memory].synchronous => false,
            _ => node_reads[idx]
                .iter()
                .any(|(rsig, _, _)| input_dep_sigs.contains(rsig)),
        };
        if reads_input {
            for &(wsig, _, _) in &node_writes[idx] {
                input_dep_sigs.insert(wsig);
            }
        } else {
            state_only_set.insert(cnode);
        }
    }

    // Count all non-owned writers per signal so we only hoist a node into `state_output_comb_nodes`
    // if every writer of every signal it writes is also hoisted (avoiding partial-slice splits).
    let out_set: HashSet<CombNode> = output_comb_nodes.iter().copied().collect();
    let mut total_writers: HashMap<FlatSigId, usize> = HashMap::new();
    let mut state_out_writers: HashMap<FlatSigId, usize> = HashMap::new();
    for &cnode in &comb_topo {
        if all_owned_comb_nodes.contains(&cnode) {
            continue;
        }
        let idx = comb_topo_indices[topo_pos[&cnode]];
        let mut ws: Vec<FlatSigId> = node_writes[idx].iter().map(|(s, _, _)| *s).collect();
        ws.sort();
        ws.dedup();
        let is_cand = out_set.contains(&cnode) && state_only_set.contains(&cnode);
        for s in ws {
            *total_writers.entry(s).or_insert(0) += 1;
            if is_cand {
                *state_out_writers.entry(s).or_insert(0) += 1;
            }
        }
    }
    let mut eligible_state_out: HashSet<CombNode> = output_comb_nodes
        .iter()
        .copied()
        .filter(|cnode| {
            if !state_only_set.contains(cnode) {
                return false;
            }
            let idx = comb_topo_indices[topo_pos[cnode]];
            node_writes[idx]
                .iter()
                .all(|(s, _, _)| state_out_writers.get(s) == total_writers.get(s))
        })
        .collect();
    // Worklist prune: if a node reads a wire whose writer wasn't eligible, demote it too.
    let node_is_eligible = |cnode: CombNode, writer_cnt: &HashMap<FlatSigId, usize>| -> bool {
        let idx = comb_topo_indices[topo_pos[&cnode]];
        match cnode {
            CombNode::MemoryRead { memory, .. } if flat.memories[memory].synchronous => true,
            CombNode::CombBlock(bi)
                if matches!(
                    flat.submodule_eval_blocks.get(&bi),
                    Some((_, crate::submod::SubmoduleEvalKind::StateOut))
                ) =>
            {
                true
            }
            _ => node_reads[idx].iter().all(|(rsig, _, _)| {
                let k = flat.signal(*rsig).kind;
                k == SignalKind::Reg || writer_cnt.get(rsig).copied().unwrap_or(0) > 0
            }),
        }
    };
    let mut eligible_writer_count: HashMap<FlatSigId, usize> = HashMap::new();
    let mut unique_wsigs: Vec<FlatSigId> = Vec::new();
    for &cnode in &output_comb_nodes {
        if !eligible_state_out.contains(&cnode) {
            continue;
        }
        let idx = comb_topo_indices[topo_pos[&cnode]];
        unique_wsigs.clear();
        unique_wsigs.extend(node_writes[idx].iter().map(|&(s, _, _)| s));
        unique_wsigs.sort_unstable_by_key(|s| s.0);
        unique_wsigs.dedup();
        for &wsig in &unique_wsigs {
            *eligible_writer_count.entry(wsig).or_insert(0) += 1;
        }
    }
    let mut prune_queue: VecDeque<CombNode> = VecDeque::new();
    for &cnode in &output_comb_nodes {
        if eligible_state_out.contains(&cnode) && !node_is_eligible(cnode, &eligible_writer_count) {
            prune_queue.push_back(cnode);
        }
    }
    while let Some(cnode) = prune_queue.pop_front() {
        if !eligible_state_out.remove(&cnode) {
            continue;
        }
        let idx = comb_topo_indices[topo_pos[&cnode]];
        unique_wsigs.clear();
        unique_wsigs.extend(node_writes[idx].iter().map(|&(s, _, _)| s));
        unique_wsigs.sort_unstable_by_key(|s| s.0);
        unique_wsigs.dedup();
        for &wsig in &unique_wsigs {
            let became_zero = if let Some(cnt) = eligible_writer_count.get_mut(&wsig) {
                *cnt -= 1;
                *cnt == 0
            } else {
                false
            };
            if became_zero && let Some(readers) = comb_readers_by_sig.get(&wsig) {
                for &r_idx in readers {
                    let rn = all_nodes[r_idx];
                    if eligible_state_out.contains(&rn) {
                        prune_queue.push_back(rn);
                    }
                }
            }
        }
    }

    let mut state_output_comb_nodes = Vec::new();
    let mut input_output_comb_nodes = Vec::new();
    for &cnode in &output_comb_nodes {
        if eligible_state_out.contains(&cnode) {
            state_output_comb_nodes.push(cnode);
        } else {
            input_output_comb_nodes.push(cnode);
        }
    }

    // Identify internal wires produced by `state_output_comb_nodes` that are read outside it.
    let mut state_out_written_wires: HashSet<FlatSigId> = HashSet::new();
    for &cnode in &state_output_comb_nodes {
        let idx = comb_topo_indices[topo_pos[&cnode]];
        for &(wsig, _, _) in &node_writes[idx] {
            if flat.signal(wsig).kind == SignalKind::Wire {
                state_out_written_wires.insert(wsig);
            }
        }
    }
    let mut external_reads: HashSet<FlatSigId> = HashSet::new();
    for &cnode in &input_output_comb_nodes {
        let idx = comb_topo_indices[topo_pos[&cnode]];
        for &(rsig, _, _) in &node_reads[idx] {
            external_reads.insert(rsig);
        }
    }
    for dom in &domains {
        for &cnode in &dom.pre_seq_comb_nodes {
            if eligible_state_out.contains(&cnode) {
                continue;
            }
            let idx = comb_topo_indices[topo_pos[&cnode]];
            for &(rsig, _, _) in &node_reads[idx] {
                external_reads.insert(rsig);
            }
        }
        let mut dummy_w = HashSet::new();
        collect_stmt_sig_io(&dom.stateful_reset_seq_stmts, &mut dummy_w, &mut external_reads);
        collect_stmt_sig_io(&dom.stateful_unreset_seq_stmts, &mut dummy_w, &mut external_reads);
        for isl in &dom.fused_islands {
            for &s in &isl.input_signals {
                external_reads.insert(s);
            }
            if let Some(gate) = &isl.gate {
                collect_expr_sigs(gate, &mut external_reads);
            }
        }
    }
    for check in &flat.assertions {
        external_reads.insert(check.predicate);
    }
    for ram in &flat.memories {
        external_reads.insert(ram.raddr);
        external_reads.insert(ram.waddr);
        external_reads.insert(ram.wdata);
        external_reads.insert(ram.wmask);
        external_reads.extend(ram.enable);
        external_reads.extend(ram.read_enable);
    }
    for inst in &flat.submodule_insts {
        external_reads.extend(inst.edge_input_sigs.iter().copied());
        if !inst.reset_matches_parent_primary
            && let Some(rsig) = inst.reset_sig
        {
            external_reads.insert(rsig);
        }
    }
    let mut cached_state_wires: Vec<FlatSigId> = state_out_written_wires
        .intersection(&external_reads)
        .copied()
        .collect();
    cached_state_wires.sort();

    Ok(AnalyzedDesign {
        comb_topo,
        output_comb_nodes,
        state_output_comb_nodes,
        input_output_comb_nodes,
        cached_state_wires,
        domains,
        eliminated_regs: all_eliminated_regs,
        ring_output_regs: all_ring_output_regs,
    })
}

/// Infer an order only for unambiguous, single-predecessor chains. A fork
/// ends a chain, and a cycle has no head, so it cannot be traversed here.
fn dynamic_chains(
    regs: &BTreeSet<FlatSigId>,
    leaves: impl Fn(FlatSigId) -> HashSet<FlatSigId>,
) -> Vec<BTreeMap<i64, Vec<FlatSigId>>> {
    let mut next = HashMap::new();
    for &reg in regs {
        let inputs = leaves(reg);
        if inputs.len() == 1 {
            let prev = *inputs.iter().next().unwrap();
            if prev != reg && regs.contains(&prev) {
                next.entry(prev)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(reg));
            }
        }
    }
    let children: HashSet<_> = next.values().flatten().copied().collect();
    regs.iter()
        .filter(|r| !children.contains(r) && matches!(next.get(r), Some(Some(_))))
        .map(|&head| {
            std::iter::successors(Some(head), |r| next.get(r).copied().flatten())
                .enumerate()
                .map(|(offset, reg)| (offset as i64, vec![reg]))
                .collect()
        })
        .collect()
}

/// Return only nodes downstream of the eliminated registers. Independent inputs
/// to the same stage (e.g. a constant wire also driving a RAM port) stay shared.
/// Any consumer outside the next stage prevents eliminating the registers.
#[allow(clippy::too_many_arguments)]
fn exclusive_consumers(
    prev_regs: &HashSet<FlatSigId>,
    allowed_comb: &HashSet<usize>,
    allowed_regs: &HashSet<FlatSigId>,
    all_nodes: &[CombNode],
    node_writes: &[Vec<(FlatSigId, u32, u32)>],
    comb_readers_by_sig: &HashMap<FlatSigId, Vec<usize>>,
    observed: &HashSet<FlatSigId>,
    seq_consumers: &HashMap<FlatSigId, HashSet<FlatSigId>>,
) -> Option<HashSet<CombNode>> {
    let mut owned = HashSet::new();
    let mut visited_sigs: HashSet<FlatSigId> = HashSet::new();
    let mut queue: VecDeque<FlatSigId> = VecDeque::new();
    for &r in prev_regs {
        if observed.contains(&r) {
            return None;
        }
        visited_sigs.insert(r);
        queue.push_back(r);
    }

    while let Some(sig) = queue.pop_front() {
        // Check all combinational nodes reading `sig`.
        if let Some(readers) = comb_readers_by_sig.get(&sig) {
            for &nidx in readers {
                if !allowed_comb.contains(&nidx) {
                    return None;
                }
                owned.insert(all_nodes[nidx]);
                for &(wsig, _, _) in &node_writes[nidx] {
                    if observed.contains(&wsig) {
                        return None;
                    }
                    if visited_sigs.insert(wsig) {
                        queue.push_back(wsig);
                    }
                }
            }
        }

        if seq_consumers
            .get(&sig)
            .is_some_and(|regs| !regs.is_subset(allowed_regs))
        {
            return None;
        }
    }

    Some(owned)
}

/// Splits a register's update `if gate { body }` (no else) into `(gate, body)` when `body`
/// overwrites every bit of `reg`, so the register either fully updates or holds.
fn split_gate(stmts: &[Stmt], reg: FlatSigId, width: u32) -> Option<(Expr, Vec<Stmt>)> {
    let [
        Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        },
    ] = stmts
    else {
        return None;
    };
    (else_stmts.is_empty() && is_unconditionally_assigned(then_stmts, reg, width))
        .then(|| (cond.clone(), then_stmts.clone()))
}

/// Computes guaranteed unconditionally written `[lo, hi)` bit ranges for signals written
/// on all control-flow paths through `stmts` in a single traversal. When `targets` is `Some`,
/// only signals in `targets` are tracked.
fn compute_unconditional_writes_for(
    stmts: &[Stmt],
    targets: Option<&FastSet<FlatSigId>>,
    flat: &FlatDesign,
) -> FastMap<FlatSigId, Vec<(u32, u32)>> {
    let mut acc: FastMap<FlatSigId, Vec<(u32, u32)>> = FastMap::default();
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                let sig = FlatSigId(lhs.signal().0);
                if let Some(t) = targets
                    && !t.contains(&sig)
                {
                    continue;
                }
                let width = flat.signal(sig).width;
                if width == 0 {
                    continue;
                }
                match *lhs {
                    LValue::Whole { .. } => acc.entry(sig).or_default().push((0, width)),
                    LValue::Slice { lo, width: w, .. } => {
                        let hi = lo.saturating_add(w).min(width);
                        if lo < hi {
                            acc.entry(sig).or_default().push((lo, hi));
                        }
                    }
                }
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                if !else_stmts.is_empty() && !then_stmts.is_empty() {
                    let a = compute_unconditional_writes_for(then_stmts, targets, flat);
                    if a.is_empty() {
                        continue;
                    }
                    let b = compute_unconditional_writes_for(else_stmts, targets, flat);
                    for (sig, ra) in a {
                        if let Some(rb) = b.get(&sig) {
                            let isect = intersect_ranges(&ra, rb);
                            if !isect.is_empty() {
                                acc.entry(sig).or_default().extend(isect);
                            }
                        }
                    }
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let sw = scrutinee.width();
                let exhaustive_without_default = if sw <= 16 {
                    let mut uniq: FastSet<&neo_ir::BitConst> = FastSet::default();
                    for item in items {
                        for p in &item.patterns {
                            uniq.insert(p);
                        }
                    }
                    uniq.len() == (1usize << sw)
                } else {
                    false
                };
                if !default.is_empty() || (exhaustive_without_default && !items.is_empty()) {
                    let mut common = if !default.is_empty() {
                        compute_unconditional_writes_for(default, targets, flat)
                    } else {
                        compute_unconditional_writes_for(&items[0].stmts, targets, flat)
                    };
                    if common.is_empty() {
                        continue;
                    }
                    let start_idx = if default.is_empty() { 1 } else { 0 };
                    for item in &items[start_idx..] {
                        if item.stmts.is_empty() {
                            common.clear();
                            break;
                        }
                        let arm = compute_unconditional_writes_for(&item.stmts, targets, flat);
                        common.retain(|sig, cr| {
                            let Some(ar) = arm.get(sig) else {
                                return false;
                            };
                            *cr = intersect_ranges(cr, ar);
                            !cr.is_empty()
                        });
                        if common.is_empty() {
                            break;
                        }
                    }
                    for (sig, rs) in common {
                        acc.entry(sig).or_default().extend(rs);
                    }
                }
            }
        }
    }
    for ranges in acc.values_mut() {
        *ranges = merge_ranges(std::mem::take(ranges));
    }
    acc
}

/// Returns the subset of `targets` whose entire bit range `[0..width)` is unconditionally
/// overwritten on every control-flow path through `stmts`, computed in a single traversal.
pub(crate) fn unconditionally_assigned_regs(
    stmts: &[Stmt],
    targets: &FastSet<FlatSigId>,
    flat: &FlatDesign,
) -> FastSet<FlatSigId> {
    if targets.is_empty() {
        return FastSet::default();
    }
    let written = compute_unconditional_writes_for(stmts, Some(targets), flat);
    let mut out = FastSet::default();
    for &sig in targets {
        let width = flat.signal(sig).width;
        if width == 0
            || written
                .get(&sig)
                .is_some_and(|ranges| covered_bits(ranges, width) == width)
        {
            out.insert(sig);
        }
    }
    out
}

/// Checks if `reg` has all bits `[0..width)` unconditionally overwritten on every path through `stmts`.
#[allow(dead_code)]
pub(crate) fn is_unconditionally_assigned(stmts: &[Stmt], reg: FlatSigId, width: u32) -> bool {
    if width == 0 {
        return true;
    }
    let covered = guaranteed_written_ranges(stmts, reg, width);
    covered_bits(&covered, width) == width
}

fn guaranteed_written_ranges(stmts: &[Stmt], reg: FlatSigId, width: u32) -> Vec<(u32, u32)> {
    let mut acc: Vec<(u32, u32)> = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                if lhs.signal().0 == reg.0 {
                    match *lhs {
                        LValue::Whole { .. } => acc.push((0, width)),
                        LValue::Slice { lo, width: w, .. } => {
                            let hi = lo.saturating_add(w).min(width);
                            if lo < hi {
                                acc.push((lo, hi));
                            }
                        }
                    }
                }
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                if !else_stmts.is_empty() {
                    let a = guaranteed_written_ranges(then_stmts, reg, width);
                    let b = guaranteed_written_ranges(else_stmts, reg, width);
                    acc.extend(intersect_ranges(&a, &b));
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let sw = scrutinee.width();
                let exhaustive_without_default = if sw <= 16 {
                    let mut uniq: HashSet<&neo_ir::BitConst> = HashSet::new();
                    for item in items {
                        for p in &item.patterns {
                            uniq.insert(p);
                        }
                    }
                    uniq.len() == (1usize << sw)
                } else {
                    false
                };
                if !default.is_empty() || (exhaustive_without_default && !items.is_empty()) {
                    let mut common = if !default.is_empty() {
                        guaranteed_written_ranges(default, reg, width)
                    } else {
                        guaranteed_written_ranges(&items[0].stmts, reg, width)
                    };
                    let start_idx = if default.is_empty() { 1 } else { 0 };
                    for item in &items[start_idx..] {
                        let arm = guaranteed_written_ranges(&item.stmts, reg, width);
                        common = intersect_ranges(&common, &arm);
                    }
                    acc.extend(common);
                }
            }
        }
    }
    merge_ranges(acc)
}

fn merge_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        if lo >= hi {
            continue;
        }
        if let Some(last) = out.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else {
            out.push((lo, hi));
        }
    }
    out
}

fn intersect_ranges(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for &(alo, ahi) in a {
        for &(blo, bhi) in b {
            let lo = alo.max(blo);
            let hi = ahi.min(bhi);
            if lo < hi {
                out.push((lo, hi));
            }
        }
    }
    merge_ranges(out)
}

fn covered_bits(ranges: &[(u32, u32)], width: u32) -> u32 {
    let merged = merge_ranges(
        ranges
            .iter()
            .map(|&(lo, hi)| (lo.min(width), hi.min(width)))
            .collect(),
    );
    merged.into_iter().map(|(lo, hi)| hi - lo).sum()
}

fn stmts_are_const_only(stmts: &[Stmt]) -> bool {
    let mut ws = HashSet::new();
    let mut rs = HashSet::new();
    collect_stmt_sig_io(stmts, &mut ws, &mut rs);
    rs.is_empty()
}

/// Partitions `stmts` by target signal in a single traversal, producing per-register statement
/// slices equivalent to calling `filter_stmts_for_regs(stmts, &{r})` for every written register.
fn split_stmts_by_reg(stmts: &[Stmt]) -> HashMap<FlatSigId, Vec<Stmt>> {
    let mut out: HashMap<FlatSigId, Vec<Stmt>> = HashMap::new();
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                out.entry(FlatSigId(lhs.signal().0))
                    .or_default()
                    .push(Stmt::Assign {
                        lhs: lhs.clone(),
                        rhs: rhs.clone(),
                    });
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let mut t_map = split_stmts_by_reg(then_stmts);
                let mut e_map = split_stmts_by_reg(else_stmts);
                let mut regs: Vec<FlatSigId> = t_map.keys().copied().collect();
                for &r in e_map.keys() {
                    if !t_map.contains_key(&r) {
                        regs.push(r);
                    }
                }
                for r in regs {
                    let t = t_map.remove(&r).unwrap_or_default();
                    let e = e_map.remove(&r).unwrap_or_default();
                    out.entry(r).or_default().push(Stmt::If {
                        cond: cond.clone(),
                        then_stmts: t,
                        else_stmts: e,
                    });
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => {
                let mut arm_maps: Vec<HashMap<FlatSigId, Vec<Stmt>>> = items
                    .iter()
                    .map(|it| split_stmts_by_reg(&it.stmts))
                    .collect();
                let mut def_map = split_stmts_by_reg(default);
                let mut regs: HashSet<FlatSigId> = HashSet::new();
                for m in &arm_maps {
                    regs.extend(m.keys().copied());
                }
                regs.extend(def_map.keys().copied());
                for r in regs {
                    let new_items = items
                        .iter()
                        .zip(arm_maps.iter_mut())
                        .map(|(it, amap)| neo_ir::CaseItem {
                            patterns: it.patterns.clone(),
                            stmts: amap.remove(&r).unwrap_or_default(),
                        })
                        .collect();
                    let new_default = def_map.remove(&r).unwrap_or_default();
                    out.entry(r).or_default().push(Stmt::Case {
                        scrutinee: scrutinee.clone(),
                        unique: *unique,
                        items: new_items,
                        default: new_default,
                    });
                }
            }
        }
    }
    out
}

/// Filters `stmts` to retain only branches/assignments targeting signals in `keep_regs`.
pub fn filter_stmts_for_regs(stmts: &[Stmt], keep_regs: &HashSet<FlatSigId>) -> Vec<Stmt> {
    let mut out = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                if keep_regs.contains(&FlatSigId(lhs.signal().0)) {
                    out.push(Stmt::Assign {
                        lhs: lhs.clone(),
                        rhs: rhs.clone(),
                    });
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let t = filter_stmts_for_regs(then_stmts, keep_regs);
                let e = filter_stmts_for_regs(else_stmts, keep_regs);
                if !t.is_empty() || !e.is_empty() {
                    out.push(Stmt::If {
                        cond: cond.clone(),
                        then_stmts: t,
                        else_stmts: e,
                    });
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => {
                let new_items: Vec<_> = items
                    .iter()
                    .map(|it| neo_ir::CaseItem {
                        patterns: it.patterns.clone(),
                        stmts: filter_stmts_for_regs(&it.stmts, keep_regs),
                    })
                    .collect();
                let new_default = filter_stmts_for_regs(default, keep_regs);
                let any_nonempty =
                    !new_default.is_empty() || new_items.iter().any(|it| !it.stmts.is_empty());
                if any_nonempty {
                    out.push(Stmt::Case {
                        scrutinee: scrutinee.clone(),
                        unique: *unique,
                        items: new_items,
                        default: new_default,
                    });
                }
            }
        }
    }
    out
}

/// Reorders top-level `seq` statements to move readers of stateful registers ahead of writers
/// whenever no overlapping WAW (write-after-write) dependency is violated. This preserves exact
/// sequential last-write-wins semantics while eliminating unnecessary NBA shadow copies.
pub(crate) fn reorder_seq_stmts_to_reduce_shadows(
    stmts: &mut Vec<Stmt>,
    flat: &FlatDesign,
    stateful_set: &HashSet<FlatSigId>,
) {
    let n = stmts.len();
    if !(2..=16384).contains(&n) {
        return;
    }

    let canonicalize_intervals = |ivs: &mut Vec<(FlatSigId, u32, u32)>| {
        if ivs.len() <= 1 {
            return;
        }
        ivs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut out_len = 0usize;
        for idx in 0..ivs.len() {
            let cur = ivs[idx];
            if out_len > 0 && ivs[out_len - 1].0 == cur.0 && cur.1 <= ivs[out_len - 1].2 {
                ivs[out_len - 1].2 = ivs[out_len - 1].2.max(cur.2);
            } else {
                ivs[out_len] = cur;
                out_len += 1;
            }
        }
        ivs.truncate(out_len);
    };

    type StmtIntervalsBySig = HashMap<FlatSigId, Vec<(usize, Vec<(u32, u32)>)>>;
    let mut writers_by_sig: StmtIntervalsBySig = HashMap::new();
    let mut readers_by_sig: StmtIntervalsBySig = HashMap::new();
    let mut ws = Vec::new();
    let mut rs = Vec::new();
    let push_grouped = |ivs: &[(FlatSigId, u32, u32)],
                        i: usize,
                        by_sig: &mut StmtIntervalsBySig| {
        let mut start = 0usize;
        while start < ivs.len() {
            let sig = ivs[start].0;
            let mut end = start + 1;
            while end < ivs.len() && ivs[end].0 == sig {
                end += 1;
            }
            let ranges = ivs[start..end].iter().map(|&(_, lo, hi)| (lo, hi)).collect();
            by_sig.entry(sig).or_default().push((i, ranges));
            start = end;
        }
    };
    for (i, s) in stmts.iter().enumerate() {
        ws.clear();
        rs.clear();
        collect_stmt_comb_io(std::slice::from_ref(s), flat, &mut ws, &mut rs);
        ws.retain(|(sig, _, _)| stateful_set.contains(sig));
        rs.retain(|(sig, _, _)| stateful_set.contains(sig));
        canonicalize_intervals(&mut ws);
        canonicalize_intervals(&mut rs);
        push_grouped(&ws, i, &mut writers_by_sig);
        push_grouped(&rs, i, &mut readers_by_sig);
    }

    let ranges_overlap = |a: &[(u32, u32)], b: &[(u32, u32)]| -> bool {
        for &(la, ha) in a {
            for &(lb, hb) in b {
                if la < hb && lb < ha {
                    return true;
                }
            }
        }
        false
    };
    let ranges_subsume = |outer: &[(u32, u32)], inner: &[(u32, u32)]| -> bool {
        inner
            .iter()
            .all(|&(li, hi)| outer.iter().any(|&(lo, ho)| lo <= li && ho >= hi))
    };

    // Hard WAW edges: if i < j write overlapping bits of the same reg, i must precede j.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for wlist in writers_by_sig.values() {
        for a in 0..wlist.len() {
            let (ia, ra) = &wlist[a];
            for (ib, rb) in &wlist[(a + 1)..] {
                if ranges_overlap(ra, rb) {
                    adj[*ia].push(*ib);
                    // Any subsequent write overlapping `ra` also overlaps `rb`, so
                    // transitive reachability via ib ->* ic already enforces ia < ic.
                    if ranges_subsume(rb, ra) {
                        break;
                    }
                }
            }
        }
    }
    for edges in &mut adj {
        if edges.len() > 1 {
            edges.sort_unstable();
            edges.dedup();
        }
    }

    // Check if `dst` is reachable from `src` in `adj` using a reusable timestamp array.
    let mut vis = vec![0u32; n];
    let mut stamp = 0u32;
    let mut stack = Vec::new();
    let is_reachable = |adj: &[Vec<usize>],
                        vis: &mut [u32],
                        stamp: &mut u32,
                        stack: &mut Vec<usize>,
                        src: usize,
                        dst: usize|
     -> bool {
        *stamp = stamp.wrapping_add(1);
        if *stamp == 0 {
            vis.fill(0);
            *stamp = 1;
        }
        let s = *stamp;
        stack.clear();
        stack.push(src);
        vis[src] = s;
        while let Some(u) = stack.pop() {
            if u == dst {
                return true;
            }
            for &v in &adj[u] {
                if vis[v] != s {
                    vis[v] = s;
                    stack.push(v);
                }
            }
        }
        false
    };

    // Soft WAR edges: if statement i writes bits that statement j reads (for any i != j,
    // including preserving pre-existing j < i ordering), weight j -> i by total overlapping
    // register width so wide BitVec/array shadows beat narrow scalar shadows.
    let mut war_map: HashMap<(usize, usize), u64> = HashMap::new();
    for (sig, wlist) in &writers_by_sig {
        let Some(rlist) = readers_by_sig.get(sig) else {
            continue;
        };
        let sig_w = flat.signal(*sig).width as u64;
        for (i, w_ivs) in wlist {
            for (j, r_ivs) in rlist {
                if i != j && ranges_overlap(w_ivs, r_ivs) {
                    *war_map.entry((*i, *j)).or_insert(0) += sig_w;
                }
            }
        }
    }
    if war_map.is_empty() {
        return;
    }
    let mut war_pairs: Vec<(u64, usize, usize)> = war_map
        .into_iter()
        .map(|((i, j), w)| (w, i, j))
        .collect();
    war_pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    war_pairs.truncate(20_000);
    for (_, i, j) in war_pairs {
        // Add soft edge j -> i iff i cannot reach j (would form a cycle).
        if !adj[j].contains(&i) && !is_reachable(&adj, &mut vis, &mut stamp, &mut stack, i, j) {
            adj[j].push(i);
        }
    }

    // Deterministic Kahn's topological sort (tie-breaking by original index so unchanged groups stay adjacent).
    let mut indeg = vec![0usize; n];
    for edges in &adj {
        for &v in edges {
            indeg[v] += 1;
        }
    }
    let mut ready: BTreeSet<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(u) = ready.pop_first() {
        order.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.insert(v);
            }
        }
    }
    if order.len() == n {
        let mut orig: Vec<Option<Stmt>> = stmts.drain(..).map(Some).collect();
        for idx in order {
            stmts.push(orig[idx].take().unwrap());
        }
    }
}

/// Bit-accurate NBA shadow hazard detector across sequential statements.
/// Tracks written bit intervals along mutually exclusive `if`/`case` branches independently
/// and marks a stateful register for snapshotting only if a read overlaps an earlier write.
pub(crate) fn collect_seq_shadow_needs(
    stmts: &[Stmt],
    written: &mut HashMap<FlatSigId, Vec<(u32, u32)>>,
    shadowed: &mut HashSet<FlatSigId>,
    flat: &FlatDesign,
    stateful_set: &HashSet<FlatSigId>,
) {
    let mut layers = vec![std::mem::take(written)];
    collect_seq_shadow_needs_layered(stmts, &mut layers, shadowed, flat, stateful_set);
    *written = layers.pop().unwrap();
}

fn collect_seq_shadow_needs_layered(
    stmts: &[Stmt],
    layers: &mut Vec<HashMap<FlatSigId, Vec<(u32, u32)>>>,
    shadowed: &mut HashSet<FlatSigId>,
    flat: &FlatDesign,
    stateful_set: &HashSet<FlatSigId>,
) {
    let check_expr = |expr: &Expr,
                      layers: &[HashMap<FlatSigId, Vec<(u32, u32)>>],
                      shadowed: &mut HashSet<FlatSigId>| {
        let mut reads = Vec::new();
        collect_expr_intervals(expr, flat, &mut reads);
        for (sig, lo, hi) in reads {
            if stateful_set.contains(&sig)
                && !shadowed.contains(&sig)
                && layers.iter().rev().any(|layer| {
                    layer
                        .get(&sig)
                        .is_some_and(|ranges| ranges.iter().any(|&(wlo, whi)| lo < whi && wlo < hi))
                })
            {
                shadowed.insert(sig);
            }
        }
    };

    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                check_expr(rhs, layers, shadowed);
                if let Some((sig, lo, hi)) = lvalue_interval(lhs, flat)
                    && stateful_set.contains(&sig)
                {
                    let top = layers.last_mut().unwrap();
                    let entry = top.entry(sig).or_default();
                    entry.push((lo, hi));
                    *entry = merge_ranges(std::mem::take(entry));
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                check_expr(cond, layers, shadowed);
                if else_stmts.is_empty() {
                    collect_seq_shadow_needs_layered(
                        then_stmts,
                        layers,
                        shadowed,
                        flat,
                        stateful_set,
                    );
                } else if then_stmts.is_empty() {
                    collect_seq_shadow_needs_layered(
                        else_stmts,
                        layers,
                        shadowed,
                        flat,
                        stateful_set,
                    );
                } else {
                    layers.push(HashMap::new());
                    collect_seq_shadow_needs_layered(
                        then_stmts,
                        layers,
                        shadowed,
                        flat,
                        stateful_set,
                    );
                    let w_then = layers.pop().unwrap();

                    layers.push(HashMap::new());
                    collect_seq_shadow_needs_layered(
                        else_stmts,
                        layers,
                        shadowed,
                        flat,
                        stateful_set,
                    );
                    let w_else = layers.pop().unwrap();

                    let top = layers.last_mut().unwrap();
                    merge_written_map(top, w_then);
                    merge_written_map(top, w_else);
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                check_expr(scrutinee, layers, shadowed);
                let mut non_empty_arms: Vec<&[Stmt]> = items
                    .iter()
                    .filter_map(|it| (!it.stmts.is_empty()).then_some(it.stmts.as_slice()))
                    .collect();
                if !default.is_empty() {
                    non_empty_arms.push(default);
                }
                match non_empty_arms.as_slice() {
                    [] => {}
                    [only] => {
                        collect_seq_shadow_needs_layered(
                            only,
                            layers,
                            shadowed,
                            flat,
                            stateful_set,
                        );
                    }
                    arms => {
                        let mut case_merged: HashMap<FlatSigId, Vec<(u32, u32)>> = HashMap::new();
                        for arm in arms {
                            layers.push(HashMap::new());
                            collect_seq_shadow_needs_layered(
                                arm,
                                layers,
                                shadowed,
                                flat,
                                stateful_set,
                            );
                            let w_arm = layers.pop().unwrap();
                            merge_written_map(&mut case_merged, w_arm);
                        }
                        merge_written_map(layers.last_mut().unwrap(), case_merged);
                    }
                }
            }
        }
    }
}

fn merge_written_map(
    dst: &mut HashMap<FlatSigId, Vec<(u32, u32)>>,
    src: HashMap<FlatSigId, Vec<(u32, u32)>>,
) {
    for (sig, ranges) in src {
        match dst.entry(sig) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(ranges);
            }
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let entry = occ.get_mut();
                if entry.as_slice() != ranges.as_slice()
                    && !ranges.iter().all(|&(lo, hi)| {
                        entry.iter().any(|&(elo, ehi)| elo <= lo && hi <= ehi)
                    })
                {
                    entry.extend(ranges);
                    *entry = merge_ranges(std::mem::take(entry));
                }
            }
        }
    }
}

pub(crate) fn lvalue_interval(lv: &LValue, flat: &FlatDesign) -> Option<(FlatSigId, u32, u32)> {
    let sig = FlatSigId(lv.signal().0);
    let w = flat.signal(sig).width;
    if w == 0 {
        return None;
    }
    match *lv {
        LValue::Whole { .. } => Some((sig, 0, w)),
        LValue::Slice { lo, width, .. } => {
            let hi = lo.saturating_add(width).min(w);
            (lo < hi).then_some((sig, lo, hi))
        }
    }
}

pub(crate) fn collect_stmt_comb_io(
    stmts: &[Stmt],
    flat: &FlatDesign,
    writes: &mut Vec<(FlatSigId, u32, u32)>,
    reads: &mut Vec<(FlatSigId, u32, u32)>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                if let Some(iv) = lvalue_interval(lhs, flat) {
                    writes.push(iv);
                }
                collect_expr_intervals(rhs, flat, reads);
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_expr_intervals(cond, flat, reads);
                collect_stmt_comb_io(then_stmts, flat, writes, reads);
                collect_stmt_comb_io(else_stmts, flat, writes, reads);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                collect_expr_intervals(scrutinee, flat, reads);
                for it in items {
                    collect_stmt_comb_io(&it.stmts, flat, writes, reads);
                }
                collect_stmt_comb_io(default, flat, writes, reads);
            }
        }
    }
}

pub(crate) fn collect_expr_intervals(expr: &Expr, flat: &FlatDesign, out: &mut Vec<(FlatSigId, u32, u32)>) {
    let mut stack: Vec<(&Expr, Option<(u32, u32)>)> = vec![(expr, None)];
    while let Some((cur_expr, slice_opt)) = stack.pop() {
        if let Some((lo, hi)) = slice_opt {
            let mut cur = cur_expr;
            let mut eff_lo = lo;
            let mut eff_hi = hi;
            while let Expr::Slice {
                operand: inner,
                lo: inner_lo,
                ..
            } = cur
            {
                eff_lo = eff_lo.saturating_add(*inner_lo);
                eff_hi = eff_hi.saturating_add(*inner_lo);
                cur = inner.as_ref();
            }
            if eff_lo > eff_hi {
                continue;
            }
            let eff_hi_excl = eff_hi.saturating_add(1);
            match cur {
                Expr::Signal { id, .. } => {
                    let sig = FlatSigId(id.0);
                    let w = flat.signal(sig).width;
                    let hi_excl = eff_hi_excl.min(w);
                    if eff_lo < hi_excl {
                        out.push((sig, eff_lo, hi_excl));
                    }
                }
                _ => stack.push((cur, None)),
            }
            continue;
        }
        match cur_expr {
            Expr::Const(_) => {}
            Expr::Signal { id, width } => {
                let sig = FlatSigId(id.0);
                let w = (*width).min(flat.signal(sig).width);
                if w > 0 {
                    out.push((sig, 0, w));
                }
            }
            Expr::Slice { operand, hi, lo } => stack.push((operand, Some((*lo, *hi)))),
            Expr::Unary { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push((operand, None)),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push((rhs, None));
                stack.push((lhs, None));
            }
            Expr::Concat { parts, .. } => {
                for p in parts.iter().rev() {
                    stack.push((p, None));
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                stack.push((else_val, None));
                stack.push((then_val, None));
                stack.push((cond, None));
            }
            Expr::Select {
                index, elements, ..
            } => {
                for el in elements.iter().rev() {
                    stack.push((el, None));
                }
                stack.push((index, None));
            }
        }
    }
}

pub(crate) fn visit_stmt_sig_io(
    stmts: &[Stmt],
    on_write: &mut impl FnMut(FlatSigId),
    on_read: &mut impl FnMut(FlatSigId),
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                on_write(FlatSigId(lhs.signal().0));
                visit_expr_sigs(rhs, &mut *on_read);
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                visit_expr_sigs(cond, &mut *on_read);
                visit_stmt_sig_io(then_stmts, on_write, on_read);
                visit_stmt_sig_io(else_stmts, on_write, on_read);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                visit_expr_sigs(scrutinee, &mut *on_read);
                for it in items {
                    visit_stmt_sig_io(&it.stmts, on_write, on_read);
                }
                visit_stmt_sig_io(default, on_write, on_read);
            }
        }
    }
}

pub fn collect_stmt_sig_io(
    stmts: &[Stmt],
    writes: &mut HashSet<FlatSigId>,
    reads: &mut HashSet<FlatSigId>,
) {
    visit_stmt_sig_io(
        stmts,
        &mut |w| {
            writes.insert(w);
        },
        &mut |r| {
            reads.insert(r);
        },
    );
}

pub(crate) fn visit_expr_sigs(expr: &Expr, mut f: impl FnMut(FlatSigId)) {
    let mut stack = Vec::with_capacity(8);
    stack.push(expr);
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => f(FlatSigId(id.0)),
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

pub fn collect_expr_sigs(expr: &Expr, out: &mut HashSet<FlatSigId>) {
    visit_expr_sigs(expr, |s| {
        out.insert(s);
    });
}

/// Abstract bit-vector value used by the conservative partial-constant analysis that checks
/// `Option(T)` / tagged-union invalid-token short-circuiting across a [`PipelineIsland`].
#[derive(Debug, Clone)]
enum AbsVal {
    /// Every bit is known to equal this exact 2-state constant.
    Const(BitConst),
    /// Only the low `tag_width` bits `[tag_width - 1 : 0]` are known to equal `tag_val`;
    /// upper payload bits are arbitrary/unknown.
    KnownLowTag { tag_width: u32, tag_val: u64 },
    /// Value is unknown.
    Unknown,
}

/// Conservatively checks via partial-constant abstract interpretation whether a payload-less
/// union variant (such as `Option::Invalid` = 0, or a non-zero payload-less variant) on an
/// input forces every output register of the pipeline island to a compile-time constant
/// independent of all payload bits and other inputs.
fn prove_invalid_guard(
    input_signals: &[FlatSigId],
    output_regs: &[FlatSigId],
    stages: &[PipelineStage],
    flat: &FlatDesign,
) -> Option<InvalidGuard> {
    if output_regs.is_empty() {
        return None;
    }

    for (input_idx, &in_sig) in input_signals.iter().enumerate() {
        let HwType::Union {
            tag_width,
            variants,
            ..
        } = &flat.signal(in_sig).hw_type
        else {
            continue;
        };
        if *tag_width == 0 || *tag_width > 8 {
            continue;
        }
        // Look for a payload-less variant (preferring tag 0 / `Invalid` for `Option(T)`).
        let mut candidates: Vec<u64> = variants
            .iter()
            .filter(|v| v.payload.is_none())
            .map(|v| v.tag)
            .collect();
        candidates.sort_unstable();

        for invalid_tag in candidates {
            let mut env: HashMap<FlatSigId, AbsVal> = HashMap::new();
            env.insert(
                in_sig,
                AbsVal::KnownLowTag {
                    tag_width: *tag_width,
                    tag_val: invalid_tag,
                },
            );

            for stage in stages {
                // Evaluate this stage's combinational nodes into `env`.
                for &cnode in &stage.comb_nodes {
                    match cnode {
                        CombNode::MemoryRead { .. } => return None,
                        CombNode::Assign(ai) => {
                            let a = &flat.assigns[ai];
                            let val = abs_eval_expr(&a.rhs, &env);
                            abs_write_lvalue(&a.lhs, val, &mut env, flat);
                        }
                        CombNode::CombBlock(bi) => {
                            let cb = &flat.comb_blocks[bi];
                            let mut next = env.clone();
                            abs_exec_stmts(&cb.stmts, &env, &mut next, flat);
                            env = next;
                        }
                    }
                }
                // Evaluate this stage's seq_stmts into a fresh stage-output map, then merge.
                let mut stage_out: HashMap<FlatSigId, AbsVal> = HashMap::new();
                for &r in &stage.regs {
                    stage_out.insert(r, AbsVal::Unknown);
                }
                abs_exec_stmts(&stage.seq_stmts, &env, &mut stage_out, flat);
                for (r, v) in stage_out {
                    env.insert(r, v);
                }
            }

            // Check whether every output register is proved to be an exact constant!
            let mut output_consts = Vec::with_capacity(output_regs.len());
            let mut all_const = true;
            for &oreg in output_regs {
                match env.get(&oreg) {
                    Some(AbsVal::Const(c)) => output_consts.push(c.clone()),
                    _ => {
                        all_const = false;
                        break;
                    }
                }
            }
            if all_const {
                return Some(InvalidGuard {
                    input_idx,
                    input_sig: in_sig,
                    tag_width: *tag_width,
                    invalid_tag,
                    output_consts,
                });
            }
        }
    }
    None
}

fn abs_exec_assign(
    lhs: &LValue,
    rhs: &Expr,
    read_env: &HashMap<FlatSigId, AbsVal>,
    write_env: &mut HashMap<FlatSigId, AbsVal>,
    flat: &FlatDesign,
) {
    let val = abs_eval_expr(rhs, read_env);
    abs_write_lvalue(lhs, val, write_env, flat);
}

fn abs_write_lvalue(
    lhs: &LValue,
    val: AbsVal,
    write_env: &mut HashMap<FlatSigId, AbsVal>,
    flat: &FlatDesign,
) {
    let sig = FlatSigId(lhs.signal().0);
    let dst_w = flat.signal(sig).width;
    match *lhs {
        LValue::Whole { .. } => {
            write_env.insert(sig, val);
        }
        LValue::Slice { lo, width, .. } => {
            if lo == 0 && width == dst_w {
                write_env.insert(sig, val);
            } else if let (Some(AbsVal::Const(old)), AbsVal::Const(rhs_c)) =
                (write_env.get(&sig), &val)
            {
                let spliced = splice_bit_const(old, lo, width, rhs_c);
                write_env.insert(sig, AbsVal::Const(spliced));
            } else if lo == 0
                && width <= 8
                && let AbsVal::Const(rhs_c) = &val
                && let Some(tag_val) = rhs_c.as_u64()
            {
                write_env.insert(
                    sig,
                    AbsVal::KnownLowTag {
                        tag_width: width,
                        tag_val,
                    },
                );
            } else {
                write_env.insert(sig, AbsVal::Unknown);
            }
        }
    }
}

fn abs_exec_stmts(
    stmts: &[Stmt],
    read_env: &HashMap<FlatSigId, AbsVal>,
    write_env: &mut HashMap<FlatSigId, AbsVal>,
    flat: &FlatDesign,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => abs_exec_assign(lhs, rhs, read_env, write_env, flat),
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => match abs_eval_expr(cond, read_env) {
                AbsVal::Const(c) => {
                    let is_true = c.bits.bytes().any(|b| b == b'1');
                    if is_true {
                        abs_exec_stmts(then_stmts, read_env, write_env, flat);
                    } else {
                        abs_exec_stmts(else_stmts, read_env, write_env, flat);
                    }
                }
                _ => {
                    let mut ws = HashSet::new();
                    let mut dummy = HashSet::new();
                    collect_stmt_sig_io(then_stmts, &mut ws, &mut dummy);
                    collect_stmt_sig_io(else_stmts, &mut ws, &mut dummy);
                    for s in ws {
                        write_env.insert(s, AbsVal::Unknown);
                    }
                }
            },
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => match abs_eval_expr(scrutinee, read_env) {
                AbsVal::Const(c) => {
                    if let Some(matched) =
                        items.iter().find(|it| it.patterns.iter().any(|p| p == &c))
                    {
                        abs_exec_stmts(&matched.stmts, read_env, write_env, flat);
                    } else {
                        abs_exec_stmts(default, read_env, write_env, flat);
                    }
                }
                _ => {
                    let mut ws = HashSet::new();
                    let mut dummy = HashSet::new();
                    for it in items {
                        collect_stmt_sig_io(&it.stmts, &mut ws, &mut dummy);
                    }
                    collect_stmt_sig_io(default, &mut ws, &mut dummy);
                    for s in ws {
                        write_env.insert(s, AbsVal::Unknown);
                    }
                }
            },
        }
    }
}

fn abs_eval_expr(expr: &Expr, env: &HashMap<FlatSigId, AbsVal>) -> AbsVal {
    let mut cur = expr;
    loop {
        match cur {
            Expr::Const(c) => return AbsVal::Const(c.clone()),
            Expr::Signal { id, .. } => {
                return env
                    .get(&FlatSigId(id.0))
                    .cloned()
                    .unwrap_or(AbsVal::Unknown);
            }
            Expr::Slice { operand, hi, lo } => match abs_eval_expr(operand, env) {
                AbsVal::Const(c) => {
                    let sw = hi.saturating_sub(*lo).saturating_add(1);
                    let len = c.bits.len();
                    let mut bits = String::with_capacity(sw as usize);
                    for bit_idx in (*lo..=*hi).rev() {
                        let ch = if (bit_idx as usize) < len {
                            c.bits.as_bytes()[len - 1 - (bit_idx as usize)] as char
                        } else {
                            '0'
                        };
                        bits.push(ch);
                    }
                    return AbsVal::Const(BitConst { width: sw, bits });
                }
                AbsVal::KnownLowTag { tag_width, tag_val } if *hi < tag_width => {
                    let sw = hi - lo + 1;
                    let v = (tag_val >> *lo) & ((1u64 << sw) - 1);
                    return AbsVal::Const(BitConst::from_u64(v, sw));
                }
                _ => return AbsVal::Unknown,
            },
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => match abs_eval_expr(cond, env) {
                AbsVal::Const(c) => {
                    cur = if c.bits.bytes().any(|b| b == b'1') {
                        then_val
                    } else {
                        else_val
                    };
                }
                _ => return AbsVal::Unknown,
            },
            Expr::Concat { parts, width } => {
                let mut const_parts = Vec::with_capacity(parts.len());
                let mut all_const = true;
                for p in parts {
                    match abs_eval_expr(p, env) {
                        AbsVal::Const(c) => const_parts.push(Expr::Const(c)),
                        _ => {
                            all_const = false;
                            break;
                        }
                    }
                }
                return if all_const {
                    fold_const_expr(&Expr::Concat {
                        parts: const_parts,
                        width: *width,
                    })
                    .map_or(AbsVal::Unknown, AbsVal::Const)
                } else if let Some(last) = parts.last()
                    && let AbsVal::Const(c) = abs_eval_expr(last, env)
                    && c.width <= 8
                    && let Some(tag_val) = c.as_u64()
                {
                    AbsVal::KnownLowTag {
                        tag_width: c.width,
                        tag_val,
                    }
                } else {
                    AbsVal::Unknown
                };
            }
            Expr::Unary { op, operand, width } => {
                return match abs_eval_expr(operand, env) {
                    AbsVal::Const(c) => fold_const_expr(&Expr::Unary {
                        op: *op,
                        operand: Box::new(Expr::Const(c)),
                        width: *width,
                    })
                    .map_or(AbsVal::Unknown, AbsVal::Const),
                    _ => AbsVal::Unknown,
                };
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                return match (abs_eval_expr(lhs, env), abs_eval_expr(rhs, env)) {
                    (AbsVal::Const(a), AbsVal::Const(b)) => fold_const_expr(&Expr::Binary {
                        op: *op,
                        lhs: Box::new(Expr::Const(a)),
                        rhs: Box::new(Expr::Const(b)),
                        width: *width,
                    })
                    .map_or(AbsVal::Unknown, AbsVal::Const),
                    _ => AbsVal::Unknown,
                };
            }
            Expr::ZeroExtend { operand, width } => {
                return match abs_eval_expr(operand, env) {
                    AbsVal::Const(c) => fold_const_expr(&Expr::ZeroExtend {
                        operand: Box::new(Expr::Const(c)),
                        width: *width,
                    })
                    .map_or(AbsVal::Unknown, AbsVal::Const),
                    _ => AbsVal::Unknown,
                };
            }
            Expr::SignExtend { operand, width } => {
                return match abs_eval_expr(operand, env) {
                    AbsVal::Const(c) => fold_const_expr(&Expr::SignExtend {
                        operand: Box::new(Expr::Const(c)),
                        width: *width,
                    })
                    .map_or(AbsVal::Unknown, AbsVal::Const),
                    _ => AbsVal::Unknown,
                };
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                return match abs_eval_expr(operand, env) {
                    AbsVal::Const(c) => fold_const_expr(&Expr::Repeat {
                        operand: Box::new(Expr::Const(c)),
                        count: *count,
                        width: *width,
                    })
                    .map_or(AbsVal::Unknown, AbsVal::Const),
                    _ => AbsVal::Unknown,
                };
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => match abs_eval_expr(index, env) {
                AbsVal::Const(idx_c) => {
                    let Some(i) = idx_c.as_u64().map(|v| v as usize) else {
                        return AbsVal::Unknown;
                    };
                    if let Some(el) = elements.get(i) {
                        cur = el;
                    } else if *default_zero {
                        return AbsVal::Const(BitConst::zero(*width));
                    } else if let Some(last) = elements.last() {
                        cur = last;
                    } else {
                        return AbsVal::Const(BitConst::zero(*width));
                    }
                }
                _ => return AbsVal::Unknown,
            },
        }
    }
}

fn splice_bit_const(old: &BitConst, lo: u32, width: u32, rhs: &BitConst) -> BitConst {
    let mut chars: Vec<char> = old.bits.chars().collect();
    let total = chars.len();
    let rchars: Vec<char> = rhs.bits.chars().collect();
    let rlen = rchars.len();
    for i in 0..width {
        let dst_bit = (lo + i) as usize;
        if dst_bit < total {
            let ch = if (i as usize) < rlen {
                rchars[rlen - 1 - (i as usize)]
            } else {
                '0'
            };
            chars[total - 1 - dst_bit] = ch;
        }
    }
    BitConst {
        width: old.width,
        bits: chars.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flatten::{FlatScope, FlatSignal};
    use neo_ir::{CaseItem, SignalId};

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

    fn bit_slice(id: u32, width: u32, bit: u32) -> Expr {
        Expr::Slice {
            operand: Box::new(sig_expr(id, width)),
            hi: bit,
            lo: bit,
        }
    }

    #[test]
    fn collect_seq_shadow_needs_if_empty_else_and_sibling_exclusivity() {
        let c1 = FlatSigId(0);
        let c2 = FlatSigId(1);
        let x = FlatSigId(2);
        let r = FlatSigId(3);
        let y = FlatSigId(4);
        let flat = make_flat(vec![
            make_sig(0, "c1", SignalKind::PortInput, 1),
            make_sig(1, "c2", SignalKind::PortInput, 1),
            make_sig(2, "x", SignalKind::PortInput, 1),
            make_sig(3, "r", SignalKind::Reg, 2),
            make_sig(4, "y", SignalKind::Reg, 1),
        ]);
        let stateful = HashSet::from([r, y]);

        // (a) Sequential `if (c1) { r[0] = x; }` (empty else) followed by `if (c2) { y = r[0]; }` -> shadowed.
        let stmts_a = vec![
            Stmt::If {
                cond: sig_expr(c1.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(r.0),
                        lo: 0,
                        width: 1,
                    },
                    rhs: sig_expr(x.0, 1),
                }],
                else_stmts: vec![],
            },
            Stmt::If {
                cond: sig_expr(c2.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(y.0),
                    },
                    rhs: bit_slice(r.0, 2, 0),
                }],
                else_stmts: vec![],
            },
        ];
        let mut written = HashMap::new();
        let mut shadowed = HashSet::new();
        collect_seq_shadow_needs(&stmts_a, &mut written, &mut shadowed, &flat, &stateful);
        assert!(shadowed.contains(&r));

        // (b) Mutually exclusive `if (c1) { r[0] = x; } else { y = r[0]; }` -> NOT shadowed.
        let stmts_b = vec![Stmt::If {
            cond: sig_expr(c1.0, 1),
            then_stmts: vec![Stmt::Assign {
                lhs: LValue::Slice {
                    signal: SignalId(r.0),
                    lo: 0,
                    width: 1,
                },
                rhs: sig_expr(x.0, 1),
            }],
            else_stmts: vec![Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(y.0),
                },
                rhs: bit_slice(r.0, 2, 0),
            }],
        }];
        let mut written_b = HashMap::new();
        let mut shadowed_b = HashSet::new();
        collect_seq_shadow_needs(&stmts_b, &mut written_b, &mut shadowed_b, &flat, &stateful);
        assert!(!shadowed_b.contains(&r));

        // (c) `if (c1) {} else { r[0] = x; }` followed by `y = r[0]` -> shadowed.
        let stmts_c = vec![
            Stmt::If {
                cond: sig_expr(c1.0, 1),
                then_stmts: vec![],
                else_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(r.0),
                        lo: 0,
                        width: 1,
                    },
                    rhs: sig_expr(x.0, 1),
                }],
            },
            Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(y.0),
                },
                rhs: bit_slice(r.0, 2, 0),
            },
        ];
        let mut written_c = HashMap::new();
        let mut shadowed_c = HashSet::new();
        collect_seq_shadow_needs(&stmts_c, &mut written_c, &mut shadowed_c, &flat, &stateful);
        assert!(shadowed_c.contains(&r));

        // (d) Disjoint bit slices (`r[0]` written, `r[1]` read) -> NOT shadowed.
        let stmts_d = vec![
            Stmt::If {
                cond: sig_expr(c1.0, 1),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(r.0),
                        lo: 0,
                        width: 1,
                    },
                    rhs: sig_expr(x.0, 1),
                }],
                else_stmts: vec![],
            },
            Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(y.0),
                },
                rhs: bit_slice(r.0, 2, 1),
            },
        ];
        let mut written_d = HashMap::new();
        let mut shadowed_d = HashSet::new();
        collect_seq_shadow_needs(&stmts_d, &mut written_d, &mut shadowed_d, &flat, &stateful);
        assert!(!shadowed_d.contains(&r));
    }

    #[test]
    fn collect_seq_shadow_needs_case_empty_and_multi_arms() {
        let sel = FlatSigId(0);
        let x = FlatSigId(1);
        let r = FlatSigId(2);
        let y = FlatSigId(3);
        let flat = make_flat(vec![
            make_sig(0, "sel", SignalKind::PortInput, 2),
            make_sig(1, "x", SignalKind::PortInput, 1),
            make_sig(2, "r", SignalKind::Reg, 2),
            make_sig(3, "y", SignalKind::Reg, 1),
        ]);
        let stateful = HashSet::from([r, y]);

        // Case with empty arm, exclusive writing arm and reading arm -> no shadow between arms.
        let case_exclusive = vec![Stmt::Case {
            scrutinee: sig_expr(sel.0, 2),
            unique: true,
            items: vec![
                CaseItem {
                    patterns: vec![BitConst::from_u64(0, 2)],
                    stmts: vec![],
                },
                CaseItem {
                    patterns: vec![BitConst::from_u64(1, 2)],
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(r.0),
                            lo: 0,
                            width: 1,
                        },
                        rhs: sig_expr(x.0, 1),
                    }],
                },
                CaseItem {
                    patterns: vec![BitConst::from_u64(2, 2)],
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: SignalId(y.0),
                        },
                        rhs: bit_slice(r.0, 2, 0),
                    }],
                },
            ],
            default: vec![],
        }];
        let mut written = HashMap::new();
        let mut shadowed = HashSet::new();
        collect_seq_shadow_needs(&case_exclusive, &mut written, &mut shadowed, &flat, &stateful);
        assert!(!shadowed.contains(&r));

        // Subsequent reader after Case where ONLY `default` wrote `r[1]` -> shadowed.
        let case_default_then_read = vec![
            Stmt::Case {
                scrutinee: sig_expr(sel.0, 2),
                unique: true,
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2)],
                        stmts: vec![],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(1, 2)],
                        stmts: vec![],
                    },
                ],
                default: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(r.0),
                        lo: 1,
                        width: 1,
                    },
                    rhs: sig_expr(x.0, 1),
                }],
            },
            Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(y.0),
                },
                rhs: bit_slice(r.0, 2, 1),
            },
        ];
        let mut written_def = HashMap::new();
        let mut shadowed_def = HashSet::new();
        collect_seq_shadow_needs(
            &case_default_then_read,
            &mut written_def,
            &mut shadowed_def,
            &flat,
            &stateful,
        );
        assert!(shadowed_def.contains(&r));
    }
}
