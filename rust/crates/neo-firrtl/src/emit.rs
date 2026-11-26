use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IrAssign, IrCombBlock, IrDesign, IrInstance,
    IrModule, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt, UnaryOp,
    sanitize_ident,
};

use crate::split::SplitPlan;

/// Configuration options for FIRRTL 3.3.0 code generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirrtlOptions {
    /// When `true`, replaces 4-state `'x'`/`'z'` literal bits with `'0'` instead of erroring.
    pub allow_x_as_zero: bool,
    /// When `true`, omits default clock ports (`is_default_clock == true`) when unused.
    pub prune_unused_clocks: bool,
}

/// Errors produced during FIRRTL emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirrtlError {
    /// A 4-state literal (`x` or `z`) was encountered with `allow_x_as_zero == false`.
    FourStateLiteral { module: String, bits: String },
    /// The design contains no modules to emit as the FIRRTL circuit top.
    NoTopModule,
    /// Structural error encountered during lowering.
    InvalidIr(String),
}

impl fmt::Display for FirrtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FirrtlError::FourStateLiteral { module, bits } => write!(
                f,
                "module '{module}': 4-state literal \"{bits}\" is not supported in FIRRTL (enable allow_x_as_zero to coerce x/z to 0)"
            ),
            FirrtlError::NoTopModule => write!(f, "design contains no modules for FIRRTL circuit"),
            FirrtlError::InvalidIr(msg) => write!(f, "invalid IR for FIRRTL emission: {msg}"),
        }
    }
}

impl std::error::Error for FirrtlError {}

/// Emits valid `FIRRTL version 3.3.0` text for `design`.
pub fn emit_firrtl(design: &IrDesign, opts: &FirrtlOptions) -> Result<String, FirrtlError> {
    if design.modules.is_empty() {
        return Err(FirrtlError::NoTopModule);
    }

    let top_id = design
        .top_modules
        .first()
        .copied()
        .or_else(|| design.modules.iter().find(|m| m.is_top).map(|m| m.id))
        .unwrap_or(design.modules[0].id);

    let mod_names: HashMap<ModuleId, String> = design
        .modules
        .iter()
        .map(|m| (m.id, sanitize_ident(&m.name)))
        .collect();
    let circuit_name = mod_names
        .get(&top_id)
        .ok_or(FirrtlError::NoTopModule)?
        .clone();

    let pruned_clocks = compute_pruned_default_clocks(design, opts.prune_unused_clocks);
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
        let mut emitter =
            ModuleEmitter::new(design, module, opts, &mod_names, &pruned_clocks, is_public);
        emitter.emit(&mut out)?;
    }

    Ok(out)
}

fn compute_pruned_default_clocks(
    design: &IrDesign,
    prune: bool,
) -> HashMap<ModuleId, HashSet<SignalId>> {
    let mut prunable: HashMap<ModuleId, HashSet<SignalId>> = HashMap::new();
    if !prune {
        return prunable;
    }

    for m in &design.modules {
        let mut set = HashSet::new();
        for p in &m.ports {
            if p.is_default_clock {
                set.insert(p.signal);
            }
        }
        prunable.insert(m.id, set);
    }

    loop {
        let mut changed = false;
        for m in &design.modules {
            let mut used = HashSet::new();
            for seq in &m.seq_blocks {
                used.insert(seq.clock);
                collect_stmt_signals(&seq.stmts, &mut used);
            }
            for comb in &m.comb_blocks {
                collect_stmt_signals(&comb.stmts, &mut used);
            }
            for assign in &m.assigns {
                used.insert(assign.lhs.signal());
                collect_expr_signals(&assign.rhs, &mut used);
            }
            for inst in &m.instances {
                let child = design.module(inst.module);
                for (port_name, parent_sig) in &inst.connections {
                    let child_pruned = child
                        .and_then(|c| c.port_by_name(port_name))
                        .is_some_and(|cp| {
                            prunable
                                .get(&inst.module)
                                .is_some_and(|s| s.contains(&cp.signal))
                        });
                    if !child_pruned {
                        used.insert(*parent_sig);
                    }
                }
            }
            if let Some(set) = prunable.get_mut(&m.id) {
                let before = set.len();
                set.retain(|s| !used.contains(s));
                if set.len() != before {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    prunable
}

fn collect_stmt_signals(stmts: &[Stmt], used: &mut HashSet<SignalId>) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                used.insert(lhs.signal());
                collect_expr_signals(rhs, used);
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                collect_expr_signals(cond, used);
                collect_stmt_signals(then_stmts, used);
                collect_stmt_signals(else_stmts, used);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                collect_expr_signals(scrutinee, used);
                for item in items {
                    collect_stmt_signals(&item.stmts, used);
                }
                collect_stmt_signals(default, used);
            }
        }
    }
}

fn collect_expr_signals(expr: &Expr, used: &mut HashSet<SignalId>) {
    match expr {
        Expr::Const(_) => {}
        Expr::Signal { id, .. } => {
            used.insert(*id);
        }
        Expr::Unary { operand, .. }
        | Expr::Slice { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => collect_expr_signals(operand, used),
        Expr::Binary { lhs, rhs, .. } => {
            collect_expr_signals(lhs, used);
            collect_expr_signals(rhs, used);
        }
        Expr::Concat { parts, .. } => {
            for p in parts {
                collect_expr_signals(p, used);
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            collect_expr_signals(cond, used);
            collect_expr_signals(then_val, used);
            collect_expr_signals(else_val, used);
        }
        Expr::Select {
            index, elements, ..
        } => {
            collect_expr_signals(index, used);
            for e in elements {
                collect_expr_signals(e, used);
            }
        }
    }
}

struct ModuleEmitter<'a> {
    design: &'a IrDesign,
    module: &'a IrModule,
    opts: &'a FirrtlOptions,
    mod_names: &'a HashMap<ModuleId, String>,
    pruned_clocks: &'a HashMap<ModuleId, HashSet<SignalId>>,
    is_public: bool,
    sig_map: HashMap<SignalId, &'a IrSignal>,
    sig_names: HashMap<SignalId, String>,
    used_names: HashSet<String>,
    split_plan: SplitPlan,
    node_counter: u32,
    negedge_clocks: HashMap<SignalId, String>,
}

impl<'a> ModuleEmitter<'a> {
    fn new(
        design: &'a IrDesign,
        module: &'a IrModule,
        opts: &'a FirrtlOptions,
        mod_names: &'a HashMap<ModuleId, String>,
        pruned_clocks: &'a HashMap<ModuleId, HashSet<SignalId>>,
        is_public: bool,
    ) -> Self {
        let mut sig_map = HashMap::new();
        let mut sig_names = HashMap::new();
        let mut used_names = HashSet::new();

        for sig in &module.signals {
            sig_map.insert(sig.id, sig);
        }
        for port in &module.ports {
            let base = sanitize_ident(&port.name);
            let unique = alloc_unique(&base, &mut used_names);
            sig_names.insert(port.signal, unique);
        }
        for sig in &module.signals {
            sig_names.entry(sig.id).or_insert_with(|| {
                let base = sanitize_ident(&sig.name);
                alloc_unique(&base, &mut used_names)
            });
        }

        let split_plan = SplitPlan::analyze(module, &sig_names, &mut used_names);

        Self {
            design,
            module,
            opts,
            mod_names,
            pruned_clocks,
            is_public,
            sig_map,
            sig_names,
            used_names,
            split_plan,
            node_counter: 0,
            negedge_clocks: HashMap::new(),
        }
    }

    fn is_port_elided(&self, module_id: ModuleId, signal: SignalId, width: u32) -> bool {
        if width == 0 {
            return true;
        }
        self.pruned_clocks
            .get(&module_id)
            .is_some_and(|s| s.contains(&signal))
    }

    fn sig_name(&self, id: SignalId) -> &str {
        self.sig_names.get(&id).map(String::as_str).unwrap_or("_unk")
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
            .find(|p| p.is_default_clock)
            .or_else(|| {
                self.module.ports.iter().find(|p| {
                    self.sig_map
                        .get(&p.signal)
                        .is_some_and(|s| matches!(s.hw_type, HwType::Clock))
                })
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
        let _ = writeln!(out, "  {vis} {mod_name} :");

        // Emit ports.
        for port in &self.module.ports {
            let Some(sig) = self.sig_map.get(&port.signal) else {
                continue;
            };
            if self.is_port_elided(self.module.id, port.signal, sig.width) {
                continue;
            }
            let dir = match port.dir {
                PortDir::Input => "input",
                PortDir::Output => "output",
            };
            let pname = self.sig_name(port.signal);
            let fty = firrtl_type(&sig.hw_type, sig.width);
            let _ = writeln!(out, "    {dir} {pname} : {fty}");
        }

        // Emit any inverted clock helper nodes needed before register declarations.
        let mut clk_nodes_buf = String::new();
        let mut decls_buf = String::new();

        // Declare internal signals (wires, regs, and split leaf wires/regs).
        let signals: Vec<&IrSignal> = self.module.signals.iter().collect();
        for sig in signals {
            if sig.width == 0 {
                continue;
            }
            if let Some(split) = self.split_plan.splits.get(&sig.id).cloned() {
                // If internal wire or reg, declare the assembled wire so reads stay in scope.
                if matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) {
                    let sname = self.sig_name(sig.id);
                    let fty = firrtl_type(&sig.hw_type, sig.width);
                    let _ = writeln!(decls_buf, "    wire {sname} : {fty}");
                }
                for leaf in &split.leaves {
                    let lw = leaf.width();
                    if split.kind == SignalKind::Reg {
                        let clk_pair = leaf
                            .clock
                            .or_else(|| self.fallback_clock().map(|c| (c, ClockEdge::Posedge)));
                        if let Some((clk_id, edge)) = clk_pair {
                            let clk_expr = self.clock_expr_for(clk_id, edge, &mut clk_nodes_buf);
                            let _ = writeln!(
                                decls_buf,
                                "    reg {} : UInt<{lw}>, {clk_expr}",
                                leaf.name
                            );
                        } else {
                            let _ = writeln!(decls_buf, "    wire {} : UInt<{lw}>", leaf.name);
                            let _ = writeln!(decls_buf, "    invalidate {}", leaf.name);
                        }
                    } else {
                        let _ = writeln!(decls_buf, "    wire {} : UInt<{lw}>", leaf.name);
                    }
                }
                continue;
            }

            let sname = self.sig_name(sig.id).to_string();
            let fty = firrtl_type(&sig.hw_type, sig.width);
            match sig.kind {
                SignalKind::PortInput | SignalKind::PortOutput => {}
                SignalKind::Wire => {
                    let _ = writeln!(decls_buf, "    wire {sname} : {fty}");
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
                        let _ = writeln!(decls_buf, "    reg {sname} : {fty}, {clk_expr}");
                    } else {
                        let _ = writeln!(decls_buf, "    wire {sname} : {fty}");
                        let _ = writeln!(decls_buf, "    invalidate {sname}");
                    }
                }
            }
        }

        let mut body_buf = String::new();

        // Instances.
        for inst in &self.module.instances {
            self.emit_instance(inst, &mut body_buf);
        }

        // Continuous assigns.
        for assign in &self.module.assigns {
            self.emit_assign(assign, &mut body_buf)?;
        }

        // Combinational blocks (emit invalidate on written wires first).
        for comb in &self.module.comb_blocks {
            self.emit_comb_block(comb, &mut body_buf)?;
        }

        // Sequential blocks.
        for seq in &self.module.seq_blocks {
            self.emit_seq_block(seq, &mut body_buf)?;
        }

        // Reassemble all split signals via `cat` from MSB leaf to LSB leaf.
        for sig in &self.module.signals {
            if let Some(split) = self.split_plan.splits.get(&sig.id) {
                let sname = self.sig_name(sig.id);
                let leaf_names: Vec<String> = split
                    .leaves
                    .iter()
                    .rev()
                    .map(|l| l.name.clone())
                    .collect();
                let assembled = fold_cat(&leaf_names);
                if matches!(sig.hw_type, HwType::Clock) {
                    let _ = writeln!(body_buf, "    connect {sname}, asClock({assembled})");
                } else {
                    let _ = writeln!(body_buf, "    connect {sname}, {assembled}");
                }
            }
        }

        if clk_nodes_buf.is_empty() && decls_buf.is_empty() && body_buf.is_empty() {
            let _ = writeln!(out, "    skip");
        } else {
            out.push_str(&clk_nodes_buf);
            out.push_str(&decls_buf);
            out.push_str(&body_buf);
        }

        Ok(())
    }

    fn emit_instance(&self, inst: &IrInstance, out: &mut String) {
        let child_mod_name = self
            .mod_names
            .get(&inst.module)
            .map(String::as_str)
            .unwrap_or("unknown_mod");
        let child_mod = self.design.module(inst.module);
        let inst_name = sanitize_ident(&inst.name);
        let _ = writeln!(out, "    inst {inst_name} of {child_mod_name}");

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
            if self.is_port_elided(cm.id, cp.signal, parent_sig.width) {
                continue;
            }
            let child_port_ident = sanitize_ident(port_name);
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

    fn emit_comb_block(&mut self, block: &IrCombBlock, out: &mut String) -> Result<(), FirrtlError> {
        let mut written_targets = BTreeSet::new();
        self.collect_comb_targets(&block.stmts, &mut written_targets);
        for target in written_targets {
            let _ = writeln!(out, "    invalidate {target}");
        }
        for stmt in &block.stmts {
            self.emit_stmt(stmt, 2, out)?;
        }
        Ok(())
    }

    fn emit_seq_block(&mut self, block: &IrSeqBlock, out: &mut String) -> Result<(), FirrtlError> {
        for stmt in &block.stmts {
            self.emit_stmt(stmt, 2, out)?;
        }
        Ok(())
    }

    fn collect_comb_targets(&self, stmts: &[Stmt], targets: &mut BTreeSet<String>) {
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
                        for leaf in &split.leaves {
                            if leaf.lo >= lo && leaf.hi_excl <= hi_excl {
                                targets.insert(leaf.name.clone());
                            }
                        }
                    } else {
                        targets.insert(self.sig_name(sig_id).to_string());
                    }
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    self.collect_comb_targets(then_stmts, targets);
                    self.collect_comb_targets(else_stmts, targets);
                }
                Stmt::Case { items, default, .. } => {
                    for item in items {
                        self.collect_comb_targets(&item.stmts, targets);
                    }
                    self.collect_comb_targets(default, targets);
                }
            }
        }
    }

    fn emit_stmt(&mut self, stmt: &Stmt, indent: usize, out: &mut String) -> Result<(), FirrtlError> {
        let pad = "  ".repeat(indent);
        match stmt {
            Stmt::Assign { lhs, rhs } => self.emit_lvalue_connect(lhs, rhs, indent, out),
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let cond_s = self.lower_expr(cond, indent, out)?;
                let _ = writeln!(out, "{pad}when {cond_s} :");
                let mut then_buf = String::new();
                for s in then_stmts {
                    self.emit_stmt(s, indent + 1, &mut then_buf)?;
                }
                if then_buf.is_empty() {
                    let _ = writeln!(out, "{pad}  skip");
                } else {
                    out.push_str(&then_buf);
                }
                if !else_stmts.is_empty() {
                    let _ = writeln!(out, "{pad}else :");
                    let mut else_buf = String::new();
                    for s in else_stmts {
                        self.emit_stmt(s, indent + 1, &mut else_buf)?;
                    }
                    if else_buf.is_empty() {
                        let _ = writeln!(out, "{pad}  skip");
                    } else {
                        out.push_str(&else_buf);
                    }
                }
                Ok(())
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let scr_s = self.lower_expr_node_if_complex(scrutinee, "_case_", indent, out)?;
                self.emit_case_chain(&scr_s, items, default, indent, out)
            }
        }
    }

    fn emit_case_chain(
        &mut self,
        scr_s: &str,
        items: &[neo_ir::CaseItem],
        default: &[Stmt],
        indent: usize,
        out: &mut String,
    ) -> Result<(), FirrtlError> {
        let pad = "  ".repeat(indent);
        let Some((first, rest)) = items.split_first() else {
            for s in default {
                self.emit_stmt(s, indent, out)?;
            }
            return Ok(());
        };

        let mut cond_parts = Vec::with_capacity(first.patterns.len());
        for pat in &first.patterns {
            let pat_s = self.format_bit_const(pat)?;
            cond_parts.push(format!("eq({scr_s}, {pat_s})"));
        }
        let cond = if cond_parts.is_empty() {
            "UInt<1>(0)".to_string()
        } else {
            cond_parts
                .into_iter()
                .reduce(|acc, c| format!("or({acc}, {c})"))
                .unwrap()
        };

        let _ = writeln!(out, "{pad}when {cond} :");
        let mut arm_buf = String::new();
        for s in &first.stmts {
            self.emit_stmt(s, indent + 1, &mut arm_buf)?;
        }
        if arm_buf.is_empty() {
            let _ = writeln!(out, "{pad}  skip");
        } else {
            out.push_str(&arm_buf);
        }

        if !rest.is_empty() || !default.is_empty() {
            let _ = writeln!(out, "{pad}else :");
            let mut else_buf = String::new();
            self.emit_case_chain(scr_s, rest, default, indent + 1, &mut else_buf)?;
            if else_buf.is_empty() {
                let _ = writeln!(out, "{pad}  skip");
            } else {
                out.push_str(&else_buf);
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
        let pad = "  ".repeat(indent);

        if let Some(split) = self.split_plan.splits.get(&sig_id).cloned() {
            let (lo, hi_excl) = match lhs {
                LValue::Whole { .. } => (0, sig_width),
                LValue::Slice { lo, width, .. } => (*lo, lo.saturating_add(*width)),
            };
            let covered: Vec<_> = split
                .leaves
                .iter()
                .filter(|leaf| leaf.lo >= lo && leaf.hi_excl <= hi_excl)
                .collect();

            if covered.len() == 1 && covered[0].lo == lo && covered[0].hi_excl == hi_excl {
                let rhs_s = self.lower_expr(rhs, indent, out)?;
                let _ = writeln!(out, "{pad}connect {}, {rhs_s}", covered[0].name);
            } else if !covered.is_empty() {
                let rhs_val = self.lower_expr_node_if_complex(rhs, "_rhs_", indent, out)?;
                for leaf in covered {
                    let rel_lo = leaf.lo - lo;
                    let rel_hi = leaf.hi_excl - 1 - lo;
                    let _ = writeln!(
                        out,
                        "{pad}connect {}, bits({rhs_val}, {rel_hi}, {rel_lo})",
                        leaf.name
                    );
                }
            }
            return Ok(());
        }

        let target = self.sig_name(sig_id).to_string();
        let rhs_s = self.lower_expr(rhs, indent, out)?;
        if sig_is_clock {
            let _ = writeln!(out, "{pad}connect {target}, asClock({rhs_s})");
        } else {
            let _ = writeln!(out, "{pad}connect {target}, {rhs_s}");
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
        let pad = "  ".repeat(indent);
        let node_name = self.fresh_node(prefix);
        let _ = writeln!(out, "{pad}node {node_name} = {rendered}");
        Ok(node_name)
    }

    fn format_bit_const(&self, c: &BitConst) -> Result<String, FirrtlError> {
        if c.width == 0 {
            return Ok("UInt<1>(0)".to_string());
        }
        let bits = if c.is_two_state() {
            c.bits.as_str()
        } else if self.opts.allow_x_as_zero {
            // Coerce x/z to 0 below.
            ""
        } else {
            return Err(FirrtlError::FourStateLiteral {
                module: self.module.name.clone(),
                bits: c.bits.clone(),
            });
        };

        let owned_clean;
        let clean_bits = if bits.is_empty() {
            owned_clean = c
                .bits
                .chars()
                .map(|ch| if ch == '1' { '1' } else { '0' })
                .collect::<String>();
            owned_clean.as_str()
        } else {
            bits
        };

        // Use concise decimal when it fits in u64, otherwise 0h<hex>.
        if clean_bits.len() <= 64 {
            let val = u64::from_str_radix(clean_bits, 2).unwrap_or(0);
            Ok(format!("UInt<{}>({val})", c.width))
        } else {
            let hex = bin_to_hex(clean_bits);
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
                let x = if *count > 1 {
                    self.lower_expr_node_if_complex(operand, "_rep_", indent, out)?
                } else {
                    self.lower_expr(operand, indent, out)?
                };
                let parts: Vec<String> = (0..*count).map(|_| x.clone()).collect();
                Ok(fold_cat(&parts))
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
                let c = self.lower_expr(cond, indent, out)?;
                let t = self.lower_expr(then_val, indent, out)?;
                let e = self.lower_expr(else_val, indent, out)?;
                Ok(format!("mux({c}, {t}, {e})"))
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
                let (mut acc, limit) = if *default_zero {
                    (format!("UInt<{width}>(0)"), rendered.len())
                } else {
                    let last = rendered.pop().unwrap_or_else(|| format!("UInt<{width}>(0)"));
                    (last, rendered.len())
                };
                for i in (0..limit).rev() {
                    acc = format!(
                        "mux(eq({idx}, UInt<{idx_w}>({i})), {}, {acc})",
                        rendered[i]
                    );
                }
                Ok(acc)
            }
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
            // Still enforce 4-state check on the constant shift amount!
            let _ = self.format_bit_const(c)?;
            let clean_val = c.as_u128().unwrap_or_else(|| {
                let clean: String = c
                    .bits
                    .chars()
                    .map(|ch| if ch == '1' { '1' } else { '0' })
                    .collect();
                u128::from_str_radix(&clean, 2).unwrap_or(u128::MAX)
            });
            if clean_val >= w as u128 {
                return Ok(format!("UInt<{w}>(0)"));
            }
            if clean_val == 0 {
                return Ok(a);
            }
            return Ok(format!("bits(shl({a}, {clean_val}), {}, 0)", w - 1));
        }

        let b = self.lower_expr_node_if_complex(rhs, "_shamt_", indent, out)?;
        let bw = rhs.width();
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

fn clog2(n: u32) -> u32 {
    if n <= 1 {
        0
    } else {
        u32::BITS - (n - 1).leading_zeros()
    }
}

fn firrtl_type(ty: &HwType, width: u32) -> String {
    match ty {
        HwType::Clock => "Clock".to_string(),
        _ => format!("UInt<{width}>"),
    }
}

fn fold_cat(parts: &[String]) -> String {
    debug_assert!(!parts.is_empty());
    let mut iter = parts.iter().rev();
    let mut acc = iter.next().cloned().unwrap_or_else(|| "UInt<1>(0)".to_string());
    for part in iter {
        acc = format!("cat({part}, {acc})");
    }
    acc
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

fn alloc_unique(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut i = 1u32;
    loop {
        let cand = format!("{base}_{i}");
        if used.insert(cand.clone()) {
            return cand;
        }
        i += 1;
    }
}
