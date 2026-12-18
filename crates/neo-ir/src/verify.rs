use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;

use crate::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IR_SCHEMA_VERSION, IrDesign, IrModule, IrPort,
    IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt, UnaryOp,
};

/// Structural or semantic invariant violation found in an [`IrDesign`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    pub module: Option<String>,
    pub message: String,
}

impl VerifyError {
    fn global(message: impl Into<String>) -> Self {
        Self {
            module: None,
            message: message.into(),
        }
    }

    fn in_module(module: &str, message: impl Into<String>) -> Self {
        Self {
            module: Some(module.to_string()),
            message: message.into(),
        }
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(m) = &self.module {
            write!(f, "[module {m}] {}", self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for VerifyError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DriverSource {
    Assign(usize),
    InstanceOutput(usize, String),
    CombBlock(usize),
    SeqBlock {
        block_idx: usize,
        clock: SignalId,
        edge: ClockEdge,
    },
}

impl DriverSource {
    fn describe(&self) -> String {
        match self {
            DriverSource::Assign(i) => format!("assign #{i}"),
            DriverSource::InstanceOutput(i, p) => format!("instance #{i} output port '{p}'"),
            DriverSource::CombBlock(i) => format!("comb block #{i}"),
            DriverSource::SeqBlock { block_idx, .. } => format!("seq block #{block_idx}"),
        }
    }
}

#[derive(Debug, Clone)]
struct BitDrive {
    lo: u32,
    hi_excl: u32,
    source: DriverSource,
}

#[derive(Debug, Clone, Default)]
struct SigDrives {
    intervals: Vec<BitDrive>,
    has_overlap: bool,
}

/// Validates all structural, width, reference, and driver invariants of an [`IrDesign`].
pub fn verify_design(design: &IrDesign) -> Result<(), Vec<VerifyError>> {
    let mut errors = Vec::new();

    if design.schema_version != IR_SCHEMA_VERSION {
        errors.push(VerifyError::global(format!(
            "unsupported IR schema_version {}: expected {}",
            design.schema_version, IR_SCHEMA_VERSION
        )));
    }

    let mut module_map: HashMap<ModuleId, &IrModule> = HashMap::new();
    let mut seen_mod_names: HashSet<&str> = HashSet::new();
    for m in &design.modules {
        if module_map.insert(m.id, m).is_some() {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate ModuleId({})", m.id.0),
            ));
        }
        if !seen_mod_names.insert(m.name.as_str()) {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate module name '{}'", m.name),
            ));
        }
    }

    for &top_id in &design.top_modules {
        if !module_map.contains_key(&top_id) {
            errors.push(VerifyError::global(format!(
                "top_modules references unknown ModuleId({})",
                top_id.0
            )));
        }
    }

    let (topo_order, cyclic_mods) = verify_module_cycles(design, &module_map, &mut errors);

    let mut child_port_maps: HashMap<ModuleId, HashMap<&str, (&IrPort, Option<u32>)>> = HashMap::new();
    for m in &design.modules {
        verify_module(m, &module_map, &mut child_port_maps, &mut errors);
    }

    verify_comb_loops(&module_map, &topo_order, &cyclic_mods, &mut errors);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn verify_module_cycles(
    design: &IrDesign,
    module_map: &HashMap<ModuleId, &IrModule>,
    errors: &mut Vec<VerifyError>,
) -> (Vec<ModuleId>, HashSet<ModuleId>) {
    // 0 = unvisited, 1 = visiting, 2 = visited
    let mut state: HashMap<ModuleId, u8> = HashMap::new();
    let mut stack: Vec<ModuleId> = Vec::new();
    let mut topo_order: Vec<ModuleId> = Vec::new();
    let mut cyclic_mods: HashSet<ModuleId> = HashSet::new();
    let mut reported_edges: HashSet<(ModuleId, ModuleId)> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        id: ModuleId,
        module_map: &HashMap<ModuleId, &IrModule>,
        state: &mut HashMap<ModuleId, u8>,
        stack: &mut Vec<ModuleId>,
        topo_order: &mut Vec<ModuleId>,
        cyclic_mods: &mut HashSet<ModuleId>,
        reported_edges: &mut HashSet<(ModuleId, ModuleId)>,
        errors: &mut Vec<VerifyError>,
    ) {
        let Some(&m) = module_map.get(&id) else {
            return;
        };
        state.insert(id, 1);
        stack.push(id);

        for inst in &m.instances {
            let child_id = inst.module;
            if !module_map.contains_key(&child_id) {
                continue;
            }
            match state.get(&child_id).copied().unwrap_or(0) {
                0 => dfs(
                    child_id,
                    module_map,
                    state,
                    stack,
                    topo_order,
                    cyclic_mods,
                    reported_edges,
                    errors,
                ),
                1 => {
                    if let Some(pos) = stack.iter().position(|&mid| mid == child_id) {
                        for &mid in &stack[pos..] {
                            cyclic_mods.insert(mid);
                        }
                        if reported_edges.insert((id, child_id)) {
                            let mut cycle_names: Vec<&str> = stack[pos..]
                                .iter()
                                .filter_map(|mid| module_map.get(mid).map(|mm| mm.name.as_str()))
                                .collect();
                            if let Some(cm) = module_map.get(&child_id) {
                                cycle_names.push(cm.name.as_str());
                            }
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!(
                                    "module instantiation cycle detected: {}",
                                    cycle_names.join(" -> ")
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }

        stack.pop();
        state.insert(id, 2);
        topo_order.push(id);
    }

    for m in &design.modules {
        if state.get(&m.id).copied().unwrap_or(0) == 0 {
            dfs(
                m.id,
                module_map,
                &mut state,
                &mut stack,
                &mut topo_order,
                &mut cyclic_mods,
                &mut reported_edges,
                errors,
            );
        }
    }

    (topo_order, cyclic_mods)
}

type BitInterval = (SignalId, u32, u32);

struct CombEdge {
    dst: BitInterval,
    srcs: Vec<BitInterval>,
}

type SliceFeedthrough = (u32, u32, Vec<(String, u32, u32)>);
type PortFeedthroughs = HashMap<String, Vec<SliceFeedthrough>>;

type BitSegMap = HashMap<SignalId, Vec<(u32, u32, usize)>>;

struct BitSegGraph {
    sig_segs: BitSegMap,
    node_sig: Vec<Option<SignalId>>,
    adj: Vec<Vec<usize>>,
}

fn verify_comb_loops(
    module_map: &HashMap<ModuleId, &IrModule>,
    topo_order: &[ModuleId],
    cyclic_mods: &HashSet<ModuleId>,
    errors: &mut Vec<VerifyError>,
) {
    // Maps child ModuleId -> (child_output_port_name -> list of (out_lo, out_hi,
    // list of (child_input_port_name, in_lo, in_hi)) combinational feedthroughs).
    let mut module_feedthroughs: HashMap<ModuleId, PortFeedthroughs> = HashMap::new();
    let mut instantiated_mods: HashSet<ModuleId> = HashSet::new();
    for m in module_map.values() {
        for inst in &m.instances {
            instantiated_mods.insert(inst.module);
        }
    }

    for &mod_id in topo_order {
        let Some(&m) = module_map.get(&mod_id) else {
            continue;
        };
        let sig_map: HashMap<SignalId, &IrSignal> =
            m.signals.iter().map(|s| (s.id, s)).collect();

        let raw_edges =
            collect_module_comb_edges(m, &sig_map, cyclic_mods, &module_feedthroughs);
        let graph = build_bit_segment_graph(m, &sig_map, raw_edges);
        let found_cycle = find_comb_cycle(m, &sig_map, &graph, errors);

        if !found_cycle && !cyclic_mods.contains(&mod_id) && instantiated_mods.contains(&mod_id) {
            let ft = compute_port_feedthroughs(m, &graph);
            module_feedthroughs.insert(mod_id, ft);
        }
    }
}

fn collect_module_comb_edges(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    cyclic_mods: &HashSet<ModuleId>,
    module_feedthroughs: &HashMap<ModuleId, PortFeedthroughs>,
) -> Vec<CombEdge> {
    let mut raw_edges: Vec<CombEdge> = Vec::new();

    // 1. Continuous assigns.
    for assign in &m.assigns {
        if let Some(dst) = comb_lvalue_range(&assign.lhs, sig_map) {
            let mut reads = Vec::new();
            collect_expr_comb_reads(&assign.rhs, sig_map, &mut reads);
            if !reads.is_empty() {
                raw_edges.push(CombEdge { dst, srcs: reads });
            }
        }
    }

    // 2. Combinational blocks.
    let mut ctrl_reads = Vec::new();
    let mut ctrl_read_set = HashSet::new();
    let mut read_scratch = Vec::new();
    for block in &m.comb_blocks {
        collect_stmt_comb_edges(
            &block.stmts,
            sig_map,
            &mut ctrl_reads,
            &mut ctrl_read_set,
            &mut read_scratch,
            &mut raw_edges,
        );
    }

    // 3. Cross-instance bit-accurate combinational feedthroughs (only for acyclic child modules).
    if !cyclic_mods.contains(&m.id) {
        for inst in &m.instances {
            if cyclic_mods.contains(&inst.module) {
                continue;
            }
            let Some(child_ft) = module_feedthroughs.get(&inst.module) else {
                continue;
            };
            let conn_map: HashMap<&str, SignalId> = inst
                .connections
                .iter()
                .map(|(p, s)| (p.as_str(), *s))
                .collect();
            for (out_port, out_slices) in child_ft {
                let Some(&parent_out_id) = conn_map.get(out_port.as_str()) else {
                    continue;
                };
                let Some(&parent_out_sig) = sig_map.get(&parent_out_id) else {
                    continue;
                };
                if parent_out_sig.kind == SignalKind::Reg || parent_out_sig.width == 0 {
                    continue;
                }
                for (olo, ohi, in_slices) in out_slices {
                    let dlo = (*olo).min(parent_out_sig.width);
                    let dhi = (*ohi).min(parent_out_sig.width);
                    if dlo >= dhi {
                        continue;
                    }
                    let mut srcs = Vec::new();
                    for (in_port, ilo, ihi) in in_slices {
                        let Some(&parent_in_id) = conn_map.get(in_port.as_str()) else {
                            continue;
                        };
                        let Some(&parent_in_sig) = sig_map.get(&parent_in_id) else {
                            continue;
                        };
                        if parent_in_sig.kind != SignalKind::Reg && parent_in_sig.width > 0 {
                            let slo = (*ilo).min(parent_in_sig.width);
                            let shi = (*ihi).min(parent_in_sig.width);
                            if slo < shi {
                                srcs.push((parent_in_id, slo, shi));
                            }
                        }
                    }
                    if !srcs.is_empty() {
                        raw_edges.push(CombEdge {
                            dst: (parent_out_id, dlo, dhi),
                            srcs,
                        });
                    }
                }
            }
        }
    }

    raw_edges
}

fn build_bit_segment_graph(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    raw_edges: Vec<CombEdge>,
) -> BitSegGraph {
    // Partition each referenced signal into disjoint atomic bit-segments at all observed cut points.
    let mut cuts: HashMap<SignalId, BTreeSet<u32>> = HashMap::new();
    for edge in &raw_edges {
        let (dst, dlo, dhi) = edge.dst;
        let e = cuts.entry(dst).or_default();
        e.insert(dlo);
        e.insert(dhi);
        for &(src, slo, shi) in &edge.srcs {
            let se = cuts.entry(src).or_default();
            se.insert(slo);
            se.insert(shi);
        }
    }
    // Ensure all non-zero-width ports appear in the segment map for feedthrough calculation.
    for port in &m.ports {
        if let Some(&sig) = sig_map.get(&port.signal)
            && sig.width > 0
        {
            let e = cuts.entry(sig.id).or_default();
            e.insert(0);
            e.insert(sig.width);
        }
    }

    let mut sig_segs: BitSegMap = HashMap::new();
    let mut node_sig: Vec<Option<SignalId>> = Vec::new();
    for sig in &m.signals {
        if sig.width == 0 {
            continue;
        }
        let Some(mut pts_set) = cuts.remove(&sig.id) else {
            continue;
        };
        pts_set.insert(0);
        pts_set.insert(sig.width);
        let pts: Vec<u32> = pts_set.into_iter().filter(|&p| p <= sig.width).collect();
        let mut segs = Vec::with_capacity(pts.len().saturating_sub(1));
        for w in pts.windows(2) {
            if w[0] < w[1] {
                let node_id = node_sig.len();
                node_sig.push(Some(sig.id));
                segs.push((w[0], w[1], node_id));
            }
        }
        if !segs.is_empty() {
            sig_segs.insert(sig.id, segs);
        }
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); node_sig.len()];
    let mut dst_nodes: Vec<usize> = Vec::new();
    let mut src_nodes: Vec<usize> = Vec::new();
    for edge in raw_edges {
        let (dst, dlo, dhi) = edge.dst;
        dst_nodes.clear();
        push_covering_segments(&sig_segs, dst, dlo, dhi, &mut dst_nodes);
        if dst_nodes.is_empty() {
            continue;
        }
        src_nodes.clear();
        for (src, slo, shi) in edge.srcs {
            push_covering_segments(&sig_segs, src, slo, shi, &mut src_nodes);
        }
        src_nodes.sort_unstable();
        src_nodes.dedup();
        if src_nodes.is_empty() {
            continue;
        }
        if dst_nodes.len() == 1 {
            adj[dst_nodes[0]].extend_from_slice(&src_nodes);
        } else if src_nodes.len() == 1 {
            let s = src_nodes[0];
            for &d in &dst_nodes {
                adj[d].push(s);
            }
        } else {
            // Hub node avoids quadratic edge blowup when both sides span many segments.
            let hub = adj.len();
            adj.push(src_nodes.clone());
            node_sig.push(None);
            for &d in &dst_nodes {
                adj[d].push(hub);
            }
        }
    }

    BitSegGraph {
        sig_segs,
        node_sig,
        adj,
    }
}

fn find_comb_cycle(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    graph: &BitSegGraph,
    errors: &mut Vec<VerifyError>,
) -> bool {
    // Iterative 3-color DFS to detect any combinational cycle.
    let mut color: Vec<u8> = vec![0; graph.adj.len()];
    let mut path: Vec<usize> = Vec::new();
    let mut frames: Vec<(usize, usize)> = Vec::new();

    for start in 0..graph.adj.len() {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        path.push(start);
        frames.push((start, 0));

        while let Some((u, idx)) = frames.last_mut() {
            let u = *u;
            if *idx < graph.adj[u].len() {
                let v = graph.adj[u][*idx];
                *idx += 1;
                match color[v] {
                    0 => {
                        color[v] = 1;
                        path.push(v);
                        frames.push((v, 0));
                    }
                    1 => {
                        if let Some(pos) = path.iter().position(|&n| n == v) {
                            let mut names: Vec<String> = Vec::new();
                            for &n in &path[pos..] {
                                if let Some(sid) = graph.node_sig[n]
                                    && let Some(&sig) = sig_map.get(&sid)
                                    && names.last().map(String::as_str) != Some(sig.name.as_str())
                                {
                                    names.push(sig.name.clone());
                                }
                            }
                            if let Some(first) = names.first().cloned() {
                                names.push(first);
                            }
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!(
                                    "combinational loop detected involving signal(s): {}",
                                    names.join(" -> ")
                                ),
                            ));
                            return true;
                        }
                    }
                    _ => {}
                }
            } else {
                frames.pop();
                path.pop();
                color[u] = 2;
            }
        }
    }

    false
}

fn compute_port_feedthroughs(m: &IrModule, graph: &BitSegGraph) -> PortFeedthroughs {
    // Compute bit-accurate input-to-output combinational feedthrough map for parent modules.
    let mut node_input_seg: Vec<Option<(&str, u32, u32)>> = vec![None; graph.adj.len()];
    for port in m.ports.iter().filter(|p| p.dir == PortDir::Input) {
        if let Some(segs) = graph.sig_segs.get(&port.signal) {
            for &(slo, shi, nid) in segs {
                node_input_seg[nid] = Some((port.name.as_str(), slo, shi));
            }
        }
    }
    let mut ft: PortFeedthroughs = HashMap::new();
    let mut seen_epoch: Vec<u32> = vec![0; graph.adj.len()];
    let mut epoch: u32 = 0;
    let mut queue: VecDeque<usize> = VecDeque::new();
    for out_port in m.ports.iter().filter(|p| p.dir == PortDir::Output) {
        let Some(out_segs) = graph.sig_segs.get(&out_port.signal) else {
            continue;
        };
        let mut port_slices: Vec<SliceFeedthrough> = Vec::new();
        for &(olo, ohi, start_nid) in out_segs {
            epoch = epoch.wrapping_add(1);
            if epoch == 0 {
                seen_epoch.fill(0);
                epoch = 1;
            }
            queue.clear();
            seen_epoch[start_nid] = epoch;
            queue.push_back(start_nid);
            let mut reached_by_port: BTreeMap<&str, Vec<(u32, u32)>> = BTreeMap::new();
            while let Some(u) = queue.pop_front() {
                if let Some((in_name, ilo, ihi)) = node_input_seg[u] {
                    reached_by_port.entry(in_name).or_default().push((ilo, ihi));
                }
                for &v in &graph.adj[u] {
                    if seen_epoch[v] != epoch {
                        seen_epoch[v] = epoch;
                        queue.push_back(v);
                    }
                }
            }
            let mut in_intervals: Vec<(String, u32, u32)> = Vec::new();
            for (in_name, mut ivals) in reached_by_port {
                ivals.sort_unstable();
                for (lo, hi) in ivals {
                    if let Some((prev_name, _, prev_hi)) = in_intervals.last_mut()
                        && prev_name == in_name
                        && lo <= *prev_hi
                    {
                        *prev_hi = (*prev_hi).max(hi);
                    } else {
                        in_intervals.push((in_name.to_string(), lo, hi));
                    }
                }
            }
            if !in_intervals.is_empty() {
                port_slices.push((olo, ohi, in_intervals));
            }
        }
        if !port_slices.is_empty() {
            ft.insert(out_port.name.clone(), port_slices);
        }
    }
    ft
}

fn push_covering_segments(
    sig_segs: &BitSegMap,
    sig: SignalId,
    lo: u32,
    hi: u32,
    out: &mut Vec<usize>,
) {
    if lo >= hi {
        return;
    }
    let Some(segs) = sig_segs.get(&sig) else {
        return;
    };
    let start = segs.partition_point(|&(_, shi, _)| shi <= lo);
    for &(slo, _, nid) in &segs[start..] {
        if slo >= hi {
            break;
        }
        out.push(nid);
    }
}

fn comb_lvalue_range(
    lhs: &LValue,
    sig_map: &HashMap<SignalId, &IrSignal>,
) -> Option<(SignalId, u32, u32)> {
    let sig_id = lhs.signal();
    let &sig = sig_map.get(&sig_id)?;
    if sig.kind == SignalKind::Reg || sig.width == 0 {
        return None;
    }
    let (lo, hi) = match lhs {
        LValue::Whole { .. } => (0, sig.width),
        LValue::Slice { lo, width, .. } => (*lo, lo.saturating_add(*width).min(sig.width)),
    };
    if lo < hi {
        Some((sig_id, lo, hi))
    } else {
        None
    }
}

fn collect_stmt_comb_edges(
    stmts: &[Stmt],
    sig_map: &HashMap<SignalId, &IrSignal>,
    ctrl_reads: &mut Vec<BitInterval>,
    ctrl_read_set: &mut HashSet<BitInterval>,
    read_scratch: &mut Vec<BitInterval>,
    edges: &mut Vec<CombEdge>,
) {
    let push_unique = |buf: &mut Vec<BitInterval>,
                       reads: &mut Vec<BitInterval>,
                       set: &mut HashSet<BitInterval>| {
        for iv in buf.drain(..) {
            if set.insert(iv) {
                reads.push(iv);
            }
        }
    };
    let truncate_ctrl =
        |saved: usize, reads: &mut Vec<BitInterval>, set: &mut HashSet<BitInterval>| {
            for iv in reads.drain(saved..) {
                set.remove(&iv);
            }
        };

    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                if let Some(dst) = comb_lvalue_range(lhs, sig_map) {
                    let mut reads = ctrl_reads.clone();
                    collect_expr_comb_reads(rhs, sig_map, &mut reads);
                    if !reads.is_empty() {
                        edges.push(CombEdge { dst, srcs: reads });
                    }
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let saved = ctrl_reads.len();
                let mut cur_cond = cond;
                let mut cur_then = then_stmts.as_slice();
                let mut cur_else = else_stmts.as_slice();
                loop {
                    read_scratch.clear();
                    collect_expr_comb_reads(cur_cond, sig_map, read_scratch);
                    push_unique(read_scratch, ctrl_reads, ctrl_read_set);
                    collect_stmt_comb_edges(
                        cur_then,
                        sig_map,
                        ctrl_reads,
                        ctrl_read_set,
                        read_scratch,
                        edges,
                    );
                    if let [Stmt::If {
                        cond: next_c,
                        then_stmts: next_t,
                        else_stmts: next_e,
                    }] = cur_else
                    {
                        cur_cond = next_c;
                        cur_then = next_t;
                        cur_else = next_e;
                    } else {
                        collect_stmt_comb_edges(
                            cur_else,
                            sig_map,
                            ctrl_reads,
                            ctrl_read_set,
                            read_scratch,
                            edges,
                        );
                        break;
                    }
                }
                truncate_ctrl(saved, ctrl_reads, ctrl_read_set);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let saved = ctrl_reads.len();
                read_scratch.clear();
                collect_expr_comb_reads(scrutinee, sig_map, read_scratch);
                push_unique(read_scratch, ctrl_reads, ctrl_read_set);
                for item in items {
                    collect_stmt_comb_edges(
                        &item.stmts,
                        sig_map,
                        ctrl_reads,
                        ctrl_read_set,
                        read_scratch,
                        edges,
                    );
                }
                collect_stmt_comb_edges(
                    default,
                    sig_map,
                    ctrl_reads,
                    ctrl_read_set,
                    read_scratch,
                    edges,
                );
                truncate_ctrl(saved, ctrl_reads, ctrl_read_set);
            }
        }
    }
}

fn collect_expr_comb_reads(
    expr: &Expr,
    sig_map: &HashMap<SignalId, &IrSignal>,
    out: &mut Vec<(SignalId, u32, u32)>,
) {
    // Explicit worklist of `(expr, optional_inclusive_bit_slice)` to avoid deep recursion.
    let mut stack: Vec<(&Expr, Option<(u32, u32)>)> = vec![(expr, None)];
    while let Some((cur_expr, slice_opt)) = stack.pop() {
        if let Some((lo, hi)) = slice_opt {
            // Peel nested static slices so e.g. `arr[0].field` maps to its exact bit range.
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
                    if let Some(&sig) = sig_map.get(id)
                        && sig.kind != SignalKind::Reg
                    {
                        let hi_excl = eff_hi_excl.min(sig.width);
                        if eff_lo < hi_excl {
                            out.push((*id, eff_lo, hi_excl));
                        }
                    }
                }
                Expr::Concat { parts, width } => {
                    // `Concat` parts are MSB-first; only visit parts overlapping `[eff_lo, eff_hi_excl)`.
                    let mut seg_hi_excl = *width;
                    for part in parts {
                        let pw = part.width();
                        let seg_lo = seg_hi_excl.saturating_sub(pw);
                        let ov_lo = eff_lo.max(seg_lo);
                        let ov_hi_excl = eff_hi_excl.min(seg_hi_excl);
                        if ov_lo < ov_hi_excl {
                            let rel_lo = ov_lo - seg_lo;
                            let rel_hi = ov_hi_excl - 1 - seg_lo;
                            if rel_lo == 0 && rel_hi + 1 == pw {
                                stack.push((part, None));
                            } else {
                                stack.push((part, Some((rel_lo, rel_hi))));
                            }
                        }
                        seg_hi_excl = seg_lo;
                    }
                }
                _ => stack.push((cur, None)),
            }
            continue;
        }

        match cur_expr {
            Expr::Const(_) => {}
            Expr::Signal { id, width } => {
                if *width > 0
                    && let Some(&sig) = sig_map.get(id)
                    && sig.kind != SignalKind::Reg
                {
                    let hi = (*width).min(sig.width);
                    if hi > 0 {
                        out.push((*id, 0, hi));
                    }
                }
            }
            Expr::Slice { operand, hi, lo } => {
                stack.push((operand, Some((*lo, *hi))));
            }
            Expr::Unary { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => {
                stack.push((operand, None));
            }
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
                for elem in elements.iter().rev() {
                    stack.push((elem, None));
                }
                stack.push((index, None));
            }
        }
    }
}

fn verify_module<'a>(
    m: &'a IrModule,
    module_map: &HashMap<ModuleId, &'a IrModule>,
    child_port_maps: &mut HashMap<ModuleId, HashMap<&'a str, (&'a IrPort, Option<u32>)>>,
    errors: &mut Vec<VerifyError>,
) {
    let mut sig_map: HashMap<SignalId, &IrSignal> = HashMap::new();
    for sig in &m.signals {
        if sig_map.insert(sig.id, sig).is_some() {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate SignalId({})", sig.id.0),
            ));
        }
        let type_width = sig.hw_type.width();
        if type_width != sig.width {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "signal '{}' (id={}) has width {} but hw_type width is {}",
                    sig.name, sig.id.0, sig.width, type_width
                ),
            ));
        }
    }

    if matches!(m.implementation, crate::Implementation::ClockGate) {
        let port_ok = |name: &str, dir: PortDir, is_clock: bool| {
            m.port_by_name(name)
                .filter(|p| p.dir == dir)
                .and_then(|p| m.signal(p.signal))
                .is_some_and(|s| {
                    if is_clock {
                        matches!(s.hw_type, HwType::Clock)
                    } else {
                        s.width == 1 && !matches!(s.hw_type, HwType::Clock)
                    }
                })
        };
        if m.ports.len() != 3
            || !port_ok("clk", PortDir::Input, true)
            || !port_ok("en", PortDir::Input, false)
            || !port_ok("gclk", PortDir::Output, true)
        {
            errors.push(VerifyError::in_module(
                &m.name,
                "invalid neo_clock_gate ports (expected `clk: input Clock`, `en: input Bits(1)`, `gclk: output Clock`)".to_string(),
            ));
        }
    }

    if let crate::Implementation::Memory {
        clock,
        depth,
        width,
        reads,
        writes,
        initial,
        enable,
        read_clock,
        read_enable,
        ..
    } = &m.implementation
    {
        if let Some(init) = initial {
            verify_bit_const(m, init, errors);
        }
        let aw = u32::BITS - depth.saturating_sub(1).leading_zeros();
        let valid_port = |name: &str, count: u32, w: u32| {
            m.port_by_name(name)
                .filter(|p| {
                    p.dir
                        == if name == "rdata" {
                            PortDir::Output
                        } else {
                            PortDir::Input
                        }
                })
                .and_then(|p| m.signal(p.signal))
                .is_some_and(|s| Some(s.width) == count.checked_mul(w))
        };
        if *depth == 0
            || *reads == 0
            || *writes == 0
            || *width == 0
            || !width.is_multiple_of(8)
            || !sig_map
                .get(clock)
                .is_some_and(|s| matches!(s.hw_type, HwType::Clock))
            || !valid_port("raddr", *reads, aw)
            || !valid_port("waddr", *writes, aw)
            || !valid_port("rdata", *reads, *width)
            || !valid_port("wdata", *writes, *width)
            || !valid_port("wmask", *writes, *width / 8)
            || initial.as_ref().is_some_and(|v| v.width != *width)
            || enable.is_some_and(|en| {
                !sig_map
                    .get(&en)
                    .is_some_and(|s| s.width == 1 && !matches!(s.hw_type, HwType::Clock))
            })
            || read_clock.is_some_and(|rc| {
                !sig_map
                    .get(&rc)
                    .is_some_and(|s| matches!(s.hw_type, HwType::Clock))
            })
            || read_enable.is_some_and(|re| {
                !sig_map
                    .get(&re)
                    .is_some_and(|s| s.width == 1 && !matches!(s.hw_type, HwType::Clock))
            })
        {
            errors.push(VerifyError::in_module(
                &m.name,
                "invalid memory ports, dimensions or initialization".to_string(),
            ));
        }
    }

    for property in &m.properties {
        if !sig_map
            .get(&property.clock)
            .is_some_and(|s| matches!(s.hw_type, HwType::Clock))
            || !sig_map
                .get(&property.predicate)
                .is_some_and(|s| s.width == 1)
            || property
                .reset
                .is_some_and(|r| !sig_map.get(&r).is_some_and(|s| s.width == 1))
        {
            errors.push(VerifyError::in_module(
                &m.name,
                "invalid property clock, reset or predicate".to_string(),
            ));
        }
    }

    let mut seen_ports: HashSet<&str> = HashSet::new();
    let mut seen_port_signals: HashSet<SignalId> = HashSet::new();
    for port in &m.ports {
        if !seen_ports.insert(port.name.as_str()) {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate port name '{}'", port.name),
            ));
        }
        if !seen_port_signals.insert(port.signal) {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "port '{}' references SignalId({}) which is already bound to another port",
                    port.name, port.signal.0
                ),
            ));
        }
        match sig_map.get(&port.signal) {
            None => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "port '{}' references unknown SignalId({})",
                    port.name, port.signal.0
                ),
            )),
            Some(sig) => {
                let expected_kind = match port.dir {
                    PortDir::Input => SignalKind::PortInput,
                    PortDir::Output => SignalKind::PortOutput,
                };
                if sig.kind != expected_kind {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "port '{}' has dir {:?} but signal '{}' has kind {:?}",
                            port.name, port.dir, sig.name, sig.kind
                        ),
                    ));
                }
            }
        }
    }

    for iface in &m.interfaces {
        for field in &iface.fields {
            if !sig_map.contains_key(&field.signal) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "interface '{}.{}' references unknown SignalId({})",
                        iface.name, field.field_path, field.signal.0
                    ),
                ));
            }
        }
    }

    // Track per-signal bit-interval drivers.
    let mut drives: HashMap<SignalId, SigDrives> = HashMap::new();

    // Check instances.
    let mut seen_inst_names: HashSet<&str> = HashSet::new();
    for (inst_idx, inst) in m.instances.iter().enumerate() {
        if !seen_inst_names.insert(inst.name.as_str()) {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate instance name '{}'", inst.name),
            ));
        }
        let Some(child) = module_map.get(&inst.module) else {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "instance '{}' references unknown ModuleId({})",
                    inst.name, inst.module.0
                ),
            ));
            continue;
        };
        let child_ports = child_port_maps.entry(inst.module).or_insert_with(|| {
            let child_widths: HashMap<SignalId, u32> =
                child.signals.iter().map(|s| (s.id, s.width)).collect();
            let mut map = HashMap::with_capacity(child.ports.len());
            for p in &child.ports {
                map.entry(p.name.as_str())
                    .or_insert((p, child_widths.get(&p.signal).copied()));
            }
            map
        });
        let mut connected_ports: HashSet<&str> = HashSet::new();
        for (port_name, parent_sig_id) in &inst.connections {
            if !connected_ports.insert(port_name.as_str()) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' connects port '{}' multiple times",
                        inst.name, port_name
                    ),
                ));
            }
            let Some((child_port, child_sig_width)) =
                child_ports.get(port_name.as_str()).copied()
            else {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' connects unknown port '{}' on module '{}'",
                        inst.name, port_name, child.name
                    ),
                ));
                continue;
            };
            let Some(parent_sig) = sig_map.get(parent_sig_id) else {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' port '{}' connects unknown SignalId({})",
                        inst.name, port_name, parent_sig_id.0
                    ),
                ));
                continue;
            };
            if let Some(child_width) = child_sig_width
                && parent_sig.width != child_width
            {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' port '{}' width mismatch: parent signal '{}' is {} bits, child port is {} bits",
                        inst.name, port_name, parent_sig.name, parent_sig.width, child_width
                    ),
                ));
            }
            if child_port.dir == PortDir::Output {
                record_drive(
                    m,
                    parent_sig,
                    0,
                    parent_sig.width,
                    &DriverSource::InstanceOutput(inst_idx, port_name.clone()),
                    &mut drives,
                    errors,
                );
            }
        }
        for child_port in &child.ports {
            if child_port.dir == PortDir::Input
                && !connected_ports.contains(child_port.name.as_str())
            {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' of module '{}' is missing connection for input port '{}'",
                        inst.name, child.name, child_port.name
                    ),
                ));
            }
        }
    }

    // Check continuous assigns.
    for (assign_idx, assign) in m.assigns.iter().enumerate() {
        verify_expr(m, &sig_map, &assign.rhs, errors);
        if let Some((sig, lo, width)) = verify_lvalue(m, &sig_map, &assign.lhs, errors) {
            if assign.rhs.width() != width {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "assign #{assign_idx} width mismatch: lhs is {width} bits, rhs is {} bits",
                        assign.rhs.width()
                    ),
                ));
            }
            record_drive(
                m,
                sig,
                lo,
                lo.saturating_add(width),
                &DriverSource::Assign(assign_idx),
                &mut drives,
                errors,
            );
        }
    }

    // Check comb blocks.
    for (block_idx, block) in m.comb_blocks.iter().enumerate() {
        let src = DriverSource::CombBlock(block_idx);
        for stmt in &block.stmts {
            verify_stmt(m, &sig_map, stmt, &src, &mut drives, errors);
        }
    }

    // Check seq blocks.
    for (block_idx, block) in m.seq_blocks.iter().enumerate() {
        match sig_map.get(&block.clock) {
            None => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "seq block #{block_idx} references unknown clock SignalId({})",
                    block.clock.0
                ),
            )),
            Some(clk_sig) if !matches!(clk_sig.hw_type, HwType::Clock) => {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "seq block #{block_idx} clock signal '{}' must have HwType::Clock, found {:?}",
                        clk_sig.name, clk_sig.hw_type
                    ),
                ))
            }
            Some(clk_sig) if clk_sig.width != 1 => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "seq block #{block_idx} clock signal '{}' must have width 1, found {}",
                    clk_sig.name, clk_sig.width
                ),
            )),
            Some(_) => {}
        }
        let src = DriverSource::SeqBlock {
            block_idx,
            clock: block.clock,
            edge: block.edge,
        };
        for stmt in &block.stmts {
            verify_stmt(m, &sig_map, stmt, &src, &mut drives, errors);
        }
        if let Some(reset) = &block.reset {
            match sig_map.get(&reset.signal) {
                None => errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "seq block #{block_idx} references unknown reset SignalId({})",
                        reset.signal.0
                    ),
                )),
                Some(rst) if rst.width != 1 || matches!(rst.hw_type, HwType::Clock) => {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "seq block #{block_idx} reset signal '{}' must be a 1-bit non-clock signal",
                            rst.name
                        ),
                    ));
                }
                Some(_) => {}
            }
            for stmt in &reset.stmts {
                match stmt {
                    Stmt::Assign { rhs: Expr::Const(_), .. } => {
                        verify_stmt(m, &sig_map, stmt, &src, &mut drives, errors);
                    }
                    _ => errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "seq block #{block_idx}: reset statements must assign constants"
                        ),
                    )),
                }
            }
        }
    }
}

fn verify_stmt(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    stmt: &Stmt,
    source: &DriverSource,
    drives: &mut HashMap<SignalId, SigDrives>,
    errors: &mut Vec<VerifyError>,
) {
    match stmt {
        Stmt::Assign { lhs, rhs } => {
            verify_expr(m, sig_map, rhs, errors);
            if let Some((sig, lo, width)) = verify_lvalue(m, sig_map, lhs, errors) {
                if rhs.width() != width {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "{}: assignment width mismatch: lhs is {width} bits, rhs is {} bits",
                            source.describe(),
                            rhs.width()
                        ),
                    ));
                }
                record_drive(
                    m,
                    sig,
                    lo,
                    lo.saturating_add(width),
                    source,
                    drives,
                    errors,
                );
            }
        }
        Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } => {
            let mut cur_cond = cond;
            let mut cur_then = then_stmts.as_slice();
            let mut cur_else = else_stmts.as_slice();
            loop {
                verify_expr(m, sig_map, cur_cond, errors);
                if cur_cond.width() != 1 {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "{}: if condition must have width 1, found {}",
                            source.describe(),
                            cur_cond.width()
                        ),
                    ));
                }
                for s in cur_then {
                    verify_stmt(m, sig_map, s, source, drives, errors);
                }
                if let [Stmt::If {
                    cond: next_c,
                    then_stmts: next_t,
                    else_stmts: next_e,
                }] = cur_else
                {
                    cur_cond = next_c;
                    cur_then = next_t;
                    cur_else = next_e;
                } else {
                    for s in cur_else {
                        verify_stmt(m, sig_map, s, source, drives, errors);
                    }
                    break;
                }
            }
        }
        Stmt::Case {
            scrutinee,
            items,
            default,
            ..
        } => {
            verify_expr(m, sig_map, scrutinee, errors);
            let sw = scrutinee.width();
            if sw == 0 {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!("{}: case scrutinee cannot have width 0", source.describe()),
                ));
            }
            for item in items {
                for pat in &item.patterns {
                    verify_bit_const(m, pat, errors);
                    if pat.width != sw {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!(
                                "{}: case pattern width {} does not match scrutinee width {sw}",
                                source.describe(),
                                pat.width
                            ),
                        ));
                    }
                }
                for s in &item.stmts {
                    verify_stmt(m, sig_map, s, source, drives, errors);
                }
            }
            for s in default {
                verify_stmt(m, sig_map, s, source, drives, errors);
            }
        }
    }
}

fn verify_lvalue<'a>(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &'a IrSignal>,
    lhs: &LValue,
    errors: &mut Vec<VerifyError>,
) -> Option<(&'a IrSignal, u32, u32)> {
    let sig_id = lhs.signal();
    let Some(&sig) = sig_map.get(&sig_id) else {
        errors.push(VerifyError::in_module(
            &m.name,
            format!("lvalue references unknown SignalId({})", sig_id.0),
        ));
        return None;
    };

    match lhs {
        LValue::Whole { .. } => Some((sig, 0, sig.width)),
        LValue::Slice { lo, width, .. } => {
            let end = lo.checked_add(*width);
            if end.is_none_or(|e| e > sig.width) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "lvalue slice [{lo} +: {width}] out of bounds for signal '{}' of width {}",
                        sig.name, sig.width
                    ),
                ));
                return None;
            }
            Some((sig, *lo, *width))
        }
    }
}

fn record_drive(
    m: &IrModule,
    sig: &IrSignal,
    lo: u32,
    hi_excl: u32,
    source: &DriverSource,
    drives: &mut HashMap<SignalId, SigDrives>,
    errors: &mut Vec<VerifyError>,
) {
    if sig.kind == SignalKind::PortInput {
        errors.push(VerifyError::in_module(
            &m.name,
            format!(
                "input port '{}' cannot be driven by {}",
                sig.name,
                source.describe()
            ),
        ));
        return;
    }

    match (&sig.kind, source) {
        (SignalKind::Reg, DriverSource::SeqBlock { .. }) => {}
        (SignalKind::Reg, _) => {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "register '{}' may only be driven in seq_blocks, not {}",
                    sig.name,
                    source.describe()
                ),
            ));
            return;
        }
        (_, DriverSource::SeqBlock { .. }) => {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "non-register signal '{}' ({:?}) cannot be driven in {}",
                    sig.name,
                    sig.kind,
                    source.describe()
                ),
            ));
            return;
        }
        _ => {}
    }

    // Zero-width writes do not drive any physical bits.
    if lo == hi_excl {
        return;
    }

    let push_conflict = |prev: &BitDrive, errors: &mut Vec<VerifyError>| match (&prev.source, source) {
        (
            DriverSource::SeqBlock {
                clock: c1,
                edge: e1,
                ..
            },
            DriverSource::SeqBlock {
                clock: c2,
                edge: e2,
                ..
            },
        ) if c1 != c2 || e1 != e2 => {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "register '{}' bits [{}..{}] driven by multiple clock domains ({} and {})",
                    sig.name,
                    lo.max(prev.lo),
                    hi_excl.min(prev.hi_excl),
                    prev.source.describe(),
                    source.describe()
                ),
            ));
        }
        _ => {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "signal '{}' bits [{}..{}] have multiple/conflicting drivers ({} and {})",
                    sig.name,
                    lo.max(prev.lo),
                    hi_excl.min(prev.hi_excl),
                    prev.source.describe(),
                    source.describe()
                ),
            ));
        }
    };

    let entry = drives.entry(sig.id).or_default();
    if !entry.has_overlap {
        let start = entry.intervals.partition_point(|d| d.hi_excl < lo);
        let mut end = start;
        while end < entry.intervals.len() && entry.intervals[end].lo <= hi_excl {
            end += 1;
        }
        let mut saw_conflict = false;
        for prev in &entry.intervals[start..end] {
            if prev.source == *source && prev.lo <= lo && prev.hi_excl >= hi_excl {
                return;
            }
            let overlaps = prev.lo < hi_excl && lo < prev.hi_excl;
            if overlaps && prev.source != *source {
                push_conflict(prev, errors);
                saw_conflict = true;
            }
        }
        if !saw_conflict {
            let mut merged_lo = lo;
            let mut merged_hi = hi_excl;
            let mut replacement: Vec<BitDrive> = Vec::with_capacity(end - start + 1);
            let mut inserted = false;
            for prev in entry.intervals.drain(start..end) {
                if prev.source == *source {
                    merged_lo = merged_lo.min(prev.lo);
                    merged_hi = merged_hi.max(prev.hi_excl);
                } else {
                    if !inserted && prev.lo > merged_lo {
                        replacement.push(BitDrive {
                            lo: merged_lo,
                            hi_excl: merged_hi,
                            source: source.clone(),
                        });
                        inserted = true;
                    }
                    replacement.push(prev);
                }
            }
            if !inserted {
                replacement.push(BitDrive {
                    lo: merged_lo,
                    hi_excl: merged_hi,
                    source: source.clone(),
                });
            }
            entry.intervals.splice(start..start, replacement);
            return;
        }
        entry.has_overlap = true;
        let mut merged_lo = lo;
        let mut merged_hi = hi_excl;
        entry.intervals.retain(|prev| {
            if prev.source == *source && prev.lo <= merged_hi && merged_lo <= prev.hi_excl {
                merged_lo = merged_lo.min(prev.lo);
                merged_hi = merged_hi.max(prev.hi_excl);
                false
            } else {
                true
            }
        });
        entry.intervals.push(BitDrive {
            lo: merged_lo,
            hi_excl: merged_hi,
            source: source.clone(),
        });
        return;
    }

    if entry
        .intervals
        .iter()
        .any(|prev| prev.source == *source && prev.lo <= lo && prev.hi_excl >= hi_excl)
    {
        return;
    }
    for prev in &entry.intervals {
        let overlaps = prev.lo < hi_excl && lo < prev.hi_excl;
        if !overlaps || prev.source == *source {
            continue;
        }
        push_conflict(prev, errors);
    }
    let mut merged_lo = lo;
    let mut merged_hi = hi_excl;
    entry.intervals.retain(|prev| {
        if prev.source == *source && prev.lo <= merged_hi && merged_lo <= prev.hi_excl {
            merged_lo = merged_lo.min(prev.lo);
            merged_hi = merged_hi.max(prev.hi_excl);
            false
        } else {
            true
        }
    });
    entry.intervals.push(BitDrive {
        lo: merged_lo,
        hi_excl: merged_hi,
        source: source.clone(),
    });
}

fn verify_bit_const(m: &IrModule, c: &BitConst, errors: &mut Vec<VerifyError>) {
    if c.bits.len() != c.width as usize {
        errors.push(VerifyError::in_module(
            &m.name,
            format!(
                "BitConst width {} does not match bit string length {} (\"{}\")",
                c.width,
                c.bits.len(),
                c.bits
            ),
        ));
    }
    for ch in c.bits.chars() {
        if !matches!(ch, '0' | '1') {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "BitConst contains invalid non-binary character '{ch}' in \"{}\" (expected '0' or '1')",
                    c.bits
                ),
            ));
            break;
        }
    }
}

fn verify_expr(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    root: &Expr,
    errors: &mut Vec<VerifyError>,
) {
    let mut stack: Vec<&Expr> = vec![root];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::Const(c) => verify_bit_const(m, c, errors),
            Expr::Signal { id, width } => match sig_map.get(id) {
                None => errors.push(VerifyError::in_module(
                    &m.name,
                    format!("expression references unknown SignalId({})", id.0),
                )),
                Some(sig) if sig.width != *width => errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "expression Signal '{}' has width {} but declaration has width {}",
                        sig.name, width, sig.width
                    ),
                )),
                Some(_) => {}
            },
            Expr::Unary { op, operand, width } => {
                stack.push(operand);
                let expected = match op {
                    UnaryOp::BitNot => operand.width(),
                    UnaryOp::LogNot | UnaryOp::RedAnd | UnaryOp::RedOr | UnaryOp::RedXor => 1,
                };
                if *width != expected {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "unary {op:?} width mismatch: declared {width}, expected {expected}"
                        ),
                    ));
                }
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                stack.push(rhs);
                stack.push(lhs);
                let lw = lhs.width();
                let rw = rhs.width();
                match op {
                    BinaryOp::BitAnd
                    | BinaryOp::BitOr
                    | BinaryOp::BitXor
                    | BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Rem => {
                        if lw != rw {
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!("binary {op:?} operand width mismatch: lhs={lw}, rhs={rw}"),
                            ));
                        }
                        if *width != lw {
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!(
                                    "binary {op:?} result width mismatch: declared {width}, expected {lw}"
                                ),
                            ));
                        }
                    }
                    BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => {
                        if *width != lw {
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!(
                                    "shift {op:?} result width mismatch: declared {width}, expected lhs width {lw}"
                                ),
                            ));
                        }
                    }
                    BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::ULt
                    | BinaryOp::ULte
                    | BinaryOp::UGt
                    | BinaryOp::UGte
                    | BinaryOp::SLt
                    | BinaryOp::SLte
                    | BinaryOp::SGt
                    | BinaryOp::SGte => {
                        if lw != rw {
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!(
                                    "comparison {op:?} operand width mismatch: lhs={lw}, rhs={rw}"
                                ),
                            ));
                        }
                        if *width != 1 {
                            errors.push(VerifyError::in_module(
                                &m.name,
                                format!(
                                    "comparison {op:?} result width must be 1, declared {width}"
                                ),
                            ));
                        }
                    }
                }
            }
            Expr::Slice { operand, hi, lo } => {
                stack.push(operand);
                let ow = operand.width();
                if ow == 0 || lo > hi || *hi >= ow {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!("slice [{hi}:{lo}] out of bounds for operand of width {ow}"),
                    ));
                }
            }
            Expr::Concat { parts, width } => {
                let mut sum = 0u32;
                for p in parts.iter().rev() {
                    stack.push(p);
                }
                for p in parts {
                    sum = sum.saturating_add(p.width());
                }
                if sum != *width {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!("concat width mismatch: declared {width}, sum of parts is {sum}"),
                    ));
                }
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                stack.push(operand);
                let expected = operand.width().checked_mul(*count);
                if expected != Some(*width) {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "repeat width mismatch: declared {width}, operand width {} * count {count}",
                            operand.width()
                        ),
                    ));
                }
            }
            Expr::ZeroExtend { operand, width } | Expr::SignExtend { operand, width } => {
                stack.push(operand);
                if *width < operand.width() {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "extend target width {width} is smaller than operand width {}",
                            operand.width()
                        ),
                    ));
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                width,
            } => {
                stack.push(else_val);
                stack.push(then_val);
                stack.push(cond);
                if cond.width() != 1 {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!("mux condition width must be 1, found {}", cond.width()),
                    ));
                }
                if then_val.width() != *width || else_val.width() != *width {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "mux branch width mismatch: declared {width}, then={}, else={}",
                            then_val.width(),
                            else_val.width()
                        ),
                    ));
                }
            }
            Expr::Select {
                index,
                elements,
                width,
                ..
            } => {
                for elem in elements.iter().rev() {
                    stack.push(elem);
                }
                stack.push(index);
                if elements.len() < 2 {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!("select must have at least 2 elements, found {}", elements.len()),
                    ));
                }
                if index.width() == 0 {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        "select index cannot have width 0",
                    ));
                } else if index.width() > 32 {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "select index width {} exceeds maximum supported width 32",
                            index.width()
                        ),
                    ));
                } else if (elements.len() as u64) > (1u64 << index.width()) {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "select index width {} (max {} values) cannot address all {} elements",
                            index.width(),
                            1u64 << index.width(),
                            elements.len()
                        ),
                    ));
                }
                for (i, elem) in elements.iter().enumerate() {
                    if elem.width() != *width {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!(
                                "select element #{i} width {} does not match select width {width}",
                                elem.width()
                            ),
                        ));
                    }
                }
            }
        }
    }
}
