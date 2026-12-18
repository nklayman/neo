//! Submodule template discovery, standalone compilation, and CPU/GPU C++ codegen.
//!
//! Large hardware designs frequently stamp out many identical submodule instances
//! (meshes, PE grids, caches, tile banks). Flattening N copies blows up C++ header
//! size and compiler instruction count O(N * tile_size). Outlining eligible repeated
//! RTL modules once into `_SubMod_<k>_` reduces generated code and PTX size to
//! O(tile_size + N).

use std::collections::{HashMap, HashSet};

use neo_ir::{Implementation, IrDesign, IrModule, IrResetKind, ModuleId, PortDir, SignalKind, Stmt};

use crate::analysis::{
    self, AnalyzedDesign, ClockDomainAnalysis, CombNode, IslandResetPolicy, PipelineIsland,
    collect_expr_sigs, visit_stmt_sig_io,
};
use crate::comb_opt::collect_comb_node_read_sigs;
use crate::delay;
use crate::emit::{
    CppEmitter, EmitShared, GpuContext, collect_comb_node_written_sigs, cpp_ident, cpp_type,
    ram_is_inline,
};
use crate::flatten::{self, ClockId, FlatDesign, FlatSigId};
use crate::gpu::{self, GpuSimOptions, WarpTileLayout};
use crate::mt::ClockIndependenceInfo;
use crate::{SimError, SimOptions};

/// Classification of an outlined submodule's proxy `IrCombBlock` in the parent design.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubmoduleEvalKind {
    /// Evaluates outputs that depend solely on internal state/sync-RAMs (`eval_state_out`).
    StateOut,
    /// Evaluates combinational or Mealy outputs driven by inputs + internal state (`eval_comb_out`).
    CombOut,
}

/// Metadata describing a port on an outlined submodule template.
#[derive(Debug, Clone)]
pub struct SubmodulePortDesc {
    pub name: String,
    pub cpp_ident: String,
    pub width: u32,
    pub dir: PortDir,
    pub is_clock: bool,
    pub is_reset: bool,
    pub local_sig: FlatSigId,
}

/// Compiled standalone template for one repeated RTL module (`_SubMod_<id>_`).
#[derive(Debug, Clone)]
pub struct FlatSubmoduleTemplate {
    pub id: usize,
    pub mod_id: ModuleId,
    pub cpp_name: String,
    pub instance_count: usize,
    pub has_clock: bool,
    pub has_reset: bool,
    pub has_async_reset: bool,
    pub reset_active_low: bool,
    pub reset_port: Option<SubmodulePortDesc>,
    pub clock_port_name: Option<String>,
    pub state_out_ports: Vec<SubmodulePortDesc>,
    pub comb_out_inputs: Vec<SubmodulePortDesc>,
    pub comb_out_ports: Vec<SubmodulePortDesc>,
    pub edge_inputs: Vec<SubmodulePortDesc>,
    pub flat: FlatDesign,
    pub analyzed: AnalyzedDesign,
}

/// One instantiated occurrence of a [`FlatSubmoduleTemplate`] inside the top design.
#[derive(Debug, Clone)]
pub struct FlatSubmoduleInst {
    pub template_id: usize,
    pub inst_idx: usize,
    pub clock: Option<ClockId>,
    /// Parent signal driving the child's reset port (when `template.has_reset`).
    pub reset_sig: Option<FlatSigId>,
    /// True when `reset_sig` matches the parent clock's primary reset pin, polarity, and kind.
    pub reset_matches_parent_primary: bool,
    /// Connected parent signals for `template.state_out_ports`.
    pub state_out_sigs: Vec<Option<FlatSigId>>,
    /// Connected parent signals for `template.comb_out_inputs`.
    pub comb_out_input_sigs: Vec<FlatSigId>,
    /// Connected parent signals for `template.comb_out_ports`.
    pub comb_out_sigs: Vec<Option<FlatSigId>>,
    /// Connected parent signals for `template.edge_inputs`.
    pub edge_input_sigs: Vec<FlatSigId>,
}

/// Submodule field entry embedded in the parent GPU `WarpTile` struct.
#[derive(Debug, Clone)]
pub(crate) struct SubModTileField {
    pub template_id: usize,
    pub cpp_name: String,
    pub instance_count: usize,
    pub sub_layout: WarpTileLayout,
}

/// Selected outlined templates and fast lookup by `ModuleId`.
pub(crate) struct SelectedSubmodules {
    pub templates: Vec<FlatSubmoduleTemplate>,
    pub by_module: HashMap<ModuleId, usize>,
}

const MIN_SUBMOD_INSTANCES: usize = 8;
const MIN_SUBMOD_WORK_CLOCKED: usize = 8;
const MIN_SAVED_WORK_CLOCKED: usize = 64;
const MIN_SUBMOD_WORK_COMB: usize = 24;
const MIN_SAVED_WORK_COMB: usize = 256;

/// Selects eligible repeated RTL modules reachable from `top_id` and compiles each once.
pub(crate) fn select_and_compile_submodules(
    design: &IrDesign,
    top_id: ModuleId,
    fuse_pipelines: bool,
) -> SelectedSubmodules {
    let module_map: HashMap<ModuleId, &IrModule> = design.modules.iter().map(|m| (m.id, m)).collect();

    // Build post-order / reverse-topological order of modules reachable from `top_id`.
    let mut visited: HashSet<ModuleId> = HashSet::new();
    let mut post_order: Vec<ModuleId> = Vec::new();
    let mut dfs: Vec<(ModuleId, bool)> = vec![(top_id, false)];
    while let Some((mid, done)) = dfs.pop() {
        if done {
            post_order.push(mid);
            continue;
        }
        if !visited.insert(mid) {
            continue;
        }
        dfs.push((mid, true));
        if let Some(m) = module_map.get(&mid) {
            for inst in &m.instances {
                if !visited.contains(&inst.module) {
                    dfs.push((inst.module, false));
                }
            }
        }
    }

    // Bottom-up subtree work score.
    let mut own_work: HashMap<ModuleId, usize> = HashMap::new();
    let mut subtree_work: HashMap<ModuleId, usize> = HashMap::new();
    for &mid in &post_order {
        let Some(m) = module_map.get(&mid) else {
            continue;
        };
        let w = compute_module_own_work(m);
        own_work.insert(mid, w);
        let mut total = w;
        for inst in &m.instances {
            let cw = subtree_work.get(&inst.module).copied().unwrap_or(0);
            total = total.saturating_add(cw);
        }
        subtree_work.insert(mid, total);
    }

    // Top-down reach count from `top_id` in DAG topological order.
    let mut topo_order = post_order.clone();
    topo_order.reverse();
    let reach_counts = compute_reach_counts(&topo_order, top_id, &module_map, &HashSet::new());

    // Rank eligible candidate modules by total work saved `(reach - 1) * subtree_work`.
    let mut candidates: Vec<(usize, ModuleId)> = Vec::new();
    for (&mid, &count) in &reach_counts {
        if mid == top_id || count < MIN_SUBMOD_INSTANCES {
            continue;
        }
        let Some(m) = module_map.get(&mid) else {
            continue;
        };
        if m.is_top || m.implementation != Implementation::Rtl {
            continue;
        }
        let work = subtree_work.get(&mid).copied().unwrap_or(0);
        let gain = (count - 1).saturating_mul(work);
        if work < MIN_SUBMOD_WORK_CLOCKED || gain < MIN_SAVED_WORK_CLOCKED {
            continue;
        }
        candidates.push((gain, mid));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));

    let mut templates: Vec<FlatSubmoduleTemplate> = Vec::new();
    let mut by_module: HashMap<ModuleId, usize> = HashMap::new();
    let mut selected_set: HashSet<ModuleId> = HashSet::new();

    // Pick candidates greedily while preventing nested submodule templates (keep single-level
    // outlining so templates stay flat and self-contained).
    for (_, mid) in candidates {
        // Skip if an already-selected template lies strictly inside `mid`'s subtree: that
        // child was only skipped/kept? Actually, check reach count outside selected ancestors!
        let cur_reach = if selected_set.is_empty() {
            reach_counts
                .get(&mid)
                .copied()
                .unwrap_or(0)
        } else {
            let updated = compute_reach_counts(&topo_order, top_id, &module_map, &selected_set);
            updated.get(&mid).copied().unwrap_or(0)
        };
        if cur_reach < MIN_SUBMOD_INSTANCES {
            continue;
        }
        if module_subtree_intersects(&module_map, mid, &selected_set) {
            continue;
        }
        let work = subtree_work.get(&mid).copied().unwrap_or(0);
        if work < MIN_SUBMOD_WORK_CLOCKED
            || (cur_reach - 1).saturating_mul(work) < MIN_SAVED_WORK_CLOCKED
        {
            continue;
        }
        let tpl_id = templates.len();
        if let Some(tpl) =
            try_compile_template(design, mid, tpl_id, cur_reach, work, fuse_pipelines)
        {
            selected_set.insert(mid);
            by_module.insert(mid, tpl_id);
            templates.push(tpl);
        }
    }

    SelectedSubmodules {
        templates,
        by_module,
    }
}

fn compute_reach_counts(
    topo_order: &[ModuleId],
    top_id: ModuleId,
    module_map: &HashMap<ModuleId, &IrModule>,
    stop_at: &HashSet<ModuleId>,
) -> HashMap<ModuleId, usize> {
    let mut counts: HashMap<ModuleId, usize> = HashMap::new();
    counts.insert(top_id, 1);
    for &mid in topo_order {
        let c = counts.get(&mid).copied().unwrap_or(0);
        if c == 0 || stop_at.contains(&mid) {
            continue;
        }
        if let Some(m) = module_map.get(&mid) {
            for inst in &m.instances {
                let slot = counts.entry(inst.module).or_insert(0);
                *slot = slot.saturating_add(c);
            }
        }
    }
    counts
}

fn module_subtree_intersects(
    module_map: &HashMap<ModuleId, &IrModule>,
    root: ModuleId,
    targets: &HashSet<ModuleId>,
) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![root];
    while let Some(mid) = stack.pop() {
        if !visited.insert(mid) {
            continue;
        }
        if mid != root && targets.contains(&mid) {
            return true;
        }
        if let Some(m) = module_map.get(&mid) {
            for inst in &m.instances {
                stack.push(inst.module);
            }
        }
    }
    false
}

fn compute_module_own_work(m: &IrModule) -> usize {
    let mem_bonus = if matches!(m.implementation, Implementation::Memory { .. }) {
        8usize
    } else {
        0usize
    };
    let mut ops = mem_bonus
        .saturating_add(m.assigns.len())
        .saturating_add(m.properties.len());
    for cb in &m.comb_blocks {
        ops = ops.saturating_add(count_stmts_ops(&cb.stmts));
    }
    for sb in &m.seq_blocks {
        ops = ops.saturating_add(count_stmts_ops(&sb.stmts));
        if let Some(ref rst) = sb.reset {
            ops = ops.saturating_add(count_stmts_ops(&rst.stmts));
        }
    }
    ops
}

fn count_stmts_ops(stmts: &[Stmt]) -> usize {
    let mut count = 0usize;
    let mut stack: Vec<&[Stmt]> = vec![stmts];
    while let Some(cur) = stack.pop() {
        for s in cur {
            match s {
                Stmt::Assign { .. } => {
                    count = count.saturating_add(1);
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    count = count.saturating_add(1);
                    if !then_stmts.is_empty() {
                        stack.push(then_stmts);
                    }
                    if !else_stmts.is_empty() {
                        stack.push(else_stmts);
                    }
                }
                Stmt::Case { items, default, .. } => {
                    count = count.saturating_add(items.len().max(1));
                    for item in items {
                        if !item.stmts.is_empty() {
                            stack.push(&item.stmts);
                        }
                    }
                    if !default.is_empty() {
                        stack.push(default);
                    }
                }
            }
        }
    }
    count
}

fn try_compile_template(
    design: &IrDesign,
    mod_id: ModuleId,
    tpl_id: usize,
    instance_count: usize,
    subtree_work: usize,
    fuse_pipelines: bool,
) -> Option<FlatSubmoduleTemplate> {
    let mut sub_flat = flatten::flatten_module_as_top(design, mod_id).ok()?;
    let has_clock = sub_flat.clocks.len() == 1;
    if sub_flat.clocks.len() > 1 {
        return None;
    }
    if !has_clock
        && (subtree_work < MIN_SUBMOD_WORK_COMB
            || instance_count.saturating_sub(1).saturating_mul(subtree_work)
                < MIN_SAVED_WORK_COMB)
    {
        return None;
    }
    flatten::scalarize_disjoint_slice_wires(&mut sub_flat);
    if fuse_pipelines {
        delay::split_dynamic_delays(&mut sub_flat);
    }
    let sub_analyzed = analysis::analyze_design(&sub_flat, fuse_pipelines).ok()?;

    if sub_analyzed.domains.len() != sub_flat.clocks.len() {
        return None;
    }
    let (
        clock_port_name,
        has_reset,
        has_async_reset,
        reset_active_low,
        reset_port,
        primary_rst_sig,
    ) = if has_clock {
        let sub_clk = &sub_flat.clocks[0];
        let sub_dom = &sub_analyzed.domains[0];
        if !sub_dom.cascaded_async_reset_stmts.is_empty() {
            return None;
        }
        // Reject derived/non-primary resets in sequential blocks inside standalone templates.
        for sb in &sub_flat.seq_blocks {
            if let Some(ref rst) = sb.reset
                && sub_clk.reset_active_high_signal != Some(rst.signal)
            {
                return None;
            }
        }
        // Reject extra clock or extra reset ports beyond `sub_clk`.
        let extra_clock_or_reset = sub_flat.ports.iter().any(|p| {
            (p.is_clock && p.signal != sub_clk.signal)
                || (p.is_reset && Some(p.signal) != sub_clk.reset_port_signal)
        });
        if extra_clock_or_reset {
            return None;
        }
        let clk_port = sub_flat
            .ports
            .iter()
            .find(|p| p.signal == sub_clk.signal && p.is_clock)?;
        let clk_raw_name = sub_flat
            .signal(clk_port.signal)
            .path
            .first()
            .cloned()
            .unwrap_or_else(|| clk_port.name.clone());
        let rst_desc = if let Some(rst_sig) = sub_clk.reset_port_signal {
            let rp = sub_flat
                .ports
                .iter()
                .find(|p| p.signal == rst_sig && p.dir == PortDir::Input)?;
            let raw_name = sub_flat
                .signal(rp.signal)
                .path
                .first()
                .cloned()
                .unwrap_or_else(|| rp.name.clone());
            Some(SubmodulePortDesc {
                name: raw_name,
                cpp_ident: cpp_ident(&rp.name),
                width: rp.width,
                dir: rp.dir,
                is_clock: false,
                is_reset: true,
                local_sig: rp.signal,
            })
        } else {
            None
        };
        let has_rst = rst_desc.is_some();
        let has_async = has_rst && sub_clk.reset_kind == Some(IrResetKind::Async);
        (
            Some(clk_raw_name),
            has_rst,
            has_async,
            sub_clk.reset_active_low,
            rst_desc,
            sub_clk.reset_port_signal,
        )
    } else {
        if !sub_flat.seq_blocks.is_empty()
            || !sub_flat.memories.is_empty()
            || !sub_flat.assertions.is_empty()
            || sub_flat.ports.iter().any(|p| p.is_clock || p.is_reset)
        {
            return None;
        }
        (None, false, false, false, None, None)
    };

    // Build backward cone index within `sub_analyzed.output_comb_nodes` to classify each output
    // port precisely as `StateOut` (zero input dependencies) vs `CombOut`.
    let out_nodes = &sub_analyzed.output_comb_nodes;
    let mut node_reads: Vec<HashSet<FlatSigId>> = Vec::with_capacity(out_nodes.len());
    let mut drivers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    for (idx, &cnode) in out_nodes.iter().enumerate() {
        let mut ws = Vec::new();
        collect_comb_node_written_sigs(cnode, &sub_flat, &mut ws);
        for w in ws {
            drivers_by_sig.entry(w).or_default().push(idx);
        }
        let mut rs = HashSet::new();
        collect_comb_node_read_sigs(cnode, &sub_flat, &mut rs);
        node_reads.push(rs);
    }

    let non_clock_inputs: HashSet<FlatSigId> = sub_flat
        .ports
        .iter()
        .filter(|p| p.dir == PortDir::Input && !p.is_clock && p.width > 0)
        .map(|p| p.signal)
        .collect();

    let mut state_out_ports = Vec::new();
    let mut comb_out_ports = Vec::new();
    let mut comb_out_input_sigs: HashSet<FlatSigId> = HashSet::new();

    for p in &sub_flat.ports {
        if p.dir != PortDir::Output || p.width == 0 {
            continue;
        }
        let raw_name = sub_flat
            .signal(p.signal)
            .path
            .first()
            .cloned()
            .unwrap_or_else(|| p.name.clone());
        let desc = SubmodulePortDesc {
            name: raw_name,
            cpp_ident: cpp_ident(&p.name),
            width: p.width,
            dir: PortDir::Output,
            is_clock: false,
            is_reset: false,
            local_sig: p.signal,
        };
        let cone_inputs =
            collect_output_cone_inputs(p.signal, &sub_flat, &drivers_by_sig, &node_reads, &non_clock_inputs);
        if cone_inputs.is_empty() {
            state_out_ports.push(desc);
        } else {
            comb_out_input_sigs.extend(cone_inputs);
            comb_out_ports.push(desc);
        }
    }

    let comb_out_inputs: Vec<SubmodulePortDesc> = sub_flat
        .ports
        .iter()
        .filter(|p| {
            p.dir == PortDir::Input
                && !p.is_clock
                && p.width > 0
                && comb_out_input_sigs.contains(&p.signal)
        })
        .map(|p| {
            let raw_name = sub_flat
                .signal(p.signal)
                .path
                .first()
                .cloned()
                .unwrap_or_else(|| p.name.clone());
            SubmodulePortDesc {
                name: raw_name,
                cpp_ident: cpp_ident(&p.name),
                width: p.width,
                dir: PortDir::Input,
                is_clock: false,
                is_reset: p.is_reset,
                local_sig: p.signal,
            }
        })
        .collect();

    let edge_inputs: Vec<SubmodulePortDesc> = if has_clock {
        let sub_dom = &sub_analyzed.domains[0];
        let mut edge_read_sigs: HashSet<FlatSigId> = HashSet::new();
        for &cnode in &sub_dom.pre_seq_comb_nodes {
            collect_comb_node_read_sigs(cnode, &sub_flat, &mut edge_read_sigs);
        }
        let mut dummy_w = HashSet::new();
        visit_stmt_sig_io(
            &sub_dom.stateful_reset_seq_stmts,
            &mut |s| {
                dummy_w.insert(s);
            },
            &mut |s| {
                edge_read_sigs.insert(s);
            },
        );
        visit_stmt_sig_io(
            &sub_dom.stateful_unreset_seq_stmts,
            &mut |s| {
                dummy_w.insert(s);
            },
            &mut |s| {
                edge_read_sigs.insert(s);
            },
        );
        visit_stmt_sig_io(
            &sub_dom.stateful_reset_stmts,
            &mut |s| {
                dummy_w.insert(s);
            },
            &mut |s| {
                edge_read_sigs.insert(s);
            },
        );
        for isl in &sub_dom.fused_islands {
            edge_read_sigs.extend(isl.input_signals.iter().copied());
            if let Some(ref gate) = isl.gate {
                collect_expr_sigs(gate, &mut edge_read_sigs);
            }
        }
        for ram in &sub_flat.memories {
            edge_read_sigs.extend([ram.raddr, ram.waddr, ram.wdata, ram.wmask]);
            edge_read_sigs.extend(ram.enable);
            edge_read_sigs.extend(ram.read_enable);
        }
        for a in &sub_flat.assertions {
            edge_read_sigs.insert(a.predicate);
        }
        sub_flat
            .ports
            .iter()
            .filter(|p| {
                p.dir == PortDir::Input
                    && !p.is_clock
                    && Some(p.signal) != primary_rst_sig
                    && p.width > 0
                    && edge_read_sigs.contains(&p.signal)
            })
            .map(|p| SubmodulePortDesc {
                name: p.name.clone(),
                cpp_ident: cpp_ident(&p.name),
                width: p.width,
                dir: PortDir::Input,
                is_clock: false,
                is_reset: p.is_reset,
                local_sig: p.signal,
            })
            .collect()
    } else {
        Vec::new()
    };

    Some(FlatSubmoduleTemplate {
        id: tpl_id,
        mod_id,
        cpp_name: format!("_SubMod_{tpl_id}_"),
        instance_count,
        has_clock,
        has_reset,
        has_async_reset,
        reset_active_low,
        reset_port,
        clock_port_name,
        state_out_ports,
        comb_out_inputs,
        comb_out_ports,
        edge_inputs,
        flat: sub_flat,
        analyzed: sub_analyzed,
    })
}

fn collect_output_cone_inputs(
    out_sig: FlatSigId,
    flat: &FlatDesign,
    drivers_by_sig: &HashMap<FlatSigId, Vec<usize>>,
    node_reads: &[HashSet<FlatSigId>],
    non_clock_inputs: &HashSet<FlatSigId>,
) -> HashSet<FlatSigId> {
    let mut visited_nodes = HashSet::new();
    let mut visited_sigs = HashSet::from([out_sig]);
    let mut queue = vec![out_sig];
    let mut inputs = HashSet::new();

    while let Some(sig) = queue.pop() {
        if non_clock_inputs.contains(&sig) {
            inputs.insert(sig);
            continue;
        }
        if flat.signal(sig).kind == SignalKind::Reg {
            continue;
        }
        if let Some(drivers) = drivers_by_sig.get(&sig) {
            for &nidx in drivers {
                if visited_nodes.insert(nidx) {
                    for &rsig in &node_reads[nidx] {
                        if visited_sigs.insert(rsig) {
                            queue.push(rsig);
                        }
                    }
                }
            }
        }
    }
    inputs
}

fn output_cone_nodes(
    out_ports: &[SubmodulePortDesc],
    flat: &FlatDesign,
    all_nodes: &[CombNode],
) -> Vec<CombNode> {
    let mut drivers_by_sig: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    let mut node_reads: Vec<HashSet<FlatSigId>> = Vec::with_capacity(all_nodes.len());
    for (idx, &cnode) in all_nodes.iter().enumerate() {
        let mut ws = Vec::new();
        collect_comb_node_written_sigs(cnode, flat, &mut ws);
        for w in ws {
            drivers_by_sig.entry(w).or_default().push(idx);
        }
        let mut rs = HashSet::new();
        collect_comb_node_read_sigs(cnode, flat, &mut rs);
        node_reads.push(rs);
    }

    let mut visited_nodes = HashSet::new();
    let mut visited_sigs = HashSet::new();
    let mut queue = Vec::new();
    for p in out_ports {
        if visited_sigs.insert(p.local_sig) {
            queue.push(p.local_sig);
        }
    }
    while let Some(sig) = queue.pop() {
        let kind = flat.signal(sig).kind;
        if kind == SignalKind::Reg || kind == SignalKind::PortInput {
            continue;
        }
        if let Some(drivers) = drivers_by_sig.get(&sig) {
            for &nidx in drivers {
                if visited_nodes.insert(nidx) {
                    for &rsig in &node_reads[nidx] {
                        if visited_sigs.insert(rsig) {
                            queue.push(rsig);
                        }
                    }
                }
            }
        }
    }

    let mut idxs: Vec<usize> = visited_nodes.into_iter().collect();
    idxs.sort_unstable();
    idxs.into_iter().map(|i| all_nodes[i]).collect()
}

pub(crate) fn format_submod_param_list(
    inputs: &[SubmodulePortDesc],
    outputs: &[SubmodulePortDesc],
) -> String {
    let mut params = Vec::with_capacity(inputs.len() + outputs.len());
    for p in inputs {
        params.push(format!("neo_sim::param_t<{}> p_{}", p.width, p.cpp_ident));
    }
    for p in outputs {
        params.push(format!(
            "neo_sim::storage_t<{}>& o_{}",
            p.width, p.cpp_ident
        ));
    }
    params.join(", ")
}

fn collect_written_sigs_set(nodes: &[CombNode], flat: &FlatDesign) -> HashSet<FlatSigId> {
    let mut written = Vec::new();
    for &cnode in nodes {
        collect_comb_node_written_sigs(cnode, flat, &mut written);
    }
    written.into_iter().collect()
}

fn collect_read_sigs_set(nodes: &[CombNode], flat: &FlatDesign) -> HashSet<FlatSigId> {
    let mut reads = HashSet::new();
    for &cnode in nodes {
        collect_comb_node_read_sigs(cnode, flat, &mut reads);
    }
    reads
}

fn emit_submod_comb_eval_body(
    em: &mut CppEmitter<'_>,
    tpl: &FlatSubmoduleTemplate,
    inputs: &[SubmodulePortDesc],
    outputs: &[SubmodulePortDesc],
) -> Result<(), SimError> {
    for p in inputs {
        em.line(&format!("(void)p_{};", p.cpp_ident));
    }

    let nodes = output_cone_nodes(outputs, &tpl.flat, &tpl.analyzed.output_comb_nodes);
    let written_set = collect_written_sigs_set(&nodes, &tpl.flat);
    let read_set = collect_read_sigs_set(&nodes, &tpl.flat);

    let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
    let mut base_overrides: HashMap<FlatSigId, String> = HashMap::new();
    let mut copy_backs: Vec<(String, String)> = Vec::new();
    let mut external_uses: HashSet<FlatSigId> = HashSet::new();

    for p in outputs {
        if !written_set.contains(&p.local_sig) {
            em.line(&format!("o_{} = {{}};", p.cpp_ident));
            continue;
        }
        external_uses.insert(p.local_sig);
        if read_set.contains(&p.local_sig) {
            let loc = format!("_loc_o_{}", p.cpp_ident);
            let ty = cpp_type(p.width);
            em.line(&format!("{ty} {loc} = {{}};"));
            dst_map.insert(p.local_sig, loc.clone());
            base_overrides.insert(p.local_sig, loc.clone());
            copy_backs.push((p.cpp_ident.clone(), loc));
        } else {
            let oname = format!("o_{}", p.cpp_ident);
            em.line(&format!("{oname} = {{}};"));
            dst_map.insert(p.local_sig, oname);
        }
    }

    if !nodes.is_empty() {
        let empty_guards: HashMap<CombNode, Vec<FlatSigId>> = HashMap::new();
        let mut out_local_wires: HashMap<FlatSigId, String> = HashMap::new();
        em.emit_clustered_comb_nodes(
            &nodes,
            &empty_guards,
            &external_uses,
            &base_overrides,
            &mut dst_map,
            &mut out_local_wires,
        )?;
    }

    for (ident, loc) in copy_backs {
        em.line(&format!("o_{ident} = {loc};"));
    }
    Ok(())
}

fn emit_submod_reset_const_binding(
    em: &mut CppEmitter<'_>,
    tpl: &FlatSubmoduleTemplate,
    reset_active: bool,
) {
    if let Some(ref rp) = tpl.reset_port {
        let active_val = if tpl.reset_active_low { 0 } else { 1 };
        let val = if reset_active {
            active_val
        } else {
            1 - active_val
        };
        em.line(&format!("const uint8_t p_{} = {val}u;", rp.cpp_ident));
        em.line(&format!("(void)p_{};", rp.cpp_ident));
    }
}

fn emit_submod_edge_step_method_body(
    em: &mut CppEmitter<'_>,
    tpl: &FlatSubmoduleTemplate,
    dom: &ClockDomainAnalysis,
    steady_plan: &crate::emit::DomainSteadyPlan,
    reset_active: bool,
) -> Result<(), SimError> {
    if !tpl.flat.assertions.is_empty() && !em.is_gpu() {
        em.line("neo_assertion_failure = nullptr;");
    } else if !tpl.flat.assertions.is_empty() && em.is_gpu() {
        em.line("neo_assert_failed = 0u;");
    }
    for p in &tpl.edge_inputs {
        em.line(&format!("(void)p_{};", p.cpp_ident));
    }
    emit_submod_reset_const_binding(em, tpl, reset_active);
    if reset_active {
        em.emit_domain_step_body(dom, true)
    } else {
        em.emit_domain_steady_body(dom, steady_plan)
    }
}

fn emit_submod_async_reset_body(
    em: &mut CppEmitter<'_>,
    dom: &ClockDomainAnalysis,
) -> Result<(), SimError> {
    let empty = HashMap::new();
    let scope = crate::emit::ReadScope::PureLocal { locals: &empty };
    let reg_dsts = em.stateful_reg_member_map(dom);
    em.emit_stmts(&dom.stateful_reset_stmts, &scope, &reg_dsts)?;
    for isl in &dom.fused_islands {
        if isl.reset_policy == IslandResetPolicy::AllConstReset {
            em.line(&format!("init_pipe_{}(true);", isl.id));
        }
    }
    Ok(())
}

/// Emits one CPU submodule class `_SubMod_<k>_` into `out_header`.
///
/// When `split_defs_out` is `Some`, non-trivial methods are declared in `out_header` (with
/// `NEO_SIM_NOINLINE` / `static` only on declarations) and their definitions are written into
/// `split_defs_out` without function attributes.
pub(crate) fn emit_cpu_submodule_template(
    tpl: &FlatSubmoduleTemplate,
    split_defs_out: Option<&mut String>,
    out_header: &mut String,
) -> Result<(), SimError> {
    let sub_opts = SimOptions {
        fuse_pipelines: true,
        class_name: Some(tpl.cpp_name.clone()),
        enable_trace: false,
        threads: 1,
        force_partition: false,
        codegen_threads: 1,
    };
    let empty_indep = ClockIndependenceInfo::empty(tpl.flat.clocks.len());
    let no_parts = vec![None; tpl.analyzed.domains.len()];
    let shared = EmitShared::for_submodule(
        &tpl.flat,
        &tpl.analyzed,
        &sub_opts,
        None,
        &empty_indep,
        &no_parts,
    );

    let mut hdr = CppEmitter::sub(&shared, 0);
    hdr.submod_port_prefix = true;
    let is_split = split_defs_out.is_some();

    let mut defs = CppEmitter::sub(&shared, 0);
    defs.submod_port_prefix = true;

    let all_islands = hdr.sorted_islands();
    let cls = &tpl.cpp_name;
    let has_ctor_body =
        tpl.has_clock && (!tpl.flat.memories.is_empty() || !all_islands.is_empty());

    hdr.line(&format!(
        "// Outlined submodule template `{}` ({} instances, {} clocks)",
        cls,
        tpl.instance_count,
        tpl.flat.clocks.len()
    ));
    hdr.line(&format!("struct {cls} {{"));
    hdr.indent += 1;

    // 1. Public types (`PipeOut_*`, `Memory_*`) and assertion flags if needed.
    for isl in &all_islands {
        hdr.line(&format!("struct PipeOut_{} {{", isl.id));
        hdr.indent += 1;
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            let w = tpl.flat.signal(oreg).width;
            hdr.line(&format!("{} o{slot} = {{}};", cpp_type(w)));
        }
        hdr.indent -= 1;
        hdr.line("};");
    }
    if tpl.has_clock {
        if !tpl.flat.assertions.is_empty() {
            hdr.line("bool neo_capture_assertions = false;");
            hdr.line("const char* neo_assertion_failure = nullptr;");
        }
        for (i, ram) in tpl.flat.memories.iter().enumerate() {
            let ty = cpp_type(ram.width);
            hdr.line(&format!("struct Memory_{i} {{"));
            if ram_is_inline(ram) {
                hdr.line(&format!("  std::array<{ty}, {}> words{{}};", ram.depth));
            } else {
                hdr.line(&format!("  std::vector<{ty}> words;"));
            }
            if ram.synchronous {
                hdr.line(&format!("  std::array<{ty}, {}> q{{}};", ram.reads));
            }
            hdr.line("};");
        }
    }

    // 2. Constructor.
    if tpl.has_clock {
        if has_ctor_body {
            if is_split {
                hdr.line(&format!("{cls}() noexcept;"));
                defs.line(&format!("{cls}::{cls}() noexcept {{"));
                defs.indent += 1;
                emit_submod_cpu_ctor_body(&mut defs, tpl, &all_islands);
                defs.indent -= 1;
                defs.line("}");
                defs.blank();
            } else {
                hdr.line(&format!("{cls}() noexcept {{"));
                hdr.indent += 1;
                emit_submod_cpu_ctor_body(&mut hdr, tpl, &all_islands);
                hdr.indent -= 1;
                hdr.line("}");
            }
        } else {
            hdr.line(&format!("{cls}() noexcept = default;"));
        }
    }

    // 3. Combinational output evaluators.
    if !tpl.state_out_ports.is_empty() {
        let pstr = format_submod_param_list(&[], &tpl.state_out_ports);
        let static_pfx = if tpl.has_clock { "" } else { "static " };
        let const_sfx = if tpl.has_clock { " const" } else { "" };
        if is_split {
            hdr.line(&format!(
                "NEO_SIM_NOINLINE {static_pfx}void eval_state_out({pstr}){const_sfx} noexcept;"
            ));
            defs.line(&format!(
                "void {cls}::eval_state_out({pstr}){const_sfx} noexcept {{"
            ));
            defs.indent += 1;
            emit_submod_comb_eval_body(&mut defs, tpl, &[], &tpl.state_out_ports)?;
            defs.indent -= 1;
            defs.line("}");
            defs.blank();
        } else {
            hdr.line(&format!(
                "NEO_SIM_NOINLINE {static_pfx}void eval_state_out({pstr}){const_sfx} noexcept {{"
            ));
            hdr.indent += 1;
            emit_submod_comb_eval_body(&mut hdr, tpl, &[], &tpl.state_out_ports)?;
            hdr.indent -= 1;
            hdr.line("}");
        }
    }
    if !tpl.comb_out_ports.is_empty() {
        let pstr = format_submod_param_list(&tpl.comb_out_inputs, &tpl.comb_out_ports);
        let static_pfx = if tpl.has_clock { "" } else { "static " };
        let const_sfx = if tpl.has_clock { " const" } else { "" };
        if is_split {
            hdr.line(&format!(
                "NEO_SIM_NOINLINE {static_pfx}void eval_comb_out({pstr}){const_sfx} noexcept;"
            ));
            defs.line(&format!(
                "void {cls}::eval_comb_out({pstr}){const_sfx} noexcept {{"
            ));
            defs.indent += 1;
            emit_submod_comb_eval_body(&mut defs, tpl, &tpl.comb_out_inputs, &tpl.comb_out_ports)?;
            defs.indent -= 1;
            defs.line("}");
            defs.blank();
        } else {
            hdr.line(&format!(
                "NEO_SIM_NOINLINE {static_pfx}void eval_comb_out({pstr}){const_sfx} noexcept {{"
            ));
            hdr.indent += 1;
            emit_submod_comb_eval_body(&mut hdr, tpl, &tpl.comb_out_inputs, &tpl.comb_out_ports)?;
            hdr.indent -= 1;
            hdr.line("}");
        }
    }

    // 4. Clock edge, reset, pipeline helpers, and private state.
    if tpl.has_clock {
        let dom = &tpl.analyzed.domains[0];
        let steady_plan = hdr.plan_domain_steady_state(dom);
        let edge_pstr = format_submod_param_list(&tpl.edge_inputs, &[]);
        let cname = cpp_ident(&tpl.flat.clocks[0].name);

        if is_split {
            hdr.line(&format!(
                "NEO_SIM_NOINLINE void step_steady({edge_pstr}) noexcept;"
            ));
            defs.line(&format!("void {cls}::step_steady({edge_pstr}) noexcept {{"));
            defs.indent += 1;
            emit_submod_edge_step_method_body(&mut defs, tpl, dom, &steady_plan, false)?;
            defs.indent -= 1;
            defs.line("}");
            defs.blank();

            if tpl.has_reset {
                hdr.line(&format!(
                    "NEO_SIM_NOINLINE void step_reset({edge_pstr}) noexcept;"
                ));
                defs.line(&format!("void {cls}::step_reset({edge_pstr}) noexcept {{"));
                defs.indent += 1;
                emit_submod_edge_step_method_body(&mut defs, tpl, dom, &steady_plan, true)?;
                defs.indent -= 1;
                defs.line("}");
                defs.blank();
            }
            if tpl.has_async_reset {
                hdr.line("NEO_SIM_NOINLINE void apply_async_reset() noexcept;");
                defs.line(&format!("void {cls}::apply_async_reset() noexcept {{"));
                defs.indent += 1;
                emit_submod_async_reset_body(&mut defs, dom)?;
                defs.indent -= 1;
                defs.line("}");
                defs.blank();
            }
        } else {
            for (g_idx, grp) in steady_plan.groups.iter().enumerate() {
                if grp.should_outline() {
                    hdr.emit_outlined_gated_group(&cname, g_idx, dom, &steady_plan, grp, None)?;
                }
            }
            hdr.line(&format!(
                "NEO_SIM_NOINLINE void step_steady({edge_pstr}) noexcept {{"
            ));
            hdr.indent += 1;
            emit_submod_edge_step_method_body(&mut hdr, tpl, dom, &steady_plan, false)?;
            hdr.indent -= 1;
            hdr.line("}");

            if tpl.has_reset {
                hdr.line(&format!(
                    "NEO_SIM_NOINLINE void step_reset({edge_pstr}) noexcept {{"
                ));
                hdr.indent += 1;
                emit_submod_edge_step_method_body(&mut hdr, tpl, dom, &steady_plan, true)?;
                hdr.indent -= 1;
                hdr.line("}");
            }
            if tpl.has_async_reset {
                hdr.line("NEO_SIM_NOINLINE void apply_async_reset() noexcept {");
                hdr.indent += 1;
                emit_submod_async_reset_body(&mut hdr, dom)?;
                hdr.indent -= 1;
                hdr.line("}");
            }
        }

        hdr.indent -= 1;
        hdr.line("private:");
        hdr.indent += 1;

        if is_split {
            for (g_idx, grp) in steady_plan.groups.iter().enumerate() {
                if grp.should_outline() {
                    emit_submod_split_gated_group(&mut hdr, &mut defs, cls, &cname, g_idx, dom, &steady_plan, grp)?;
                }
            }
            for &isl in &all_islands {
                emit_submod_split_island_helpers(&mut hdr, &mut defs, cls, isl)?;
            }
        } else {
            for &isl in &all_islands {
                hdr.emit_eval_pipe(isl)?;
                hdr.emit_init_pipe(isl)?;
            }
        }
        hdr.emit_private_state_fields(&tpl.analyzed.domains);
    }

    hdr.indent -= 1;
    hdr.line("};");
    hdr.blank();

    out_header.push_str(&hdr.out);
    if let Some(defs_out) = split_defs_out {
        defs_out.push_str(&defs.out);
    }
    Ok(())
}

fn emit_submod_cpu_ctor_body(
    em: &mut CppEmitter<'_>,
    tpl: &FlatSubmoduleTemplate,
    all_islands: &[&PipelineIsland],
) {
    for (i, ram) in tpl.flat.memories.iter().enumerate() {
        let init = ram
            .initial
            .as_ref()
            .map(crate::emit::emit_const)
            .unwrap_or_else(|| format!("{}{{}}", cpp_type(ram.width)));
        let words = em.ram_words_expr(i);
        if ram_is_inline(ram) {
            em.line(&format!("{words}.fill({init});"));
        } else {
            em.line(&format!("{words}.assign({}, {init});", ram.depth));
        }
    }
    for isl in all_islands {
        em.line(&format!("init_pipe_{}(false);", isl.id));
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_submod_split_gated_group(
    hdr: &mut CppEmitter<'_>,
    defs: &mut CppEmitter<'_>,
    cls: &str,
    cname: &str,
    g_idx: usize,
    dom: &ClockDomainAnalysis,
    steady_plan: &crate::emit::DomainSteadyPlan,
    grp: &crate::emit::GatedGroupPlan,
) -> Result<(), SimError> {
    let mut params = Vec::with_capacity(grp.ext_params.len());
    let mut base_overrides: HashMap<FlatSigId, String> = HashMap::new();
    for &sig in &grp.ext_params {
        let pname = format!("_p_{}", sig.0);
        let pty = if let Some(&ua) = hdr.unpacked_arrays.get(&sig) {
            format!("const std::array<{}, {}>&", cpp_type(ua.elem_w), ua.count)
        } else {
            format!("neo_sim::param_t<{}>", hdr.flat.signal(sig).width)
        };
        params.push(format!("{pty} {pname}"));
        base_overrides.insert(sig, pname);
    }
    let root_sig = hdr.flat.signal(grp.root_en);
    if root_sig.kind == SignalKind::Wire && root_sig.width == 1 {
        base_overrides
            .entry(grp.root_en)
            .or_insert_with(|| "static_cast<uint8_t>(1ULL)".to_string());
    }
    let sig_str = params.join(", ");
    let fn_name = format!("step_gated_{cname}_{g_idx}");
    hdr.line(&format!("NEO_SIM_NOINLINE void {fn_name}({sig_str}) noexcept;"));
    defs.line(&format!("void {cls}::{fn_name}({sig_str}) noexcept {{"));
    defs.indent += 1;
    let mut avail_outs = HashSet::new();
    for &sig in &grp.ext_params {
        if defs.flat.signal(sig).kind == SignalKind::PortOutput {
            avail_outs.insert(sig);
        }
    }
    defs.emit_gated_group_body(dom, steady_plan, grp, &base_overrides, true, &avail_outs)?;
    defs.indent -= 1;
    defs.line("}");
    defs.blank();
    Ok(())
}

fn emit_submod_split_island_helpers(
    hdr: &mut CppEmitter<'_>,
    defs: &mut CppEmitter<'_>,
    cls: &str,
    isl: &PipelineIsland,
) -> Result<(), SimError> {
    let param_str = hdr.eval_pipe_param_list(isl);
    let raw_name = if isl.invalid_guard.is_some() {
        format!("eval_pipe_{}_raw", isl.id)
    } else {
        format!("eval_pipe_{}", isl.id)
    };
    hdr.line(&format!(
        "PipeOut_{} {raw_name}({param_str}) const noexcept;",
        isl.id
    ));
    defs.line(&format!(
        "{cls}::PipeOut_{} {cls}::{raw_name}({param_str}) const noexcept {{",
        isl.id
    ));
    defs.indent += 1;
    defs.emit_eval_pipe_body(isl)?;
    defs.indent -= 1;
    defs.line("}");
    defs.blank();

    if let Some(ref guard) = isl.invalid_guard {
        hdr.emit_eval_pipe_invalid_guard_header(isl, guard, &param_str);
    }

    hdr.line(&format!("void init_pipe_{}(bool from_reset) noexcept;", isl.id));
    defs.line(&format!(
        "void {cls}::init_pipe_{}(bool from_reset) noexcept {{",
        isl.id
    ));
    defs.indent += 1;
    defs.emit_init_pipe_body(isl)?;
    defs.indent -= 1;
    defs.line("}");
    defs.blank();
    Ok(())
}

/// Emits one GPU submodule `WarpTile` struct (if clocked) and handle class `_SubMod_<k>_`.
pub(crate) fn emit_gpu_submodule_template(
    tpl: &FlatSubmoduleTemplate,
    sub_layout: Option<&WarpTileLayout>,
    gpu_options: &GpuSimOptions,
    out: &mut String,
) -> Result<(), SimError> {
    let sub_opts = SimOptions {
        fuse_pipelines: gpu_options.fuse_pipelines,
        class_name: Some(tpl.cpp_name.clone()),
        enable_trace: false,
        threads: 1,
        force_partition: false,
        codegen_threads: 1,
    };
    if let Some(layout) = sub_layout {
        gpu::emit_warp_tile_struct(out, &tpl.cpp_name, layout, gpu_options.warp_size, false);
    }
    let dummy_layout;
    let layout_ref = if let Some(l) = sub_layout {
        l
    } else {
        dummy_layout = WarpTileLayout {
            scalar_fields: Vec::new(),
            wide_fields: Vec::new(),
            array_fields: Vec::new(),
            ring_fields: Vec::new(),
            cached_scalar_fields: Vec::new(),
            cached_wide_fields: Vec::new(),
            small_mems: Vec::new(),
            large_mems: Vec::new(),
            submod_fields: Vec::new(),
            est_bytes_per_instance: 0,
        };
        &dummy_layout
    };
    let empty_indep = ClockIndependenceInfo::empty(tpl.flat.clocks.len());
    let no_parts = vec![None; tpl.analyzed.domains.len()];
    let shared = EmitShared::for_submodule(
        &tpl.flat,
        &tpl.analyzed,
        &sub_opts,
        Some(GpuContext {
            options: gpu_options,
            layout: layout_ref,
        }),
        &empty_indep,
        &no_parts,
    );

    let mut em = CppEmitter::sub(&shared, 0);
    em.submod_port_prefix = true;
    let all_islands = em.sorted_islands();
    let cls = &tpl.cpp_name;

    em.line(&format!(
        "// Outlined GPU submodule template `{cls}` ({} instances)",
        tpl.instance_count
    ));
    em.line(&format!("struct {cls} {{"));
    em.indent += 1;

    if tpl.has_clock {
        em.line(&format!("using WarpTile = {cls}WarpTile;"));
        em.line("WarpTile* NEO_GPU_RESTRICT _tile = nullptr;");
        em.line("uint32_t _lane = 0u;");
        if !tpl.flat.assertions.is_empty() {
            em.line("uint32_t neo_assert_id = 0u;");
            em.line("uint8_t neo_assert_failed = 0u;");
        }
        for isl in &all_islands {
            em.line(&format!("struct PipeOut_{} {{", isl.id));
            em.indent += 1;
            for (slot, &oreg) in isl.output_regs.iter().enumerate() {
                let w = tpl.flat.signal(oreg).width;
                em.line(&format!("{} o{slot} = {{}};", cpp_type(w)));
            }
            em.indent -= 1;
            em.line("};");
        }
        em.line(&format!("NEO_GPU_HD {cls}() noexcept = default;"));
        em.line(&format!(
            "NEO_GPU_HD {cls}(WarpTile* tile, uint32_t lane) noexcept : _tile(tile), _lane(lane) {{}}"
        ));
        em.line("NEO_GPU_HD void init_all_pipes() noexcept {");
        em.indent += 1;
        for isl in &all_islands {
            em.line(&format!("init_pipe_{}(false);", isl.id));
        }
        em.indent -= 1;
        em.line("}");
    }

    if !tpl.state_out_ports.is_empty() {
        let pstr = format_submod_param_list(&[], &tpl.state_out_ports);
        let static_pfx = if tpl.has_clock { "" } else { "static " };
        let const_sfx = if tpl.has_clock { " const" } else { "" };
        em.line(&format!(
            "NEO_GPU_HD NEO_GPU_NOINLINE {static_pfx}void eval_state_out({pstr}){const_sfx} noexcept {{"
        ));
        em.indent += 1;
        emit_submod_comb_eval_body(&mut em, tpl, &[], &tpl.state_out_ports)?;
        em.indent -= 1;
        em.line("}");
    }
    if !tpl.comb_out_ports.is_empty() {
        let pstr = format_submod_param_list(&tpl.comb_out_inputs, &tpl.comb_out_ports);
        let static_pfx = if tpl.has_clock { "" } else { "static " };
        let const_sfx = if tpl.has_clock { " const" } else { "" };
        em.line(&format!(
            "NEO_GPU_HD NEO_GPU_NOINLINE {static_pfx}void eval_comb_out({pstr}){const_sfx} noexcept {{"
        ));
        em.indent += 1;
        emit_submod_comb_eval_body(&mut em, tpl, &tpl.comb_out_inputs, &tpl.comb_out_ports)?;
        em.indent -= 1;
        em.line("}");
    }

    if tpl.has_clock {
        for &isl in &all_islands {
            let id = isl.id;
            em.line(&format!(
                "NEO_GPU_HD NEO_GPU_INLINE PipeOut_{id} load_pipe_ring_{id}(uint32_t idx) const noexcept {{"
            ));
            em.indent += 1;
            em.line(&format!("PipeOut_{id} _po{{}};"));
            for (slot, _) in isl.output_regs.iter().enumerate() {
                em.line(&format!(
                    "_po.o{slot} = _tile->pipe_ring_{id}.get_o{slot}(idx, _lane);"
                ));
            }
            em.line("return _po;");
            em.indent -= 1;
            em.line("}");
            em.line(&format!(
                "NEO_GPU_HD NEO_GPU_INLINE static void store_pipe_ring_{id}(WarpTile* NEO_GPU_RESTRICT _tile, uint32_t _lane, uint32_t idx, const PipeOut_{id}& _po) noexcept {{"
            ));
            em.indent += 1;
            for (slot, _) in isl.output_regs.iter().enumerate() {
                em.line(&format!(
                    "_tile->pipe_ring_{id}.set_o{slot}(idx, _lane, _po.o{slot});"
                ));
            }
            em.indent -= 1;
            em.line("}");
            em.line(&format!(
                "NEO_GPU_HD NEO_GPU_INLINE void store_pipe_ring_{id}(uint32_t idx, const PipeOut_{id}& _po) noexcept {{"
            ));
            em.indent += 1;
            em.line(&format!("store_pipe_ring_{id}(_tile, _lane, idx, _po);"));
            em.indent -= 1;
            em.line("}");
            em.emit_eval_pipe(isl)?;
            em.emit_init_pipe(isl)?;
        }

        let dom = &tpl.analyzed.domains[0];
        let steady_plan = em.plan_domain_steady_state(dom);
        let cname = cpp_ident(&tpl.flat.clocks[0].name);
        for (g_idx, grp) in steady_plan.groups.iter().enumerate() {
            if grp.should_outline() {
                em.emit_outlined_gated_group(&cname, g_idx, dom, &steady_plan, grp, None)?;
            }
        }
        let edge_pstr = format_submod_param_list(&tpl.edge_inputs, &[]);
        em.line(&format!(
            "NEO_GPU_HD NEO_GPU_NOINLINE void step_steady({edge_pstr}) noexcept {{"
        ));
        em.indent += 1;
        emit_submod_edge_step_method_body(&mut em, tpl, dom, &steady_plan, false)?;
        em.indent -= 1;
        em.line("}");

        if tpl.has_reset {
            em.line(&format!(
                "NEO_GPU_HD NEO_GPU_NOINLINE void step_reset({edge_pstr}) noexcept {{"
            ));
            em.indent += 1;
            emit_submod_edge_step_method_body(&mut em, tpl, dom, &steady_plan, true)?;
            em.indent -= 1;
            em.line("}");
        }
        if tpl.has_async_reset {
            em.line("NEO_GPU_HD NEO_GPU_NOINLINE void apply_async_reset() noexcept {");
            em.indent += 1;
            emit_submod_async_reset_body(&mut em, dom)?;
            em.indent -= 1;
            em.line("}");
        }
    }

    em.indent -= 1;
    em.line("};");
    em.blank();
    out.push_str(&em.out);
    Ok(())
}
