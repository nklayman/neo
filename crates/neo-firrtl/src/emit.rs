use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IrAssign, IrCombBlock, IrDesign, IrInstance,
    IrLoc, IrModule, IrModuleDebug, IrResetKind, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir,
    SignalId, SignalKind, Stmt, UnaryOp, alloc_unique_ident, module_port_names, sanitize_ident,
};

use crate::split::SplitPlan;

/// Configuration options for FIRRTL 3.3.0 code generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirrtlOptions {
    /// Emit layout/provenance comments and per-item source locators (`@[file line:col]`).
    pub emit_comments: bool,
}

impl Default for FirrtlOptions {
    fn default() -> Self {
        Self { emit_comments: true }
    }
}

/// Errors produced during FIRRTL emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirrtlError {
    /// The design contains no modules to emit as the FIRRTL circuit top.
    NoTopModule,
    /// Structural error encountered during lowering.
    InvalidIr(String),
}

impl fmt::Display for FirrtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FirrtlError::NoTopModule => write!(f, "design contains no modules for FIRRTL circuit"),
            FirrtlError::InvalidIr(msg) => write!(f, "invalid IR for FIRRTL emission: {msg}"),
        }
    }
}

impl std::error::Error for FirrtlError {}

/// Emits valid `FIRRTL version 3.3.0` text for `design`.
pub fn emit_firrtl(design: &IrDesign, opts: &FirrtlOptions) -> Result<String, FirrtlError> {
    if design
        .modules
        .iter()
        .any(|m| !matches!(m.implementation, neo_ir::Implementation::Rtl))
    {
        return Err(FirrtlError::InvalidIr(
            "external, memory, and clock-mode gate modules require SystemVerilog output".into(),
        ));
    }
    if design.modules.iter().any(|m| !m.properties.is_empty()) {
        return Err(FirrtlError::InvalidIr(
            "clocked properties require SystemVerilog output".into(),
        ));
    }
    if design.modules.is_empty() {
        return Err(FirrtlError::NoTopModule);
    }

    let top_id = design
        .top_modules
        .first()
        .copied()
        .or_else(|| design.modules.iter().find(|m| m.is_top).map(|m| m.id))
        .unwrap_or(design.modules[0].id);

    let mod_names: HashMap<ModuleId, String> = neo_ir::design_module_names(design);
    let child_port_names: HashMap<ModuleId, HashMap<String, String>> = design
        .modules
        .iter()
        .map(|m| {
            let pmap: HashMap<String, String> = m
                .ports
                .iter()
                .zip(module_port_names(m))
                .map(|(p, (_, emitted))| (p.name.clone(), emitted))
                .collect();
            (m.id, pmap)
        })
        .collect();
    let circuit_name = mod_names
        .get(&top_id)
        .ok_or(FirrtlError::NoTopModule)?
        .clone();

    let top_set: HashSet<ModuleId> = design.top_modules.iter().copied().collect();

    let mut out = String::new();
    let _ = writeln!(out, "FIRRTL version 3.3.0");
    let _ = writeln!(out, "circuit {circuit_name} :");

    // Emit non-top modules first, then the circuit top module last (standard FIRRTL convention).
    let mut ordered: Vec<&IrModule> = design
        .modules
        .iter()
        .filter(|m| m.id != top_id)
        .collect();
    if let Some(top_mod) = design.module(top_id) {
        ordered.push(top_mod);
    }

    for module in ordered {
        let is_public = module.id == top_id || module.is_top || top_set.contains(&module.id);
        let mut emitter = ModuleEmitter::new(
            design,
            module,
            opts.emit_comments,
            &mod_names,
            &child_port_names,
            is_public,
        );
        emitter.emit(&mut out)?;
    }

    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct CombTargetInfo {
    width: u32,
    is_clock: bool,
    zero_init: bool,
}

struct AsyncResetEntry<'a> {
    reset_signal: SignalId,
    rlo: u32,
    rhi: u32,
    bits: &'a BitConst,
}

struct AsyncResetEntries<'a> {
    entries: Vec<AsyncResetEntry<'a>>,
    disjoint_sorted: bool,
}

struct ModuleEmitter<'a> {
    design: &'a IrDesign,
    module: &'a IrModule,
    debug: Option<&'a IrModuleDebug>,
    emit_comments: bool,
    mod_names: &'a HashMap<ModuleId, String>,
    child_port_names: &'a HashMap<ModuleId, HashMap<String, String>>,
    is_public: bool,
    sig_map: HashMap<SignalId, &'a IrSignal>,
    sig_names: HashMap<SignalId, String>,
    inst_names: Vec<String>,
    used_names: HashSet<String>,
    split_plan: SplitPlan,
    node_counter: u32,
    negedge_clocks: HashMap<SignalId, String>,
    pending_stmt_loc: Option<&'a IrLoc>,
    expr_depth: usize,
}

impl<'a> ModuleEmitter<'a> {
    fn new(
        design: &'a IrDesign,
        module: &'a IrModule,
        emit_comments: bool,
        mod_names: &'a HashMap<ModuleId, String>,
        child_port_names: &'a HashMap<ModuleId, HashMap<String, String>>,
        is_public: bool,
    ) -> Self {
        let mut sig_map = HashMap::new();
        let mut sig_names = HashMap::new();
        let mut used_names = HashSet::new();

        for sig in &module.signals {
            sig_map.insert(sig.id, sig);
        }
        // Allocate port names first via the shared deterministic allocator.
        for (sig_id, unique) in module_port_names(module) {
            used_names.insert(unique.clone());
            sig_names.insert(sig_id, unique);
        }
        for sig in &module.signals {
            sig_names.entry(sig.id).or_insert_with(|| {
                let base = sanitize_ident(&sig.name);
                alloc_unique_ident(&base, &mut used_names)
            });
        }
        // Allocate instance names from the same namespace before split leaves & generated nodes
        // so instances can never collide with signals, split leaves, or helper nodes.
        let inst_names: Vec<String> = module
            .instances
            .iter()
            .map(|inst| {
                let base = sanitize_ident(&inst.name);
                alloc_unique_ident(&base, &mut used_names)
            })
            .collect();

        let split_plan = SplitPlan::analyze(module, &sig_names, &mut used_names);
        let debug = design.module_debug.get(&module.id);

        Self {
            design,
            module,
            debug,
            emit_comments,
            mod_names,
            child_port_names,
            is_public,
            sig_map,
            sig_names,
            inst_names,
            used_names,
            split_plan,
            node_counter: 0,
            negedge_clocks: HashMap::new(),
            pending_stmt_loc: None,
            expr_depth: 0,
        }
    }

    fn fmt_info_comment(&self, loc: Option<&IrLoc>, comment: Option<&str>) -> String {
        if !self.emit_comments {
            return String::new();
        }
        let mut out = String::new();
        if let Some(l) = loc {
            let escaped = escape_firrtl_info(&l.file);
            let _ = write!(out, " @[{escaped} {}:{}]", l.line, l.col);
        }
        if let Some(c) = comment
            && !c.is_empty()
        {
            let _ = write!(out, " ; {c}");
        }
        out
    }

    fn signal_comment(&self, sig: &IrSignal) -> Option<String> {
        if !self.emit_comments {
            return None;
        }
        let mut parts = Vec::new();
        if let Some(layout) = sig.hw_type.describe_layout() {
            parts.push(layout);
        }
        if let Some(note) = self.debug.and_then(|d| d.signal_notes.get(&sig.id)) {
            parts.push(note.clone());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    fn resolve_expr_hw_type(&self, mut expr: &Expr) -> Option<&'a HwType> {
        let mut off_lo = 0u32;
        let slice_w = expr.width();
        while let Expr::Slice { operand, lo, .. } = expr {
            off_lo = off_lo.checked_add(*lo)?;
            expr = operand.as_ref();
        }
        let Expr::Signal { id, .. } = expr else {
            return None;
        };
        let sig = self.sig_map.get(id)?;
        if off_lo == 0 && slice_w == sig.width {
            Some(&sig.hw_type)
        } else {
            sig.hw_type
                .resolve_slice_type(off_lo, slice_w)
                .or_else(|| sig.hw_type.resolve_union_tag(off_lo, slice_w))
        }
    }

    fn find_masked_case_patterns(&self, items: &[neo_ir::CaseItem]) -> Option<&'a Vec<String>> {
        let dbg = self.debug?;
        if dbg.masked_case_patterns.is_empty() {
            return None;
        }
        for item in items {
            for s in &item.stmts {
                if let Stmt::Assign { lhs, .. } = s
                    && let Some(pats) = dbg.masked_case_patterns.get(&lhs.signal())
                {
                    return Some(pats);
                }
            }
        }
        None
    }

    fn format_connect_comment(&self, lhs: &LValue, rhs: &Expr) -> Option<String> {
        if !self.emit_comments {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Expr::Const(c) = rhs {
            let sig_ty = match lhs {
                LValue::Whole { signal } => self.sig_map.get(signal).map(|s| &s.hw_type),
                LValue::Slice { signal, lo, width } => self.sig_map.get(signal).and_then(|s| {
                    s.hw_type
                        .resolve_slice_type(*lo, *width)
                        .or_else(|| s.hw_type.resolve_union_tag(*lo, *width))
                }),
            };
            if let Some(ty) = sig_ty
                && let Some(desc) = describe_firrtl_const_for_type(ty, c)
            {
                parts.push(desc);
            }
        }
        let mut slice_paths = Vec::new();
        if let LValue::Slice { signal, lo, width } = lhs
            && let Some(sig) = self.sig_map.get(signal)
            && is_comment_aggregate_type(&sig.hw_type)
        {
            let sname = self.sig_name(*signal);
            if let Some(p) = sig.hw_type.format_bit_range_path(sname, *lo, *width) {
                slice_paths.push(p);
            }
        }
        self.collect_slice_paths_in_expr(rhs, &mut slice_paths);
        if !slice_paths.is_empty() {
            let summary = if slice_paths.len() > 3 {
                format!("{}, ...", slice_paths[..3].join(", "))
            } else {
                slice_paths.join(", ")
            };
            parts.push(summary);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    fn collect_slice_paths_in_expr(&self, root: &Expr, paths: &mut Vec<String>) {
        let mut stack = vec![root];
        while let Some(expr) = stack.pop() {
            match expr {
                Expr::Slice { operand, hi, lo } => {
                    let mut cur = operand.as_ref();
                    let mut eff_lo = *lo;
                    let w = hi.saturating_sub(*lo).saturating_add(1);
                    while let Expr::Slice {
                        operand: inner,
                        lo: inner_lo,
                        ..
                    } = cur
                    {
                        eff_lo = eff_lo.saturating_add(*inner_lo);
                        cur = inner.as_ref();
                    }
                    if let Expr::Signal { id, .. } = cur
                        && let Some(sig) = self.sig_map.get(id)
                        && is_comment_aggregate_type(&sig.hw_type)
                    {
                        let sname = self.sig_name(*id);
                        if let Some(p) = sig.hw_type.format_bit_range_path(sname, eff_lo, w)
                            && !paths.contains(&p)
                        {
                            paths.push(p);
                        }
                    } else {
                        stack.push(operand);
                    }
                }
                Expr::Unary { operand, .. }
                | Expr::Repeat { operand, .. }
                | Expr::ZeroExtend { operand, .. }
                | Expr::SignExtend { operand, .. } => stack.push(operand),
                Expr::Binary { lhs, rhs, .. } => {
                    stack.push(rhs);
                    stack.push(lhs);
                }
                Expr::Concat { parts, .. } => {
                    for p in parts.iter().rev() {
                        stack.push(p);
                    }
                }
                Expr::Mux {
                    cond,
                    then_val,
                    else_val,
                    ..
                } => {
                    stack.push(else_val);
                    stack.push(then_val);
                    stack.push(cond);
                }
                Expr::Select {
                    index, elements, ..
                } => {
                    for e in elements.iter().rev() {
                        stack.push(e);
                    }
                    stack.push(index);
                }
                Expr::Const(_) | Expr::Signal { .. } => {}
            }
        }
    }

    fn sig_name(&self, id: SignalId) -> &str {
        self.sig_names.get(&id).map(String::as_str).unwrap_or("_unk")
    }

    /// Peels nested static `Expr::Slice` nodes down to an underlying `Expr::Signal`
    /// that has been partitioned in `self.split_plan.splits`, returning
    /// `(signal_id, abs_lo, abs_hi)` (inclusive bounds).
    fn peel_split_signal_slice(&self, expr: &Expr) -> Option<(SignalId, u32, u32)> {
        let mut cur = expr;
        let mut total_lo = 0u32;
        let mut width: Option<u32> = None;
        while let Expr::Slice { operand, hi, lo } = cur {
            if width.is_none() {
                width = Some(hi.saturating_sub(*lo).saturating_add(1));
            }
            total_lo = total_lo.saturating_add(*lo);
            cur = operand;
        }
        let w = width?;
        if w == 0 {
            return None;
        }
        let Expr::Signal { id, .. } = cur else {
            return None;
        };
        if !self.split_plan.splits.contains_key(id) {
            return None;
        }
        Some((*id, total_lo, total_lo + w - 1))
    }

    fn fresh_node(&mut self, prefix: &str) -> String {
        loop {
            let cand = format!("{prefix}{}", self.node_counter);
            self.node_counter += 1;
            if self.used_names.insert(cand.clone()) {
                return cand;
            }
        }
    }

    fn clock_expr_for(&mut self, clk_id: SignalId, edge: ClockEdge, decl_buf: &mut String) -> String {
        let cname = self.sig_name(clk_id).to_string();
        let is_clock_ty = self
            .sig_map
            .get(&clk_id)
            .is_some_and(|s| matches!(s.hw_type, HwType::Clock));

        match edge {
            ClockEdge::Posedge => {
                if is_clock_ty {
                    cname
                } else {
                    format!("asClock({cname})")
                }
            }
            ClockEdge::Negedge => {
                if let Some(existing) = self.negedge_clocks.get(&clk_id) {
                    return existing.clone();
                }
                let node_name = self.fresh_node("_negclk_");
                let uint_clk = if is_clock_ty {
                    format!("asUInt({cname})")
                } else {
                    cname
                };
                let _ = writeln!(decl_buf, "    node {node_name} = asClock(not({uint_clk}))");
                self.negedge_clocks.insert(clk_id, node_name.clone());
                node_name
            }
        }
    }

    fn fallback_clock(&self) -> Option<SignalId> {
        self.module
            .ports
            .iter()
            .find(|p| {
                self.sig_map
                    .get(&p.signal)
                    .is_some_and(|s| matches!(s.hw_type, HwType::Clock))
            })
            .map(|p| p.signal)
    }

    fn emit(&mut self, out: &mut String) -> Result<(), FirrtlError> {
        let mod_name = self
            .mod_names
            .get(&self.module.id)
            .map(String::as_str)
            .unwrap_or("module_");
        let vis = if self.is_public { "public module" } else { "module" };
        let mod_info = self.fmt_info_comment(
            self.design.module_locs.get(&self.module.id),
            self.debug.and_then(|d| d.spec_summary.as_deref()),
        );
        let _ = writeln!(out, "  {vis} {mod_name} :{mod_info}");

        // Emit ports (eliding zero-width ports).
        for port in &self.module.ports {
            let Some(sig) = self.sig_map.get(&port.signal) else {
                continue;
            };
            if sig.width == 0 {
                continue;
            }
            let dir = match port.dir {
                PortDir::Input => "input",
                PortDir::Output => "output",
            };
            let pname = self.sig_name(port.signal);
            let fty = firrtl_type(&sig.hw_type, sig.width);
            let sig_loc = self.debug.and_then(|d| d.signal_locs.get(&sig.id));
            let comment = self.signal_comment(sig);
            let suffix = self.fmt_info_comment(sig_loc, comment.as_deref());
            let _ = writeln!(out, "    {dir} {pname} : {fty}{suffix}");
        }

        // Collect all combinational sinks already initialized by continuous assigns,
        // instance outputs, or comb_blocks so undriven wires/outputs/leaves get `invalidate`.
        let mut initialized_sinks: HashSet<String> = HashSet::new();
        for inst in &self.module.instances {
            if let Some(cm) = self.design.module(inst.module) {
                for (port_name, parent_sig_id) in &inst.connections {
                    if let Some(cp) = cm.port_by_name(port_name)
                        && cp.dir == PortDir::Output
                    {
                        initialized_sinks.insert(self.sig_name(*parent_sig_id).to_string());
                    }
                }
            }
        }
        for assign in &self.module.assigns {
            let sig_id = assign.lhs.signal();
            if let Some(sig) = self.sig_map.get(&sig_id)
                && sig.width > 0
            {
                if let Some(split) = self.split_plan.splits.get(&sig_id) {
                    let (lo, hi_excl) = match assign.lhs {
                        LValue::Whole { .. } => (0, sig.width),
                        LValue::Slice { lo, width, .. } => (lo, lo.saturating_add(width)),
                    };
                    for leaf in split.contained_leaves(lo, hi_excl) {
                        initialized_sinks.insert(leaf.name.clone());
                    }
                } else {
                    initialized_sinks.insert(self.sig_name(sig_id).to_string());
                }
            }
        }
        let comb_block_targets: Vec<BTreeMap<String, CombTargetInfo>> = self
            .module
            .comb_blocks
            .iter()
            .map(|comb| {
                let mut targets = BTreeMap::new();
                self.collect_comb_targets(&comb.stmts, false, &mut targets);
                targets
            })
            .collect();
        for targets in &comb_block_targets {
            initialized_sinks.extend(targets.keys().cloned());
        }

        let async_resets = self.index_async_resets()?;

        // Emit declarations in three phases so internal clock wires are always
        // declared before inverted-clock nodes and register declarations:
        //   1. wire declarations (and initial invalidates)
        //   2. inverted clock helper nodes (`_negclk_*`)
        //   3. register declarations
        let mut wire_decls_buf = String::new();
        let mut clk_nodes_buf = String::new();
        let mut reg_decls_buf = String::new();

        // Declare internal signals (wires, regs, and split leaf wires/regs).
        let signals: Vec<&IrSignal> = self.module.signals.iter().collect();
        for sig in signals {
            if sig.width == 0 {
                continue;
            }
            let sig_loc = self.debug.and_then(|d| d.signal_locs.get(&sig.id));
            let sig_comment = self.signal_comment(sig);
            if let Some(split) = self.split_plan.splits.get(&sig.id).cloned() {
                // If internal wire or reg, declare the assembled wire so reads stay in scope.
                if matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) {
                    let sname = self.sig_name(sig.id);
                    let fty = firrtl_type(&sig.hw_type, sig.width);
                    let suffix = self.fmt_info_comment(sig_loc, sig_comment.as_deref());
                    let _ = writeln!(wire_decls_buf, "    wire {sname} : {fty}{suffix}");
                }
                for leaf in &split.leaves {
                    let lw = leaf.width();
                    let leaf_part = self.emit_comments.then(|| {
                        sig.hw_type
                            .describe_bit_range(leaf.lo, lw)
                            .unwrap_or_else(|| format!("bits [{}:{}]", leaf.hi_excl - 1, leaf.lo))
                    });
                    if split.kind == SignalKind::Reg {
                        let clk_pair = leaf
                            .clock
                            .or_else(|| self.fallback_clock().map(|c| (c, ClockEdge::Posedge)));
                        if let Some((clk_id, edge)) = clk_pair {
                            let clk_expr = self.clock_expr_for(clk_id, edge, &mut clk_nodes_buf);
                            let line = self.reg_decl_line(
                                &async_resets,
                                &leaf.name,
                                &format!("UInt<{lw}>"),
                                &clk_expr,
                                sig.id,
                                leaf.lo,
                                leaf.hi_excl,
                            )?;
                            let suffix = self.fmt_info_comment(sig_loc, leaf_part.as_deref());
                            let _ = writeln!(reg_decls_buf, "{line}{suffix}");
                        } else {
                            let suffix = self.fmt_info_comment(sig_loc, leaf_part.as_deref());
                            let _ = writeln!(
                                wire_decls_buf,
                                "    wire {} : UInt<{lw}>{suffix}",
                                leaf.name
                            );
                            let _ = writeln!(wire_decls_buf, "    invalidate {}", leaf.name);
                        }
                    } else {
                        let suffix = self.fmt_info_comment(sig_loc, leaf_part.as_deref());
                        let _ = writeln!(
                            wire_decls_buf,
                            "    wire {} : UInt<{lw}>{suffix}",
                            leaf.name
                        );
                        if !initialized_sinks.contains(&leaf.name) {
                            let _ = writeln!(wire_decls_buf, "    invalidate {}", leaf.name);
                        }
                    }
                }
                continue;
            }

            let sname = self.sig_name(sig.id).to_string();
            let fty = firrtl_type(&sig.hw_type, sig.width);
            match sig.kind {
                SignalKind::PortInput => {}
                SignalKind::PortOutput => {
                    if !initialized_sinks.contains(&sname) {
                        let _ = writeln!(wire_decls_buf, "    invalidate {sname}");
                    }
                }
                SignalKind::Wire => {
                    let suffix = self.fmt_info_comment(sig_loc, sig_comment.as_deref());
                    let _ = writeln!(wire_decls_buf, "    wire {sname} : {fty}{suffix}");
                    if !initialized_sinks.contains(&sname) {
                        let _ = writeln!(wire_decls_buf, "    invalidate {sname}");
                    }
                }
                SignalKind::Reg => {
                    let clk_pair = self
                        .split_plan
                        .reg_clocks
                        .get(&sig.id)
                        .copied()
                        .or_else(|| self.fallback_clock().map(|c| (c, ClockEdge::Posedge)));
                    if let Some((clk_id, edge)) = clk_pair {
                        let clk_expr = self.clock_expr_for(clk_id, edge, &mut clk_nodes_buf);
                        let line = self.reg_decl_line(
                            &async_resets,
                            &sname,
                            &fty,
                            &clk_expr,
                            sig.id,
                            0,
                            sig.width,
                        )?;
                        let suffix = self.fmt_info_comment(sig_loc, sig_comment.as_deref());
                        let _ = writeln!(reg_decls_buf, "{line}{suffix}");
                    } else {
                        let suffix = self.fmt_info_comment(sig_loc, sig_comment.as_deref());
                        let _ = writeln!(wire_decls_buf, "    wire {sname} : {fty}{suffix}");
                        let _ = writeln!(wire_decls_buf, "    invalidate {sname}");
                    }
                }
            }
        }

        let mut body_buf = String::new();

        // Instances.
        for (inst_idx, inst) in self.module.instances.iter().enumerate() {
            self.emit_instance(inst_idx, inst, &mut body_buf);
        }

        // Continuous assigns.
        for assign in &self.module.assigns {
            self.pending_stmt_loc = self
                .debug
                .and_then(|d| d.assign_locs.get(&assign.lhs.signal()));
            self.emit_assign(assign, &mut body_buf)?;
            self.pending_stmt_loc = None;
        }

        // Combinational blocks (emit invalidate on written wires first).
        for (comb_idx, (comb, written_targets)) in self
            .module
            .comb_blocks
            .iter()
            .zip(comb_block_targets)
            .enumerate()
        {
            self.pending_stmt_loc = self.debug.and_then(|d| d.comb_locs.get(&comb_idx));
            self.emit_comb_block(comb, written_targets, &mut body_buf)?;
            self.pending_stmt_loc = None;
        }

        // Sequential blocks.
        for (seq_idx, seq) in self.module.seq_blocks.iter().enumerate() {
            self.pending_stmt_loc = self.debug.and_then(|d| d.seq_locs.get(&seq_idx));
            self.emit_seq_block(seq, &mut body_buf)?;
            self.pending_stmt_loc = None;
        }

        // Reassemble all split signals via `cat` from MSB leaf to LSB leaf.
        for sig in &self.module.signals {
            if let Some(split) = self.split_plan.splits.get(&sig.id) {
                let sname = self.sig_name(sig.id);
                if self.emit_comments {
                    let _ = writeln!(
                        body_buf,
                        "    ; reassemble {sname} from {} split slices",
                        split.leaves.len()
                    );
                }
                let leaf_names: Vec<&str> = split
                    .leaves
                    .iter()
                    .rev()
                    .map(|l| l.name.as_str())
                    .collect();
                let assembled = fold_cat(&leaf_names);
                if matches!(sig.hw_type, HwType::Clock) {
                    let _ = writeln!(body_buf, "    connect {sname}, asClock({assembled})");
                } else {
                    let _ = writeln!(body_buf, "    connect {sname}, {assembled}");
                }
            }
        }

        if wire_decls_buf.is_empty()
            && clk_nodes_buf.is_empty()
            && reg_decls_buf.is_empty()
            && body_buf.is_empty()
        {
            let _ = writeln!(out, "    skip");
        } else {
            out.push_str(&wire_decls_buf);
            out.push_str(&clk_nodes_buf);
            out.push_str(&reg_decls_buf);
            out.push_str(&body_buf);
        }

        Ok(())
    }

    fn emit_instance(&self, inst_idx: usize, inst: &IrInstance, out: &mut String) {
        let child_mod_name = self
            .mod_names
            .get(&inst.module)
            .map(String::as_str)
            .unwrap_or("unknown_mod");
        let child_mod = self.design.module(inst.module);
        let child_ports = self.child_port_names.get(&inst.module);
        let inst_name = self
            .inst_names
            .get(inst_idx)
            .map(String::as_str)
            .unwrap_or("_inst");
        let inst_loc = self.debug.and_then(|d| d.instance_locs.get(&inst.name));
        let suffix = self.fmt_info_comment(inst_loc, None);
        let _ = writeln!(out, "    inst {inst_name} of {child_mod_name}{suffix}");

        for (port_name, parent_sig_id) in &inst.connections {
            let Some(parent_sig) = self.sig_map.get(parent_sig_id) else {
                continue;
            };
            if parent_sig.width == 0 {
                continue;
            }
            let Some(cm) = child_mod else {
                continue;
            };
            let Some(cp) = cm.port_by_name(port_name) else {
                continue;
            };
            let child_port_ident = child_ports
                .and_then(|pm| pm.get(port_name))
                .cloned()
                .unwrap_or_else(|| sanitize_ident(port_name));
            let parent_ident = self.sig_name(*parent_sig_id);
            let child_is_clock = cm
                .signal(cp.signal)
                .is_some_and(|s| matches!(s.hw_type, HwType::Clock));
            let parent_is_clock = matches!(parent_sig.hw_type, HwType::Clock);

            match cp.dir {
                PortDir::Input => {
                    let rhs = match (parent_is_clock, child_is_clock) {
                        (true, false) => format!("asUInt({parent_ident})"),
                        (false, true) => format!("asClock({parent_ident})"),
                        _ => parent_ident.to_string(),
                    };
                    let _ = writeln!(out, "    connect {inst_name}.{child_port_ident}, {rhs}");
                }
                PortDir::Output => {
                    let rhs = match (child_is_clock, parent_is_clock) {
                        (true, false) => format!("asUInt({inst_name}.{child_port_ident})"),
                        (false, true) => format!("asClock({inst_name}.{child_port_ident})"),
                        _ => format!("{inst_name}.{child_port_ident}"),
                    };
                    let _ = writeln!(out, "    connect {parent_ident}, {rhs}");
                }
            }
        }
    }

    fn emit_assign(&mut self, assign: &IrAssign, out: &mut String) -> Result<(), FirrtlError> {
        self.emit_lvalue_connect(&assign.lhs, &assign.rhs, 2, out)
    }

    fn emit_comb_block(
        &mut self,
        block: &IrCombBlock,
        written_targets: BTreeMap<String, CombTargetInfo>,
        out: &mut String,
    ) -> Result<(), FirrtlError> {
        if self.emit_comments
            && (!written_targets.is_empty() || !block.stmts.is_empty())
            && let Some(name) = block.name.as_deref()
            && name != "comb"
        {
            let _ = writeln!(out, "    ; comb: {name}");
        }
        for (target, info) in written_targets {
            if info.zero_init {
                if info.is_clock {
                    let _ = writeln!(out, "    connect {target}, asClock(UInt<1>(0))");
                } else {
                    let _ = writeln!(out, "    connect {target}, UInt<{}>(0)", info.width);
                }
            } else {
                let _ = writeln!(out, "    invalidate {target}");
            }
        }
        self.emit_stmts(&block.stmts, 2, out)
    }

    fn emit_seq_block(&mut self, block: &IrSeqBlock, out: &mut String) -> Result<(), FirrtlError> {
        match &block.reset {
            // A synchronous reset is ordinary logic sampled on the clock edge.
            Some(reset) if reset.kind == IrResetKind::Sync => {
                let width = self.sig_map.get(&reset.signal).map_or(1, |s| s.width);
                let cond = Expr::Signal {
                    id: reset.signal,
                    width,
                };
                self.emit_if(&cond, &reset.stmts, &block.stmts, 2, out)
            }
            // Asynchronous resets are declared on the registers (`regreset`).
            _ => self.emit_stmts(&block.stmts, 2, out),
        }
    }

    fn validate_bit_const(&self, c: &BitConst) -> Result<(), FirrtlError> {
        if !c.bits.bytes().all(|b| b == b'0' || b == b'1') {
            return Err(FirrtlError::InvalidIr(format!(
                "module '{}': non-binary BitConst \"{}\"",
                self.module.name, c.bits
            )));
        }
        if c.bits.len() != c.width as usize {
            return Err(FirrtlError::InvalidIr(format!(
                "module '{}': BitConst width {} does not match bit string length {}",
                self.module.name,
                c.width,
                c.bits.len()
            )));
        }
        Ok(())
    }

    fn index_async_resets(
        &self,
    ) -> Result<HashMap<SignalId, AsyncResetEntries<'a>>, FirrtlError> {
        let mut map: HashMap<SignalId, AsyncResetEntries<'a>> = HashMap::new();
        for block in &self.module.seq_blocks {
            let Some(reset) = &block.reset else { continue };
            if reset.kind != IrResetKind::Async {
                continue;
            }
            for stmt in &reset.stmts {
                let Stmt::Assign {
                    lhs,
                    rhs: Expr::Const(c),
                } = stmt
                else {
                    continue;
                };
                self.validate_bit_const(c)?;
                let sig = lhs.signal();
                let (rlo, rw) = match lhs {
                    LValue::Whole { .. } => (0, c.width),
                    LValue::Slice { lo, width, .. } => {
                        if *width != c.width {
                            return Err(FirrtlError::InvalidIr(format!(
                                "module '{}': async reset slice width {} does not match BitConst width {}",
                                self.module.name, width, c.width
                            )));
                        }
                        (*lo, *width)
                    }
                };
                let rhi = rlo.checked_add(rw).ok_or_else(|| {
                    FirrtlError::InvalidIr(format!(
                        "module '{}': async reset bit range [{rlo}, {rlo}+{rw}) overflows u32",
                        self.module.name
                    ))
                })?;
                map.entry(sig)
                    .or_insert_with(|| AsyncResetEntries {
                        entries: Vec::new(),
                        disjoint_sorted: false,
                    })
                    .entries
                    .push(AsyncResetEntry {
                        reset_signal: reset.signal,
                        rlo,
                        rhi,
                        bits: c,
                    });
            }
        }

        for group in map.values_mut() {
            if group.entries.len() > 1 {
                let mut sorted: Vec<&AsyncResetEntry<'a>> = group.entries.iter().collect();
                sorted.sort_by_key(|e| (e.rlo, e.rhi));
                if sorted.windows(2).all(|w| w[0].rhi <= w[1].rlo) {
                    group.entries.sort_by_key(|e| (e.rlo, e.rhi));
                    group.disjoint_sorted = true;
                }
            }
        }

        Ok(map)
    }

    /// For a register (or split leaf) covering bits `[lo, hi)` of `sig`, returns the async reset
    /// signal and init value if an async reset assigns all of those bits.
    fn async_reset_init(
        &self,
        async_resets: &HashMap<SignalId, AsyncResetEntries<'a>>,
        sig: SignalId,
        lo: u32,
        hi: u32,
    ) -> Result<Option<(SignalId, BitConst)>, FirrtlError> {
        let Some(group) = async_resets.get(&sig) else {
            return Ok(None);
        };
        let slice_entry =
            |e: &AsyncResetEntry<'a>| -> Result<Option<(SignalId, BitConst)>, FirrtlError> {
                if e.rlo <= lo && hi <= e.rhi {
                    // `bits` is MSB-first; take bits [lo - rlo, hi - rlo) of the constant.
                    let n = e.bits.width;
                    let hi_off = hi - e.rlo;
                    let lo_off = lo - e.rlo;
                    let from = n.checked_sub(hi_off).ok_or_else(|| {
                        FirrtlError::InvalidIr(format!(
                            "module '{}': async reset slice bounds [{lo}, {hi}) exceed BitConst width {n}",
                            self.module.name
                        ))
                    })? as usize;
                    let to = n.checked_sub(lo_off).ok_or_else(|| {
                        FirrtlError::InvalidIr(format!(
                            "module '{}': async reset slice bounds [{lo}, {hi}) exceed BitConst width {n}",
                            self.module.name
                        ))
                    })? as usize;
                    if from > to || to > e.bits.bits.len() {
                        return Err(FirrtlError::InvalidIr(format!(
                            "module '{}': async reset slice indices {from}..{to} out of bounds for len {}",
                            self.module.name,
                            e.bits.bits.len()
                        )));
                    }
                    return Ok(Some((
                        e.reset_signal,
                        BitConst {
                            width: hi - lo,
                            bits: e.bits.bits[from..to].to_string(),
                        },
                    )));
                }
                Ok(None)
            };

        if group.disjoint_sorted {
            let idx = group.entries.partition_point(|e| e.rhi <= lo);
            if let Some(e) = group.entries.get(idx) {
                return slice_entry(e);
            }
            return Ok(None);
        }
        for e in &group.entries {
            if let Some(res) = slice_entry(e)? {
                return Ok(Some(res));
            }
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn reg_decl_line(
        &self,
        async_resets: &HashMap<SignalId, AsyncResetEntries<'a>>,
        name: &str,
        fty: &str,
        clk_expr: &str,
        sig: SignalId,
        lo: u32,
        hi: u32,
    ) -> Result<String, FirrtlError> {
        match self.async_reset_init(async_resets, sig, lo, hi)? {
            Some((rst, init)) => {
                let rst_name = self.sig_name(rst);
                let init_s = self.format_bit_const(&init)?;
                Ok(format!(
                    "    regreset {name} : {fty}, {clk_expr}, asAsyncReset({rst_name}), {init_s}"
                ))
            }
            None => Ok(format!("    reg {name} : {fty}, {clk_expr}")),
        }
    }

    fn collect_comb_targets(
        &self,
        stmts: &[Stmt],
        needs_zero_init: bool,
        targets: &mut BTreeMap<String, CombTargetInfo>,
    ) {
        for stmt in stmts {
            match stmt {
                Stmt::Assign { lhs, .. } => {
                    let sig_id = lhs.signal();
                    let Some(sig) = self.sig_map.get(&sig_id) else {
                        continue;
                    };
                    if sig.width == 0 {
                        continue;
                    }
                    if let Some(split) = self.split_plan.splits.get(&sig_id) {
                        let (lo, hi_excl) = match lhs {
                            LValue::Whole { .. } => (0, sig.width),
                            LValue::Slice { lo, width, .. } => (*lo, lo.saturating_add(*width)),
                        };
                        for leaf in split.contained_leaves(lo, hi_excl) {
                            targets
                                .entry(leaf.name.clone())
                                .and_modify(|e| e.zero_init |= needs_zero_init)
                                .or_insert(CombTargetInfo {
                                    width: leaf.width(),
                                    is_clock: false,
                                    zero_init: needs_zero_init,
                                });
                        }
                    } else {
                        let name = self.sig_name(sig_id).to_string();
                        targets
                            .entry(name)
                            .and_modify(|e| e.zero_init |= needs_zero_init)
                            .or_insert(CombTargetInfo {
                                width: sig.width,
                                is_clock: matches!(sig.hw_type, HwType::Clock),
                                zero_init: needs_zero_init,
                            });
                    }
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    if needs_zero_init || else_stmts.is_empty() {
                        self.collect_comb_targets(then_stmts, true, targets);
                        self.collect_comb_targets(else_stmts, true, targets);
                    } else {
                        let mut then_targets = BTreeMap::new();
                        let mut else_targets = BTreeMap::new();
                        self.collect_comb_targets(then_stmts, false, &mut then_targets);
                        self.collect_comb_targets(else_stmts, false, &mut else_targets);
                        for (name, mut info) in then_targets {
                            if let Some(else_info) = else_targets.remove(&name) {
                                info.zero_init |= else_info.zero_init;
                            } else {
                                info.zero_init = true;
                            }
                            targets
                                .entry(name)
                                .and_modify(|e| e.zero_init |= info.zero_init)
                                .or_insert(info);
                        }
                        for (name, mut info) in else_targets {
                            info.zero_init = true;
                            targets
                                .entry(name)
                                .and_modify(|e| e.zero_init |= info.zero_init)
                                .or_insert(info);
                        }
                    }
                }
                Stmt::Case { items, default, .. } => {
                    // Pre-initialize targets not definitely assigned across every branch
                    // with deterministic 0 (matching neo-sv), while allowing full `case`
                    // constructs with `default` that assign a target in every arm to skip `0`.
                    if needs_zero_init || default.is_empty() {
                        for item in items {
                            self.collect_comb_targets(&item.stmts, true, targets);
                        }
                        self.collect_comb_targets(default, true, targets);
                    } else {
                        let mut branch_maps: Vec<BTreeMap<String, CombTargetInfo>> =
                            Vec::with_capacity(items.len() + 1);
                        for item in items {
                            let mut m = BTreeMap::new();
                            self.collect_comb_targets(&item.stmts, false, &mut m);
                            branch_maps.push(m);
                        }
                        let mut def_map = BTreeMap::new();
                        self.collect_comb_targets(default, false, &mut def_map);
                        branch_maps.push(def_map);

                        let mut all_info: BTreeMap<String, CombTargetInfo> = BTreeMap::new();
                        for m in &branch_maps {
                            for (name, info) in m {
                                all_info
                                    .entry(name.clone())
                                    .or_insert_with(|| info.clone());
                            }
                        }
                        for (name, mut info) in all_info {
                            let all_assigned = branch_maps.iter().all(|m| m.contains_key(&name));
                            if all_assigned {
                                info.zero_init = branch_maps
                                    .iter()
                                    .any(|m| m.get(&name).is_some_and(|i| i.zero_init));
                            } else {
                                info.zero_init = true;
                            }
                            targets
                                .entry(name)
                                .and_modify(|e| e.zero_init |= info.zero_init)
                                .or_insert(info);
                        }
                    }
                }
            }
        }
    }

    fn emit_stmts(
        &mut self,
        stmts: &[Stmt],
        indent: usize,
        out: &mut String,
    ) -> Result<(), FirrtlError> {
        let mut i = 0;
        while i < stmts.len() {
            if let Some((consumed, idx_expr, arms)) = match_decoded_if_run(&stmts[i..]) {
                let idx_s = self.lower_expr_node_if_complex(idx_expr, "_idx_", indent, out)?;
                let idx_w = idx_expr.width();
                for (arm_idx, (val, body)) in arms.into_iter().enumerate() {
                    push_indent(out, indent);
                    let kw = if arm_idx == 0 { "when" } else { "else when" };
                    let _ = writeln!(out, "{kw} eq({idx_s}, UInt<{idx_w}>({val})) :");
                    let body_start = out.len();
                    self.emit_stmts(body, indent + 1, out)?;
                    if out.len() == body_start {
                        push_indent(out, indent + 1);
                        out.push_str("skip\n");
                    }
                }
                i += consumed;
                continue;
            }
            self.emit_stmt(&stmts[i], indent, out)?;
            i += 1;
        }
        Ok(())
    }

    fn emit_if(
        &mut self,
        cond: &Expr,
        then_stmts: &[Stmt],
        else_stmts: &[Stmt],
        indent: usize,
        out: &mut String,
    ) -> Result<(), FirrtlError> {
        let mut cur_indent = indent;
        let cond_s = self.lower_expr(cond, cur_indent, out)?;
        let header_loc = self.pending_stmt_loc.take();
        let header_suffix = self.fmt_info_comment(header_loc, None);
        push_indent(out, cur_indent);
        let _ = writeln!(out, "when {cond_s} :{header_suffix}");
        let mut cur_then = then_stmts;
        let mut cur_else = else_stmts;

        loop {
            let then_start = out.len();
            self.emit_stmts(cur_then, cur_indent + 1, out)?;
            if out.len() == then_start {
                push_indent(out, cur_indent + 1);
                out.push_str("skip\n");
            }
            if cur_else.is_empty() {
                break;
            }
            if let [Stmt::If {
                cond: next_cond,
                then_stmts: next_then,
                else_stmts: next_else,
            }] = cur_else
            {
                let mut prep = String::new();
                let next_cond_s = self.lower_expr(next_cond, cur_indent + 1, &mut prep)?;
                if prep.is_empty() {
                    push_indent(out, cur_indent);
                    let _ = writeln!(out, "else when {next_cond_s} :");
                    cur_then = next_then;
                    cur_else = next_else;
                } else {
                    push_indent(out, cur_indent);
                    out.push_str("else :\n");
                    out.push_str(&prep);
                    cur_indent += 1;
                    push_indent(out, cur_indent);
                    let _ = writeln!(out, "when {next_cond_s} :");
                    cur_then = next_then;
                    cur_else = next_else;
                }
            } else {
                push_indent(out, cur_indent);
                out.push_str("else :\n");
                let else_start = out.len();
                self.emit_stmts(cur_else, cur_indent + 1, out)?;
                if out.len() == else_start {
                    push_indent(out, cur_indent + 1);
                    out.push_str("skip\n");
                }
                break;
            }
        }
        Ok(())
    }

    fn emit_1bit_case(
        &mut self,
        scrutinee: &Expr,
        items: &[neo_ir::CaseItem],
        default: &[Stmt],
        indent: usize,
        out: &mut String,
    ) -> Result<bool, FirrtlError> {
        if scrutinee.width() != 1 || items.is_empty() || items.len() > 2 {
            return Ok(false);
        }
        let mut arm_true: Option<&[Stmt]> = None;
        let mut arm_false: Option<&[Stmt]> = None;
        for item in items {
            if item.patterns.len() != 1 {
                return Ok(false);
            }
            match item.patterns[0].as_u128() {
                Some(1) if arm_true.is_none() => arm_true = Some(&item.stmts),
                Some(0) if arm_false.is_none() => arm_false = Some(&item.stmts),
                _ => return Ok(false),
            }
        }
        let on_true = arm_true.unwrap_or(default);
        let on_false = arm_false.unwrap_or(default);
        if on_true.is_empty() && on_false.is_empty() {
            return Ok(true);
        }
        let opt_tags = self.emit_comments.then(|| {
            if matches!(
                self.resolve_expr_hw_type(scrutinee),
                Some(HwType::Union { name, .. }) if name == "Option"
            ) {
                Some(("Option::Valid", "Option::Invalid"))
            } else {
                None
            }
        }).flatten();
        if let Some((t_note, f_note)) = opt_tags {
            let neg = on_true.is_empty();
            let first_loc = self.pending_stmt_loc.take();
            if neg {
                let neg_cond = Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(scrutinee.clone()),
                    width: 1,
                };
                let cs = self.lower_expr(&neg_cond, indent, out)?;
                let suffix = self.fmt_info_comment(first_loc, Some(f_note));
                push_indent(out, indent);
                let _ = writeln!(out, "when {cs} :{suffix}");
                let s0 = out.len();
                self.emit_stmts(on_false, indent + 1, out)?;
                if out.len() == s0 {
                    push_indent(out, indent + 1);
                    out.push_str("skip\n");
                }
            } else {
                let cs = self.lower_expr(scrutinee, indent, out)?;
                let suffix = self.fmt_info_comment(first_loc, Some(t_note));
                push_indent(out, indent);
                let _ = writeln!(out, "when {cs} :{suffix}");
                let s0 = out.len();
                self.emit_stmts(on_true, indent + 1, out)?;
                if out.len() == s0 {
                    push_indent(out, indent + 1);
                    out.push_str("skip\n");
                }
                if !on_false.is_empty() {
                    let else_suffix = self.fmt_info_comment(None, Some(f_note));
                    push_indent(out, indent);
                    let _ = writeln!(out, "else :{else_suffix}");
                    let s1 = out.len();
                    self.emit_stmts(on_false, indent + 1, out)?;
                    if out.len() == s1 {
                        push_indent(out, indent + 1);
                        out.push_str("skip\n");
                    }
                }
            }
            return Ok(true);
        }
        if on_true.is_empty() {
            let neg_cond = Expr::Unary {
                op: UnaryOp::LogNot,
                operand: Box::new(scrutinee.clone()),
                width: 1,
            };
            self.emit_if(&neg_cond, on_false, &[], indent, out)?;
            return Ok(true);
        }
        self.emit_if(scrutinee, on_true, on_false, indent, out)?;
        Ok(true)
    }

    fn emit_stmt(&mut self, stmt: &Stmt, indent: usize, out: &mut String) -> Result<(), FirrtlError> {
        match stmt {
            Stmt::Assign { lhs, rhs } => self.emit_lvalue_connect(lhs, rhs, indent, out),
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => self.emit_if(cond, then_stmts, else_stmts, indent, out),
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                if self.emit_1bit_case(scrutinee, items, default, indent, out)? {
                    return Ok(());
                }
                let scr_s = self.lower_expr_node_if_complex(scrutinee, "_case_", indent, out)?;
                self.emit_case_chain(scrutinee, &scr_s, items, default, indent, out)
            }
        }
    }

    fn emit_case_chain(
        &mut self,
        scrutinee: &Expr,
        scr_s: &str,
        items: &[neo_ir::CaseItem],
        default: &[Stmt],
        indent: usize,
        out: &mut String,
    ) -> Result<(), FirrtlError> {
        if items.is_empty() {
            return self.emit_stmts(default, indent, out);
        }

        let masked_pats = self
            .emit_comments
            .then(|| self.find_masked_case_patterns(items))
            .flatten();
        let scr_ty = self
            .emit_comments
            .then(|| self.resolve_expr_hw_type(scrutinee))
            .flatten();

        for (idx, item) in items.iter().enumerate() {
            let cond = if item.patterns.is_empty() {
                "UInt<1>(0)".to_string()
            } else {
                let mut acc = String::new();
                for (p_idx, pat) in item.patterns.iter().enumerate() {
                    let pat_s = self.format_bit_const(pat)?;
                    if p_idx == 0 {
                        let _ = write!(acc, "eq({scr_s}, {pat_s})");
                    } else {
                        acc = format!("or({acc}, eq({scr_s}, {pat_s}))");
                    }
                }
                acc
            };

            let arm_comment = if let Some(ps) = masked_pats {
                let one_pos = item
                    .patterns
                    .first()
                    .and_then(|p| p.bits.chars().position(|c| c == '1'))
                    .unwrap_or(idx);
                ps.get(one_pos).map(|p| format!("pattern: {p}"))
            } else if let Some(ty) = scr_ty {
                let names: Vec<String> = item
                    .patterns
                    .iter()
                    .filter_map(|pat| describe_firrtl_const_for_type(ty, pat))
                    .collect();
                if names.is_empty() {
                    None
                } else {
                    Some(names.join(", "))
                }
            } else {
                None
            };

            let header_loc = self.pending_stmt_loc.take();
            let suffix = self.fmt_info_comment(header_loc, arm_comment.as_deref());
            push_indent(out, indent);
            let kw = if idx == 0 { "when" } else { "else when" };
            let _ = writeln!(out, "{kw} {cond} :{suffix}");
            let arm_start = out.len();
            self.emit_stmts(&item.stmts, indent + 1, out)?;
            if out.len() == arm_start {
                push_indent(out, indent + 1);
                out.push_str("skip\n");
            }
        }
        if !default.is_empty() {
            push_indent(out, indent);
            out.push_str("else :\n");
            let def_start = out.len();
            self.emit_stmts(default, indent + 1, out)?;
            if out.len() == def_start {
                push_indent(out, indent + 1);
                out.push_str("skip\n");
            }
        }
        Ok(())
    }

    fn emit_lvalue_connect(
        &mut self,
        lhs: &LValue,
        rhs: &Expr,
        indent: usize,
        out: &mut String,
    ) -> Result<(), FirrtlError> {
        let sig_id = lhs.signal();
        let Some(&sig) = self.sig_map.get(&sig_id) else {
            return Err(FirrtlError::InvalidIr(format!(
                "unknown SignalId({}) in lvalue",
                sig_id.0
            )));
        };
        let sig_width = sig.width;
        let sig_is_clock = matches!(sig.hw_type, HwType::Clock);
        if sig_width == 0 || rhs.width() == 0 {
            return Ok(());
        }

        if let Some(split) = self.split_plan.splits.get(&sig_id) {
            let (lo, hi_excl) = match lhs {
                LValue::Whole { .. } => (0, sig_width),
                LValue::Slice { lo, width, .. } => (*lo, lo.saturating_add(*width)),
            };
            let covered = split.contained_leaves(lo, hi_excl);
            let comment = self.format_connect_comment(lhs, rhs);

            if covered.len() == 1 && covered[0].lo == lo && covered[0].hi_excl == hi_excl {
                let leaf_name = covered[0].name.clone();
                let rhs_s = self.lower_expr(rhs, indent, out)?;
                let stmt_loc = self.pending_stmt_loc.take();
                let suffix = self.fmt_info_comment(stmt_loc, comment.as_deref());
                push_indent(out, indent);
                let _ = writeln!(out, "connect {leaf_name}, {rhs_s}{suffix}");
            } else if !covered.is_empty() {
                let covered: Vec<(String, u32, u32)> = covered
                    .iter()
                    .map(|l| (l.name.clone(), l.lo, l.hi_excl))
                    .collect();
                let rhs_val = self.lower_expr_node_if_complex(rhs, "_rhs_", indent, out)?;
                let stmt_loc = self.pending_stmt_loc.take();
                for (leaf_name, leaf_lo, leaf_hi_excl) in covered {
                    let rel_lo = leaf_lo - lo;
                    let rel_hi = leaf_hi_excl - 1 - lo;
                    let suffix = self.fmt_info_comment(stmt_loc, comment.as_deref());
                    push_indent(out, indent);
                    let _ = writeln!(
                        out,
                        "connect {leaf_name}, bits({rhs_val}, {rel_hi}, {rel_lo}){suffix}"
                    );
                }
            }
            return Ok(());
        }

        let target = self.sig_name(sig_id).to_string();
        let comment = self.format_connect_comment(lhs, rhs);
        let rhs_s = self.lower_expr(rhs, indent, out)?;
        let stmt_loc = self.pending_stmt_loc.take();
        let suffix = self.fmt_info_comment(stmt_loc, comment.as_deref());
        push_indent(out, indent);
        if sig_is_clock {
            let _ = writeln!(out, "connect {target}, asClock({rhs_s}){suffix}");
        } else {
            let _ = writeln!(out, "connect {target}, {rhs_s}{suffix}");
        }
        Ok(())
    }

    fn lower_expr_node_if_complex(
        &mut self,
        expr: &Expr,
        prefix: &str,
        indent: usize,
        out: &mut String,
    ) -> Result<String, FirrtlError> {
        let rendered = self.lower_expr(expr, indent, out)?;
        if matches!(expr, Expr::Signal { .. } | Expr::Const(_)) {
            return Ok(rendered);
        }
        let node_name = self.fresh_node(prefix);
        push_indent(out, indent);
        let _ = writeln!(out, "node {node_name} = {rendered}");
        Ok(node_name)
    }

    fn format_bit_const(&self, c: &BitConst) -> Result<String, FirrtlError> {
        self.validate_bit_const(c)?;
        if c.width == 0 {
            return Ok("UInt<1>(0)".to_string());
        }

        // Use concise decimal when it fits in u64, otherwise 0h<hex>.
        if c.bits.len() <= 64 {
            let val = u64::from_str_radix(&c.bits, 2).unwrap_or(0);
            Ok(format!("UInt<{}>({val})", c.width))
        } else {
            let hex = bin_to_hex(&c.bits);
            Ok(format!("UInt<{}>(0h{hex})", c.width))
        }
    }

    fn lower_expr(
        &mut self,
        expr: &Expr,
        indent: usize,
        out: &mut String,
    ) -> Result<String, FirrtlError> {
        let w = expr.width();
        if w == 0 {
            return Ok("UInt<1>(0)".to_string());
        }
        if matches!(expr, Expr::Const(_) | Expr::Signal { .. }) {
            return self.lower_expr_inner(expr, indent, out);
        }
        self.expr_depth += 1;
        let depth = self.expr_depth;
        let res = self.lower_expr_inner(expr, indent, out);
        self.expr_depth -= 1;
        let rendered = res?;
        // Periodically hoist deep subexpressions into `node` bindings so FIRRTL trees stay shallow
        // and `firtool` never hits recursion limits on long combinational chains.
        if depth > 0 && depth.is_multiple_of(12) {
            let node_name = self.fresh_node("_e_");
            push_indent(out, indent);
            let _ = writeln!(out, "node {node_name} = {rendered}");
            Ok(node_name)
        } else {
            Ok(rendered)
        }
    }

    fn lower_expr_inner(
        &mut self,
        expr: &Expr,
        indent: usize,
        out: &mut String,
    ) -> Result<String, FirrtlError> {
        match expr {
            Expr::Const(c) => self.format_bit_const(c),
            Expr::Signal { id, .. } => {
                let name = self.sig_name(*id);
                let is_clk = self
                    .sig_map
                    .get(id)
                    .is_some_and(|s| matches!(s.hw_type, HwType::Clock));
                if is_clk {
                    Ok(format!("asUInt({name})"))
                } else {
                    Ok(name.to_string())
                }
            }
            Expr::Unary { op, operand, .. } => {
                let ow = operand.width();
                if ow == 0 {
                    return Ok(match op {
                        UnaryOp::LogNot | UnaryOp::RedAnd => "UInt<1>(1)".to_string(),
                        UnaryOp::RedOr | UnaryOp::RedXor | UnaryOp::BitNot => {
                            "UInt<1>(0)".to_string()
                        }
                    });
                }
                let x = self.lower_expr(operand, indent, out)?;
                Ok(match op {
                    UnaryOp::BitNot => format!("not({x})"),
                    UnaryOp::LogNot => format!("eq({x}, UInt<{ow}>(0))"),
                    UnaryOp::RedAnd => format!("andr({x})"),
                    UnaryOp::RedOr => format!("orr({x})"),
                    UnaryOp::RedXor => format!("xorr({x})"),
                })
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                let lw = lhs.width();
                let rw = rhs.width();
                if lw == 0 {
                    return Ok(match op {
                        BinaryOp::Eq
                        | BinaryOp::ULte
                        | BinaryOp::UGte
                        | BinaryOp::SLte
                        | BinaryOp::SGte => "UInt<1>(1)".to_string(),
                        _ => "UInt<1>(0)".to_string(),
                    });
                }
                if matches!(op, BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr) && rw == 0 {
                    return self.lower_expr(lhs, indent, out);
                }

                let a = self.lower_expr(lhs, indent, out)?;
                if *op == BinaryOp::Shl {
                    return self.lower_shl(a, *width, rhs, indent, out);
                }
                let b = self.lower_expr(rhs, indent, out)?;

                Ok(match op {
                    BinaryOp::BitAnd => format!("and({a}, {b})"),
                    BinaryOp::BitOr => format!("or({a}, {b})"),
                    BinaryOp::BitXor => format!("xor({a}, {b})"),
                    BinaryOp::Add => format!("tail(add({a}, {b}), 1)"),
                    BinaryOp::Sub => format!("tail(sub({a}, {b}), 1)"),
                    BinaryOp::Mul => format!("bits(mul({a}, {b}), {}, 0)", width - 1),
                    BinaryOp::Div => format!("div({a}, {b})"),
                    BinaryOp::Rem => format!("rem({a}, {b})"),
                    BinaryOp::LShr => format!("dshr({a}, {b})"),
                    BinaryOp::AShr => format!("asUInt(dshr(asSInt({a}), {b}))"),
                    BinaryOp::Eq => format!("eq({a}, {b})"),
                    BinaryOp::Neq => format!("neq({a}, {b})"),
                    BinaryOp::ULt => format!("lt({a}, {b})"),
                    BinaryOp::ULte => format!("leq({a}, {b})"),
                    BinaryOp::UGt => format!("gt({a}, {b})"),
                    BinaryOp::UGte => format!("geq({a}, {b})"),
                    BinaryOp::SLt => format!("lt(asSInt({a}), asSInt({b}))"),
                    BinaryOp::SLte => format!("leq(asSInt({a}), asSInt({b}))"),
                    BinaryOp::SGt => format!("gt(asSInt({a}), asSInt({b}))"),
                    BinaryOp::SGte => format!("geq(asSInt({a}), asSInt({b}))"),
                    BinaryOp::Shl => unreachable!(),
                })
            }
            Expr::Slice { operand, hi, lo } => {
                if let Some((sig_id, abs_lo, abs_hi)) = self.peel_split_signal_slice(expr) {
                    let split = &self.split_plan.splits[&sig_id];
                    let mut parts = Vec::new();
                    for leaf in split.overlapping_leaves(abs_lo, abs_hi).iter().rev() {
                        let seg_lo = abs_lo.max(leaf.lo);
                        let seg_hi_excl = abs_hi.saturating_add(1).min(leaf.hi_excl);
                        let rel_lo = seg_lo - leaf.lo;
                        let rel_hi = seg_hi_excl - 1 - leaf.lo;
                        if rel_lo == 0 && rel_hi + 1 == leaf.width() {
                            parts.push(leaf.name.clone());
                        } else {
                            parts.push(format!("bits({}, {rel_hi}, {rel_lo})", leaf.name));
                        }
                    }
                    return Ok(fold_cat(&parts));
                }
                let ow = operand.width();
                let x = self.lower_expr(operand, indent, out)?;
                if *lo == 0 && *hi + 1 == ow {
                    Ok(x)
                } else {
                    Ok(format!("bits({x}, {hi}, {lo})"))
                }
            }
            Expr::Concat { parts, .. } => {
                let mut rendered = Vec::new();
                for p in parts {
                    if p.width() > 0 {
                        rendered.push(self.lower_expr(p, indent, out)?);
                    }
                }
                Ok(fold_cat(&rendered))
            }
            Expr::Repeat { operand, count, .. } => {
                if *count == 0 {
                    return Ok("UInt<1>(0)".to_string());
                }
                let x = if *count > 1 {
                    self.lower_expr_node_if_complex(operand, "_rep_", indent, out)?
                } else {
                    self.lower_expr(operand, indent, out)?
                };
                if *count == 1 {
                    return Ok(x);
                }
                let n = *count as usize;
                let cap = x
                    .len()
                    .saturating_mul(n)
                    .saturating_add(n.saturating_sub(1).saturating_mul(7));
                let mut out_rep = String::with_capacity(cap);
                write_fold_repeat(&x, *count, &mut out_rep);
                Ok(out_rep)
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                if ow == 0 {
                    Ok(format!("UInt<{width}>(0)"))
                } else if ow == *width {
                    self.lower_expr(operand, indent, out)
                } else {
                    let x = self.lower_expr(operand, indent, out)?;
                    Ok(format!("pad({x}, {width})"))
                }
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                if ow == 0 {
                    Ok(format!("UInt<{width}>(0)"))
                } else if ow == *width {
                    self.lower_expr(operand, indent, out)
                } else {
                    let x = self.lower_expr(operand, indent, out)?;
                    Ok(format!("asUInt(pad(asSInt({x}), {width}))"))
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                if matches!(else_val.as_ref(), Expr::Mux { .. }) {
                    let mut arms: Vec<(&Expr, &Expr)> = vec![(cond.as_ref(), then_val.as_ref())];
                    let mut cur = else_val.as_ref();
                    while let Expr::Mux {
                        cond: nc,
                        then_val: nt,
                        else_val: ne,
                        ..
                    } = cur
                    {
                        arms.push((nc.as_ref(), nt.as_ref()));
                        cur = ne.as_ref();
                    }
                    let mut rendered_arms = Vec::with_capacity(arms.len());
                    for (ac, at) in arms {
                        let cs = self.lower_expr(ac, indent, out)?;
                        let ts = self.lower_expr(at, indent, out)?;
                        rendered_arms.push((cs, ts));
                    }
                    let mut acc = self.lower_expr(cur, indent, out)?;
                    for (idx, (c, t)) in rendered_arms.into_iter().enumerate().rev() {
                        let rendered = format!("mux({c}, {t}, {acc})");
                        if idx > 0 && (self.expr_depth + idx).is_multiple_of(12) {
                            let node_name = self.fresh_node("_e_");
                            push_indent(out, indent);
                            let _ = writeln!(out, "node {node_name} = {rendered}");
                            acc = node_name;
                        } else {
                            acc = rendered;
                        }
                    }
                    Ok(acc)
                } else {
                    let c = self.lower_expr(cond, indent, out)?;
                    let t = self.lower_expr(then_val, indent, out)?;
                    let e = self.lower_expr(else_val, indent, out)?;
                    Ok(format!("mux({c}, {t}, {e})"))
                }
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => {
                let idx = self.lower_expr_node_if_complex(index, "_idx_", indent, out)?;
                let idx_w = index.width();
                let mut rendered = Vec::with_capacity(elements.len());
                for elem in elements {
                    rendered.push(self.lower_expr(elem, indent, out)?);
                }
                if rendered.is_empty() {
                    return Ok(format!("UInt<{width}>(0)"));
                }
                let in_range_tree =
                    self.build_balanced_select_mux(&idx, idx_w, &rendered, 0, indent, out);
                let total_slots = if idx_w >= 32 {
                    u64::MAX
                } else {
                    1u64 << idx_w
                };
                if *default_zero && (rendered.len() as u64) < total_slots {
                    Ok(format!(
                        "mux(lt({idx}, UInt<{idx_w}>({})), {in_range_tree}, UInt<{width}>(0))",
                        rendered.len()
                    ))
                } else {
                    Ok(in_range_tree)
                }
            }
        }
    }

    /// Emits a balanced binary `mux` tree over `elems[0..]` (covering indices `base..base+elems.len()`),
    /// hoisting intermediate nodes so `firtool` never sees deep linear mux chains.
    fn build_balanced_select_mux(
        &mut self,
        idx: &str,
        idx_w: u32,
        elems: &[String],
        base: usize,
        indent: usize,
        out: &mut String,
    ) -> String {
        if elems.len() == 1 {
            return elems[0].clone();
        }
        let mid = elems.len() / 2;
        let pivot = base + mid;
        if idx_w < usize::BITS && pivot >= (1usize << idx_w) {
            return self.build_balanced_select_mux(idx, idx_w, &elems[..mid], base, indent, out);
        }
        let lo = self.build_balanced_select_mux(idx, idx_w, &elems[..mid], base, indent, out);
        let hi = self.build_balanced_select_mux(idx, idx_w, &elems[mid..], pivot, indent, out);
        let cond = if elems.len() == 2 {
            format!("eq({idx}, UInt<{idx_w}>({base}))")
        } else {
            format!("lt({idx}, UInt<{idx_w}>({pivot}))")
        };
        let mux_expr = format!("mux({cond}, {lo}, {hi})");
        if elems.len() >= 8 {
            let node_name = self.fresh_node("_sel_");
            push_indent(out, indent);
            let _ = writeln!(out, "node {node_name} = {mux_expr}");
            node_name
        } else {
            mux_expr
        }
    }

    /// Lowers `Shl` with the shift-width explosion guard:
    /// caps dynamic shift amounts to `clog2(w).max(1)` bits so FIRRTL `dshl` never
    /// expands intermediate types to `w + 2^32 - 1`.
    fn lower_shl(
        &mut self,
        a: String,
        w: u32,
        rhs: &Expr,
        indent: usize,
        out: &mut String,
    ) -> Result<String, FirrtlError> {
        if let Expr::Const(c) = rhs {
            self.validate_bit_const(c)?;
            let shift_amt = c.as_u128().unwrap_or(u128::MAX);
            if shift_amt >= w as u128 {
                return Ok(format!("UInt<{w}>(0)"));
            }
            if shift_amt == 0 {
                return Ok(a);
            }
            return Ok(format!("bits(shl({a}, {shift_amt}), {}, 0)", w - 1));
        }

        let b = self.lower_expr_node_if_complex(rhs, "_shamt_", indent, out)?;
        let bw = rhs.width();
        if bw < 31 && (1u32 << bw) <= w {
            return Ok(format!("bits(dshl({a}, {b}), {}, 0)", w - 1));
        }
        let sw = clog2(w).max(1);
        let eff_sw = sw.min(bw);
        let shift_bits = if eff_sw == bw {
            b.clone()
        } else {
            format!("bits({b}, {}, 0)", eff_sw - 1)
        };
        Ok(format!(
            "mux(geq({b}, UInt({w})), UInt<{w}>(0), bits(dshl({a}, {shift_bits}), {}, 0))",
            w - 1
        ))
    }
}

fn parse_decoded_if_eq(cond: &Expr) -> Option<(&Expr, u128)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        lhs,
        rhs,
        ..
    } = cond
    else {
        return None;
    };
    let (idx, c) = match (lhs.as_ref(), rhs.as_ref()) {
        (i, Expr::Const(c)) | (Expr::Const(c), i) => (i, c),
        _ => return None,
    };
    if idx.width() == 0 || c.width != idx.width() {
        return None;
    }
    Some((idx, c.as_u128()?))
}

fn expr_signals_written_in_stmts(expr: &Expr, stmts: &[Stmt]) -> bool {
    let mut reads = Vec::new();
    neo_ir::opt::collect_expr_signals(expr, &mut reads);
    if reads.is_empty() {
        return false;
    }
    fn writes_any(stmts: &[Stmt], reads: &[SignalId]) -> bool {
        for s in stmts {
            match s {
                Stmt::Assign { lhs, .. } => {
                    if reads.contains(&lhs.signal()) {
                        return true;
                    }
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    if writes_any(then_stmts, reads) || writes_any(else_stmts, reads) {
                        return true;
                    }
                }
                Stmt::Case { items, default, .. } => {
                    if items.iter().any(|it| writes_any(&it.stmts, reads))
                        || writes_any(default, reads)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }
    writes_any(stmts, &reads)
}

fn match_decoded_if_run<'a>(stmts: &'a [Stmt]) -> Option<(usize, &'a Expr, Vec<(u128, &'a [Stmt])>)> {
    if stmts.len() < 2 {
        return None;
    }
    let mut idx_expr_opt: Option<&Expr> = None;
    let mut seen_vals: HashSet<u128> = HashSet::new();
    let mut arms: Vec<(u128, &[Stmt])> = Vec::new();
    for s in stmts {
        let Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } = s
        else {
            break;
        };
        if !else_stmts.is_empty() {
            break;
        }
        let Some((idx_expr, val)) = parse_decoded_if_eq(cond) else {
            break;
        };
        if expr_signals_written_in_stmts(idx_expr, then_stmts) {
            break;
        }
        match idx_expr_opt {
            None => idx_expr_opt = Some(idx_expr),
            Some(prev) if prev == idx_expr => {}
            _ => break,
        }
        if !seen_vals.insert(val) {
            break;
        }
        arms.push((val, then_stmts.as_slice()));
    }
    let idx_expr = idx_expr_opt?;
    if arms.len() < 2 {
        return None;
    }
    Some((arms.len(), idx_expr, arms))
}

fn clog2(n: u32) -> u32 {
    if n <= 1 {
        0
    } else {
        u32::BITS - (n - 1).leading_zeros()
    }
}

fn is_comment_aggregate_type(ty: &HwType) -> bool {
    match ty {
        HwType::Struct { .. } | HwType::Union { .. } | HwType::Tuple { .. } => true,
        HwType::Array { element, .. } => is_comment_aggregate_type(element),
        HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock | HwType::Enum { .. } => false,
    }
}

fn describe_firrtl_const_for_type(ty: &HwType, c: &BitConst) -> Option<String> {
    if c.bits.len() != c.width as usize || c.width == 0 {
        return None;
    }
    match ty {
        HwType::Enum {
            name,
            width,
            variants,
        } => {
            if *width != c.width {
                return None;
            }
            let val = c.as_u128()?;
            let val = u64::try_from(val).ok()?;
            let v = variants.iter().find(|v| v.value == val)?;
            Some(format!("{name}::{}", v.name))
        }
        HwType::Union {
            name,
            tag_width,
            data_width,
            variants,
        } => {
            if *tag_width == 0 {
                return None;
            }
            let tag_val = if c.width == *tag_width {
                u64::from_str_radix(&c.bits, 2).ok()?
            } else if c.width == tag_width.saturating_add(*data_width) {
                let tag_lo = (c.width - *tag_width) as usize;
                u64::from_str_radix(&c.bits[tag_lo..], 2).ok()?
            } else {
                return None;
            };
            let v = variants.iter().find(|v| v.tag == tag_val)?;
            Some(format!("{name}::{}", v.name))
        }
        HwType::Struct { name, .. } => Some(name.clone()),
        _ => None,
    }
}

/// Escapes a filename for inclusion in a FIRRTL `@[file line:col]` info locator.
fn escape_firrtl_info(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | ']' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn firrtl_type(ty: &HwType, width: u32) -> String {
    match ty {
        HwType::Clock => "Clock".to_string(),
        _ => format!("UInt<{width}>"),
    }
}

fn push_indent(out: &mut String, indent: usize) {
    const SPACES: &str = "                                                                ";
    let mut rem = indent * 2;
    while rem > 0 {
        let n = rem.min(SPACES.len());
        out.push_str(&SPACES[..n]);
        rem -= n;
    }
}

fn write_fold_cat<S: AsRef<str>>(parts: &[S], out: &mut String) {
    match parts.len() {
        0 => out.push_str("UInt<1>(0)"),
        1 => out.push_str(parts[0].as_ref()),
        n => {
            let mid = n / 2;
            out.push_str("cat(");
            write_fold_cat(&parts[..mid], out);
            out.push_str(", ");
            write_fold_cat(&parts[mid..], out);
            out.push(')');
        }
    }
}

fn fold_cat<S: AsRef<str>>(parts: &[S]) -> String {
    if parts.is_empty() {
        return "UInt<1>(0)".to_string();
    }
    let cap = parts
        .iter()
        .map(|s| s.as_ref().len())
        .fold(0usize, usize::saturating_add)
        .saturating_add(parts.len().saturating_sub(1).saturating_mul(7));
    let mut out = String::with_capacity(cap);
    write_fold_cat(parts, &mut out);
    out
}

fn write_fold_repeat(elem: &str, count: u32, out: &mut String) {
    match count {
        0 => out.push_str("UInt<1>(0)"),
        1 => out.push_str(elem),
        n => {
            let mid = n / 2;
            out.push_str("cat(");
            write_fold_repeat(elem, mid, out);
            out.push_str(", ");
            write_fold_repeat(elem, n - mid, out);
            out.push(')');
        }
    }
}

fn bin_to_hex(bits: &str) -> String {
    let pad = (4 - (bits.len() % 4)) % 4;
    let mut padded = String::with_capacity(bits.len() + pad);
    for _ in 0..pad {
        padded.push('0');
    }
    padded.push_str(bits);

    let mut hex = String::with_capacity(padded.len() / 4);
    for chunk in padded.as_bytes().chunks(4) {
        let mut nib = 0u8;
        for &b in chunk {
            nib = (nib << 1) | u8::from(b == b'1');
        }
        let ch = match nib {
            0..=9 => (b'0' + nib) as char,
            10..=15 => (b'a' + (nib - 10)) as char,
            _ => unreachable!(),
        };
        hex.push(ch);
    }
    let trimmed = hex.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}
