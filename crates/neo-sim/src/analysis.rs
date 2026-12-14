//! Dependency, clock-domain, and `SingleCycle` pipeline-island analysis for `neo-sim`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use neo_ir::{ClockEdge, Expr, LValue, PortDir, SignalKind, Stmt};

use crate::SimError;
use crate::flatten::{ClockId, FlatDesign, FlatSigId, FlatTiming};

/// A combinational evaluation unit in the flattened design.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CombNode {
    Assign(usize),
    CombBlock(usize),
}

/// Reset behavior of a fused `SingleCycle` pipeline island.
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

/// A formally verified, pure feed-forward `SingleCycle` pipeline island eligible for
/// stage fusion (temporal collapse) and time-parallel SIMD batching.
#[derive(Debug, Clone)]
pub struct PipelineIsland {
    pub id: usize,
    pub clock: ClockId,
    pub trigger: u32,
    pub start_offset: i64,
    pub end_offset: i64,
    /// Number of register stages (`end_offset - start_offset + 1 >= 2`).
    pub depth: usize,
    pub reset_policy: IslandResetPolicy,
    /// Stages ordered from `start_offset` (index 0) to `end_offset` (index `depth - 1`).
    pub stages: Vec<PipelineStage>,
    /// External signals (top-level inputs or external regs) read by stage 0's cone.
    pub input_signals: Vec<FlatSigId>,
    /// Registers at `end_offset` whose values form the island's output boundary.
    pub output_regs: Vec<FlatSigId>,
    /// All internal registers (`start_offset .. end_offset`) eliminated from model state by fusion.
    pub internal_regs: Vec<FlatSigId>,
    /// All combinational nodes exclusively owned by internal stages (no external consumers).
    pub owned_comb_nodes: HashSet<CombNode>,
}

/// Execution strategy for a clock domain's `step_batch_<clk>` kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchStrategy {
    /// Single pure open-loop fused pipeline of depth `depth`, zero stateful regs on this clock,
    /// with all island inputs coming from top-level input ports and a clean set of domain outputs:
    /// enables a pure vectorizable map loop `out[i + L - 1] = eval_pipe(in[i])`.
    OpenLoopVectorized { island_id: usize, depth: usize },
    /// One fused pipeline of depth `depth` coupled with stateful `Dynamic` registers:
    /// enables a `depth`-lane super-step (run stateful FSM `depth` cycles, then SIMD-eval pipeline).
    ClosedLoopSuperStep { island_id: usize, depth: usize },
    /// Standard tight batched loop (hoisted reset, zero convergence overhead).
    StandardLoop,
}

/// Analysis result for a single top-level clock domain.
#[derive(Debug, Clone)]
pub struct ClockDomainAnalysis {
    pub clock: ClockId,
    /// Fused pure feed-forward `SingleCycle` pipeline islands on this clock.
    pub fused_islands: Vec<PipelineIsland>,
    /// Remaining non-fused registers on this clock (stateful `Dynamic`, single-stage, or unfused).
    pub stateful_regs: Vec<FlatSigId>,
    /// Resettable subset of `stateful_regs` with their reset statements.
    pub stateful_reset_stmts: Vec<Stmt>,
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

/// Complete analyzed representation driving C++20 code generation.
#[derive(Debug, Clone)]
pub struct AnalyzedDesign {
    /// Global topological order of all combinational nodes in the design.
    pub comb_topo: Vec<CombNode>,
    /// Combinational nodes needed to compute top-level outputs (excluding fused-internal nodes).
    pub output_comb_nodes: Vec<CombNode>,
    /// Per-clock-domain analysis (aligned with `FlatDesign.clocks`).
    pub domains: Vec<ClockDomainAnalysis>,
    /// Set of all registers eliminated from model state by pipeline stage fusion.
    pub eliminated_regs: HashSet<FlatSigId>,
    /// Set of all registers that are outputs of a fused pipeline island (read from ring buffer).
    pub ring_output_regs: HashMap<FlatSigId, (usize, usize)>, // sig -> (island_id, slot_idx)
}

/// Analyzes `flat` into clock domains, combinational schedules, and fusable `SingleCycle` islands.
pub fn analyze_design(flat: &FlatDesign, enable_fusion: bool) -> Result<AnalyzedDesign, SimError> {
    // 1. Build bit-accurate combinational dependency graph and topological order.
    let num_assigns = flat.assigns.len();
    let num_nodes = num_assigns + flat.comb_blocks.len();
    let all_nodes: Vec<CombNode> = (0..num_assigns)
        .map(CombNode::Assign)
        .chain((0..flat.comb_blocks.len()).map(CombNode::CombBlock))
        .collect();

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

    // Helper: backward combinational cone from a seed set of signals.
    // Returns `(comb_node_indices_in_topo_order, leaf_regs_and_inputs)`.
    let backward_cone = |seeds: &HashSet<FlatSigId>| -> (Vec<usize>, HashSet<FlatSigId>) {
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
            if kind == SignalKind::Reg || kind == SignalKind::PortInput {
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

    // Collect per-seq-block write sets and read sets.
    let mut seq_writes: Vec<HashSet<FlatSigId>> = Vec::with_capacity(flat.seq_blocks.len());
    let mut seq_reads: Vec<HashSet<FlatSigId>> = Vec::with_capacity(flat.seq_blocks.len());
    for sb in &flat.seq_blocks {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        collect_stmt_sig_io(&sb.stmts, &mut ws, &mut rs);
        if let Some(ref rst) = sb.reset {
            collect_stmt_sig_io(&rst.stmts, &mut ws, &mut rs);
        }
        seq_writes.push(ws);
        seq_reads.push(rs);
    }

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
                for r in &rws {
                    let filtered = filter_stmts_for_regs(&rst.stmts, &HashSet::from([*r]));
                    if !filtered.is_empty() {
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

        // 2a. Identify pure feed-forward SingleCycle candidate registers on this clock.
        // Group by (trigger -> offset -> Vec<FlatSigId>).
        let mut candidates: BTreeMap<u32, BTreeMap<i64, Vec<FlatSigId>>> = BTreeMap::new();
        let mut reg_full_const_reset: HashMap<FlatSigId, bool> = HashMap::new();

        for &r in &regs_on_clk {
            let sig = flat.signal(r);
            let Some(FlatTiming::SingleCycle {
                trigger,
                offset,
                clock,
            }) = sig.timing
            else {
                continue;
            };
            if clock != clk_id {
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
            // Must be unconditionally overwritten on every path covering all bits [0..width).
            if !is_unconditionally_assigned(&sb.stmts, r, sig.width) {
                continue;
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
            candidates
                .entry(trigger)
                .or_default()
                .entry(offset)
                .or_default()
                .push(r);
        }

        // 2b. Extract maximal valid PipelineIslands when fusion is enabled.
        let mut fused_islands: Vec<PipelineIsland> = Vec::new();
        let mut fused_reg_set: HashSet<FlatSigId> = HashSet::new();

        if enable_fusion {
            for (trigger, by_offset) in &candidates {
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
                        let regs: HashSet<FlatSigId> =
                            by_offset[&off].iter().copied().collect();
                        let mut stmts_all = Vec::new();
                        let mut direct_reads = HashSet::new();
                        for &r in &by_offset[&off] {
                            let sbi = reg_seq_blocks[&r][0];
                            let filtered =
                                filter_stmts_for_regs(&flat.seq_blocks[sbi].stmts, &HashSet::from([r]));
                            let mut dummy_w = HashSet::new();
                            collect_stmt_sig_io(&filtered, &mut dummy_w, &mut direct_reads);
                            stmts_all.extend(filtered);
                        }
                        // Walk backward from direct_reads through combinational wires.
                        let (c_nodes, leaves) = backward_cone(&direct_reads);
                        stage_comb.insert(off, c_nodes);
                        stage_leaves.insert(off, leaves);
                        stage_seq.insert(off, stmts_all);
                        let _ = regs;
                    }

                    // Determine valid stage transitions: `off - 1 -> off` is fusable if:
                    // 1. Every leaf read by stage `off` is a candidate reg at `off - 1`
                    //    (no mid-pipeline external inputs or cross-stage skip edges!).
                    // 2. No reg at `off - 1` is read outside stage `off` (no external taps,
                    //    no top-level output reads, no skip edges to off + 1 or other domains!).
                    // 3. Reset policies match (both no-reset, or both full-const-reset) if
                    //    this clock has an active reset signal.
                    let clk_has_reset = clk.reset_active_high_signal.is_some();

                    let mut cut_after: HashSet<i64> = HashSet::new();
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

                        // Condition 3: reset policy compatibility when clock has reset.
                        if clk_has_reset {
                            let prev_rst = by_offset[&(off - 1)]
                                .iter()
                                .all(|r| reg_full_const_reset[r]);
                            let prev_norst = by_offset[&(off - 1)]
                                .iter()
                                .all(|r| !reg_full_const_reset[r]);
                            let cur_rst =
                                by_offset[&off].iter().all(|r| reg_full_const_reset[r]);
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
                        if has_external_consumer(
                            &prev_regs,
                            &stage_off_comb,
                            &stage_off_regs,
                            flat,
                            &all_nodes,
                            &node_writes,
                            &comb_readers_by_sig,
                            &top_output_sigs,
                            &seq_writes,
                            &seq_reads,
                        ) {
                            cut_after.insert(off - 1);
                            continue;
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

                            // Check consistent reset policy across the whole sub-run.
                            let all_const_rst = all_island_regs
                                .iter()
                                .all(|r| reg_full_const_reset[r]);
                            let all_no_rst = all_island_regs
                                .iter()
                                .all(|r| !reg_full_const_reset[r]);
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
                                && let Some(reset_policy) = reset_policy
                            {
                                let island_id = next_island_id;
                                next_island_id += 1;

                                let mut stages = Vec::with_capacity(depth);
                                let mut internal_regs = Vec::new();
                                let mut owned_comb_nodes = HashSet::new();
                                for o in sub_start..=sub_end {
                                    let regs = by_offset[&o].clone();
                                    let comb_nodes: Vec<CombNode> = stage_comb[&o]
                                        .iter()
                                        .map(|&i| all_nodes[i])
                                        .collect();
                                    if o > sub_start {
                                        owned_comb_nodes.extend(comb_nodes.iter().copied());
                                    }
                                    if o < sub_end {
                                        internal_regs.extend(regs.iter().copied());
                                    }
                                    let reset_stmts = if reset_policy == IslandResetPolicy::AllConstReset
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

                                // Check whether stage 0's comb nodes are also exclusively used by stage 0.
                                // (Stage 0 reads external signals, so its comb nodes might be shared
                                // with external outputs/FSMs; we leave them in pre_seq_comb_nodes
                                // unless exclusively used, and re-evaluate inside eval_pipe safely
                                // using local temporaries!)

                                let mut input_signals: Vec<FlatSigId> =
                                    stage_leaves[&sub_start].iter().copied().collect();
                                input_signals.sort();

                                let output_regs = by_offset[&sub_end].clone();
                                for (slot, &oreg) in output_regs.iter().enumerate() {
                                    all_ring_output_regs.insert(oreg, (island_id, slot));
                                }
                                all_eliminated_regs.extend(internal_regs.iter().copied());
                                all_owned_comb_nodes.extend(owned_comb_nodes.iter().copied());
                                fused_reg_set.extend(all_island_regs);

                                fused_islands.push(PipelineIsland {
                                    id: island_id,
                                    clock: clk_id,
                                    trigger: *trigger,
                                    start_offset: sub_start,
                                    end_offset: sub_end,
                                    depth,
                                    reset_policy,
                                    stages,
                                    input_signals,
                                    output_regs,
                                    internal_regs,
                                    owned_comb_nodes,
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
                if !filtered_rst.is_empty() {
                    let mut rws = HashSet::new();
                    let mut dummy = HashSet::new();
                    collect_stmt_sig_io(&filtered_rst, &mut rws, &mut dummy);
                    stateful_reset_regs.extend(rws);
                    stateful_reset_stmts.extend(filtered_rst);
                }
                stateful_reset_seq_stmts.extend(filtered_seq);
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
        let mut dummy_w = HashSet::new();
        collect_stmt_sig_io(&stateful_reset_seq_stmts, &mut dummy_w, &mut seq_read_seeds);
        collect_stmt_sig_io(&stateful_unreset_seq_stmts, &mut dummy_w, &mut seq_read_seeds);
        for island in &fused_islands {
            for &cnode in &island.stages[0].comb_nodes {
                let idx = match cnode {
                    CombNode::Assign(i) => i,
                    CombNode::CombBlock(i) => num_assigns + i,
                };
                for &(rsig, _, _) in &node_reads[idx] {
                    seq_read_seeds.insert(rsig);
                }
            }
            collect_stmt_sig_io(&island.stages[0].seq_stmts, &mut dummy_w, &mut seq_read_seeds);
        }
        let (pre_seq_indices, _) = backward_cone(&seq_read_seeds);
        let pre_seq_comb_nodes: Vec<CombNode> = pre_seq_indices
            .into_iter()
            .map(|i| all_nodes[i])
            .filter(|n| !all_owned_comb_nodes.contains(n))
            .collect();

        // Compute which stateful regs need NBA shadow copies (any stateful reg that is read
        // anywhere in the stateful seq blocks or their pre-seq combinational cone).
        let mut stateful_read_regs: HashSet<FlatSigId> = HashSet::new();
        for &s in &seq_read_seeds {
            if stateful_set.contains(&s) {
                stateful_read_regs.insert(s);
            }
        }
        for &n in &pre_seq_comb_nodes {
            let idx = match n {
                CombNode::Assign(i) => i,
                CombNode::CombBlock(i) => num_assigns + i,
            };
            for &(rsig, _, _) in &node_reads[idx] {
                if stateful_set.contains(&rsig) {
                    stateful_read_regs.insert(rsig);
                }
            }
        }
        let mut needs_shadow_regs: Vec<FlatSigId> = stateful_regs
            .iter()
            .copied()
            .filter(|r| stateful_read_regs.contains(r))
            .collect();
        needs_shadow_regs.sort();

        // Compute domain-specific outputs (ports whose backward cone reads only this domain's island).
        let mut domain_output_ports = Vec::new();
        let mut domain_output_comb_nodes = Vec::new();
        let batch_strategy = if fused_islands.len() == 1 {
            let isl = &fused_islands[0];
            let all_inputs_are_ports = isl
                .input_signals
                .iter()
                .all(|&s| flat.signal(s).kind == SignalKind::PortInput);
            let out_reg_set: HashSet<FlatSigId> = isl.output_regs.iter().copied().collect();

            if stateful_regs.is_empty() && all_inputs_are_ports && isl.depth >= 2 {
                // Find all top-level output ports driven exclusively by this island's output_regs.
                let mut dom_out_seeds = HashSet::new();
                for p in &flat.ports {
                    if p.dir == PortDir::Output && p.width > 0 {
                        let (_, leaves) = backward_cone(&HashSet::from([p.signal]));
                        if !leaves.is_empty() && leaves.iter().all(|l| out_reg_set.contains(l)) {
                            domain_output_ports.push(p.signal);
                            dom_out_seeds.insert(p.signal);
                        }
                    }
                }
                if !domain_output_ports.is_empty() {
                    let (dom_comb_idx, _) = backward_cone(&dom_out_seeds);
                    domain_output_comb_nodes = dom_comb_idx
                        .into_iter()
                        .map(|i| all_nodes[i])
                        .filter(|n| !all_owned_comb_nodes.contains(n))
                        .collect();
                    BatchStrategy::OpenLoopVectorized {
                        island_id: isl.id,
                        depth: isl.depth,
                    }
                } else {
                    BatchStrategy::StandardLoop
                }
            } else if !stateful_regs.is_empty() && flat.clocks.len() == 1 && isl.depth >= 2 {
                // Closed-loop hybrid: stateful FSM + pure SingleCycle pipeline of depth L >= 2!
                // Because all internal regs of `isl` have zero external consumers, the
                // minimum feedback tap latency through `isl` is strictly `isl.depth`!
                BatchStrategy::ClosedLoopSuperStep {
                    island_id: isl.id,
                    depth: isl.depth,
                }
            } else {
                BatchStrategy::StandardLoop
            }
        } else {
            BatchStrategy::StandardLoop
        };

        domains.push(ClockDomainAnalysis {
            clock: clk_id,
            fused_islands,
            stateful_regs,
            stateful_reset_stmts,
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

    // 3. Compute combinational nodes needed to materialize all top-level outputs.
    let (out_comb_indices, _) = backward_cone(&top_output_sigs);
    let output_comb_nodes: Vec<CombNode> = out_comb_indices
        .into_iter()
        .map(|i| all_nodes[i])
        .filter(|n| !all_owned_comb_nodes.contains(n))
        .collect();

    Ok(AnalyzedDesign {
        comb_topo,
        output_comb_nodes,
        domains,
        eliminated_regs: all_eliminated_regs,
        ring_output_regs: all_ring_output_regs,
    })
}

/// Checks whether any register in `prev_regs` has a combinational or sequential consumer
/// outside `(allowed_comb, allowed_regs)`.
#[allow(clippy::too_many_arguments)]
fn has_external_consumer(
    prev_regs: &HashSet<FlatSigId>,
    allowed_comb: &HashSet<usize>,
    allowed_regs: &HashSet<FlatSigId>,
    flat: &FlatDesign,
    _all_nodes: &[CombNode],
    node_writes: &[Vec<(FlatSigId, u32, u32)>],
    comb_readers_by_sig: &HashMap<FlatSigId, Vec<usize>>,
    top_output_sigs: &HashSet<FlatSigId>,
    seq_writes: &[HashSet<FlatSigId>],
    seq_reads: &[HashSet<FlatSigId>],
) -> bool {
    let mut visited_sigs: HashSet<FlatSigId> = HashSet::new();
    let mut queue: VecDeque<FlatSigId> = VecDeque::new();
    for &r in prev_regs {
        if top_output_sigs.contains(&r) {
            return true;
        }
        visited_sigs.insert(r);
        queue.push_back(r);
    }

    while let Some(sig) = queue.pop_front() {
        // Check all combinational nodes reading `sig`.
        if let Some(readers) = comb_readers_by_sig.get(&sig) {
            for &nidx in readers {
                if !allowed_comb.contains(&nidx) {
                    return true;
                }
                for &(wsig, _, _) in &node_writes[nidx] {
                    if top_output_sigs.contains(&wsig) {
                        return true;
                    }
                    if visited_sigs.insert(wsig) {
                        queue.push_back(wsig);
                    }
                }
            }
        }

        // Check all seq blocks reading `sig`.
        for (sbi, rs) in seq_reads.iter().enumerate() {
            if !rs.contains(&sig) {
                continue;
            }
            // Check every register in `seq_writes[sbi]` whose specific filtered update reads `sig`.
            for &dst_reg in &seq_writes[sbi] {
                if allowed_regs.contains(&dst_reg) {
                    continue;
                }
                let filtered =
                    filter_stmts_for_regs(&flat.seq_blocks[sbi].stmts, &HashSet::from([dst_reg]));
                let mut dw = HashSet::new();
                let mut dr = HashSet::new();
                collect_stmt_sig_io(&filtered, &mut dw, &mut dr);
                if dr.contains(&sig) {
                    return true;
                }
            }
        }
    }

    false
}

/// Checks if `reg` has all bits `[0..width)` unconditionally overwritten on every path through `stmts`.
fn is_unconditionally_assigned(stmts: &[Stmt], reg: FlatSigId, width: u32) -> bool {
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

fn lvalue_interval(lv: &LValue, flat: &FlatDesign) -> Option<(FlatSigId, u32, u32)> {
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

fn collect_stmt_comb_io(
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

fn collect_expr_intervals(expr: &Expr, flat: &FlatDesign, out: &mut Vec<(FlatSigId, u32, u32)>) {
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

pub fn collect_stmt_sig_io(
    stmts: &[Stmt],
    writes: &mut HashSet<FlatSigId>,
    reads: &mut HashSet<FlatSigId>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                writes.insert(FlatSigId(lhs.signal().0));
                collect_expr_sigs(rhs, reads);
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_expr_sigs(cond, reads);
                collect_stmt_sig_io(then_stmts, writes, reads);
                collect_stmt_sig_io(else_stmts, writes, reads);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                collect_expr_sigs(scrutinee, reads);
                for it in items {
                    collect_stmt_sig_io(&it.stmts, writes, reads);
                }
                collect_stmt_sig_io(default, writes, reads);
            }
        }
    }
}

pub fn collect_expr_sigs(expr: &Expr, out: &mut HashSet<FlatSigId>) {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Const(_) => {}
            Expr::Signal { id, .. } => {
                out.insert(FlatSigId(id.0));
            }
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
