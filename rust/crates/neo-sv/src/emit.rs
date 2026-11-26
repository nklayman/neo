use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, IrAssign, IrCombBlock, IrDesign, IrModule, IrSeqBlock,
    IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt, UnaryOp, sanitize_ident,
};

/// Configuration options for SystemVerilog code generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SvOptions {
    /// When `true`, omits default clock ports (`is_default_clock == true`) from modules
    /// where the default clock is not used by any sequential logic or child instance.
    pub prune_unused_clocks: bool,
}

/// Emits synthesizable IEEE 1800-2012/2017 SystemVerilog for all modules in `design`.
pub fn emit_sv(design: &IrDesign, opts: &SvOptions) -> String {
    let pruned_clocks = compute_pruned_default_clocks(design, opts.prune_unused_clocks);
    let mod_names = build_module_name_map(design);

    let mut out = String::new();
    for (idx, module) in design.modules.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut emitter = ModuleEmitter::new(design, module, &mod_names, &pruned_clocks);
        emitter.emit(&mut out);
    }
    out
}

fn build_module_name_map(design: &IrDesign) -> HashMap<ModuleId, String> {
    let mut map = HashMap::new();
    for m in &design.modules {
        map.insert(m.id, sanitize_ident(&m.name));
    }
    map
}

/// Computes the set of `(ModuleId, SignalId)` default-clock ports that can be pruned.
/// Uses a fixed-point iteration so parent clocks connected only to pruned child clocks
/// are also detected as unused.
fn compute_pruned_default_clocks(
    design: &IrDesign,
    prune: bool,
) -> HashMap<ModuleId, HashSet<SignalId>> {
    let mut result: HashMap<ModuleId, HashSet<SignalId>> = HashMap::new();
    if !prune {
        return result;
    }

    // Initially mark every default clock port as prunable, then un-prune any that are used.
    let mut prunable: HashMap<ModuleId, HashSet<SignalId>> = HashMap::new();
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
            let mut directly_used = HashSet::new();
            for seq in &m.seq_blocks {
                directly_used.insert(seq.clock);
                collect_stmt_signals(&seq.stmts, &mut directly_used);
            }
            for comb in &m.comb_blocks {
                collect_stmt_signals(&comb.stmts, &mut directly_used);
            }
            for assign in &m.assigns {
                directly_used.insert(assign.lhs.signal());
                collect_expr_signals(&assign.rhs, &mut directly_used);
            }
            for inst in &m.instances {
                let child = design.module(inst.module);
                for (port_name, parent_sig) in &inst.connections {
                    let child_port_pruned = child
                        .and_then(|c| c.port_by_name(port_name))
                        .is_some_and(|cp| {
                            prunable
                                .get(&inst.module)
                                .is_some_and(|s| s.contains(&cp.signal))
                        });
                    if !child_port_pruned {
                        directly_used.insert(*parent_sig);
                    }
                }
            }

            if let Some(set) = prunable.get_mut(&m.id) {
                let before = set.len();
                set.retain(|sig| !directly_used.contains(sig));
                if set.len() != before {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    result.extend(prunable);
    result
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
    mod_names: &'a HashMap<ModuleId, String>,
    pruned_clocks: &'a HashMap<ModuleId, HashSet<SignalId>>,
    sig_map: HashMap<SignalId, &'a IrSignal>,
    sig_names: HashMap<SignalId, String>,
    used_names: HashSet<String>,
    temp_counter: u32,
    hoisted_decls: Vec<(String, u32)>,
    hoisted_assigns: Vec<String>,
    hoisted_selects: Vec<String>,
}

impl<'a> ModuleEmitter<'a> {
    fn new(
        design: &'a IrDesign,
        module: &'a IrModule,
        mod_names: &'a HashMap<ModuleId, String>,
        pruned_clocks: &'a HashMap<ModuleId, HashSet<SignalId>>,
    ) -> Self {
        let mut sig_map = HashMap::new();
        let mut sig_names = HashMap::new();
        let mut used_names = HashSet::new();

        for sig in &module.signals {
            sig_map.insert(sig.id, sig);
        }

        // Assign port names first so ports retain clean names.
        for port in &module.ports {
            let base = sanitize_ident(&port.name);
            let unique = alloc_unique_name(&base, &mut used_names);
            sig_names.insert(port.signal, unique);
        }
        for sig in &module.signals {
            sig_names.entry(sig.id).or_insert_with(|| {
                let base = sanitize_ident(&sig.name);
                alloc_unique_name(&base, &mut used_names)
            });
        }

        Self {
            design,
            module,
            mod_names,
            pruned_clocks,
            sig_map,
            sig_names,
            used_names,
            temp_counter: 0,
            hoisted_decls: Vec::new(),
            hoisted_assigns: Vec::new(),
            hoisted_selects: Vec::new(),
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

    fn fresh_temp(&mut self, prefix: &str, width: u32) -> String {
        loop {
            let candidate = format!("{prefix}{}", self.temp_counter);
            self.temp_counter += 1;
            if self.used_names.insert(candidate.clone()) {
                self.hoisted_decls.push((candidate.clone(), width));
                return candidate;
            }
        }
    }

    fn sig_name(&self, id: SignalId) -> &str {
        self.sig_names.get(&id).map(String::as_str).unwrap_or("_unk")
    }

    fn emit(&mut self, out: &mut String) {
        let mod_name = self
            .mod_names
            .get(&self.module.id)
            .map(String::as_str)
            .unwrap_or("module_");

        // Collect active ports.
        let mut active_ports = Vec::new();
        for port in &self.module.ports {
            let w = self.sig_map.get(&port.signal).map_or(0, |s| s.width);
            if !self.is_port_elided(self.module.id, port.signal, w) {
                active_ports.push((port, w));
            }
        }

        // Pre-lower body sections so hoisted temporary declarations can be emitted before body.
        let mut body_assigns = String::new();
        for assign in &self.module.assigns {
            self.emit_assign(assign, &mut body_assigns);
        }

        let mut body_combs = String::new();
        for comb in &self.module.comb_blocks {
            self.emit_comb_block(comb, &mut body_combs);
        }

        let mut body_seqs = String::new();
        for seq in &self.module.seq_blocks {
            self.emit_seq_block(seq, &mut body_seqs);
        }

        let mut body_insts = String::new();
        for inst in &self.module.instances {
            self.emit_instance(inst, &mut body_insts);
        }

        // Module header & ports.
        if active_ports.is_empty() {
            let _ = writeln!(out, "module {mod_name};");
        } else {
            let _ = writeln!(out, "module {mod_name} (");
            for (idx, (port, w)) in active_ports.iter().enumerate() {
                let dir = match port.dir {
                    PortDir::Input => "input",
                    PortDir::Output => "output",
                };
                let pname = self.sig_name(port.signal);
                let comma = if idx + 1 < active_ports.len() { "," } else { "" };
                let _ = writeln!(out, "  {dir} {}{pname}{comma}", sv_logic_prefix(*w));
            }
            let _ = writeln!(out, ");");
        }

        // Internal signal declarations (wires and regs; elide 0-width).
        for sig in &self.module.signals {
            if matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) && sig.width > 0 {
                let sname = self.sig_name(sig.id);
                let _ = writeln!(out, "  {}{sname};", sv_logic_prefix(sig.width));
            }
        }

        // Hoisted temporary wire declarations.
        for (tname, w) in &self.hoisted_decls {
            let _ = writeln!(out, "  {}{tname};", sv_logic_prefix(*w));
        }

        // Hoisted module-level assigns and select blocks.
        for line in &self.hoisted_assigns {
            out.push_str(line);
        }
        for block in &self.hoisted_selects {
            out.push_str(block);
        }

        // User continuous assigns, comb blocks, seq blocks, instances.
        out.push_str(&body_assigns);
        out.push_str(&body_combs);
        out.push_str(&body_seqs);
        out.push_str(&body_insts);

        let _ = writeln!(out, "endmodule");
    }

    fn emit_assign(&mut self, assign: &IrAssign, out: &mut String) {
        let Some(lhs_str) = self.format_lvalue(&assign.lhs) else {
            return;
        };
        if assign.rhs.width() == 0 {
            return;
        }
        let rhs_str = self.lower_expr_module(&assign.rhs, false, false);
        let _ = writeln!(out, "  assign {lhs_str} = {rhs_str};");
    }

    fn emit_comb_block(&mut self, block: &IrCombBlock, out: &mut String) {
        let mut init_temps: Vec<(String, u32)> = Vec::new();
        let mut stmts_buf = String::new();
        for stmt in &block.stmts {
            self.emit_comb_stmt(stmt, 2, &mut init_temps, &mut stmts_buf);
        }
        if stmts_buf.is_empty() && init_temps.is_empty() {
            return;
        }
        let _ = writeln!(out, "  always_comb begin");
        for (tname, w) in &init_temps {
            let _ = writeln!(out, "    {tname} = {};", sv_zero_literal(*w));
        }
        out.push_str(&stmts_buf);
        let _ = writeln!(out, "  end");
    }

    fn emit_comb_stmt(
        &mut self,
        stmt: &Stmt,
        indent: usize,
        init_temps: &mut Vec<(String, u32)>,
        out: &mut String,
    ) {
        let pad = "  ".repeat(indent);
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                let Some(lhs_str) = self.format_lvalue(lhs) else {
                    return;
                };
                if rhs.width() == 0 {
                    return;
                }
                let mut prep = Vec::new();
                let rhs_str = self.lower_expr_comb(rhs, false, false, init_temps, &mut prep);
                for line in prep {
                    let _ = writeln!(out, "{pad}{line}");
                }
                let _ = writeln!(out, "{pad}{lhs_str} = {rhs_str};");
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let mut prep = Vec::new();
                let cond_str = self.lower_expr_comb(cond, false, false, init_temps, &mut prep);
                for line in prep {
                    let _ = writeln!(out, "{pad}{line}");
                }
                let _ = writeln!(out, "{pad}if ({cond_str}) begin");
                for s in then_stmts {
                    self.emit_comb_stmt(s, indent + 1, init_temps, out);
                }
                if else_stmts.is_empty() {
                    let _ = writeln!(out, "{pad}end");
                } else {
                    let _ = writeln!(out, "{pad}end else begin");
                    for s in else_stmts {
                        self.emit_comb_stmt(s, indent + 1, init_temps, out);
                    }
                    let _ = writeln!(out, "{pad}end");
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => {
                let mut prep = Vec::new();
                let scr_str =
                    self.lower_expr_comb(scrutinee, false, true, init_temps, &mut prep);
                for line in prep {
                    let _ = writeln!(out, "{pad}{line}");
                }
                let kw = if *unique { "unique case" } else { "case" };
                let _ = writeln!(out, "{pad}{kw} ({scr_str})");
                for item in items {
                    let pats: Vec<String> = item.patterns.iter().map(sv_bit_const).collect();
                    let _ = writeln!(out, "{pad}  {}: begin", pats.join(", "));
                    for s in &item.stmts {
                        self.emit_comb_stmt(s, indent + 2, init_temps, out);
                    }
                    let _ = writeln!(out, "{pad}  end");
                }
                if !default.is_empty() {
                    let _ = writeln!(out, "{pad}  default: begin");
                    for s in default {
                        self.emit_comb_stmt(s, indent + 2, init_temps, out);
                    }
                    let _ = writeln!(out, "{pad}  end");
                }
                let _ = writeln!(out, "{pad}endcase");
            }
        }
    }

    fn emit_seq_block(&mut self, block: &IrSeqBlock, out: &mut String) {
        let mut stmts_buf = String::new();
        for stmt in &block.stmts {
            self.emit_seq_stmt(stmt, 2, &mut stmts_buf);
        }
        if stmts_buf.is_empty() {
            return;
        }
        let clk_name = self.sig_name(block.clock);
        let edge = match block.edge {
            ClockEdge::Posedge => "posedge",
            ClockEdge::Negedge => "negedge",
        };
        let _ = writeln!(out, "  always_ff @({edge} {clk_name}) begin");
        out.push_str(&stmts_buf);
        let _ = writeln!(out, "  end");
    }

    fn emit_seq_stmt(&mut self, stmt: &Stmt, indent: usize, out: &mut String) {
        let pad = "  ".repeat(indent);
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                let Some(lhs_str) = self.format_lvalue(lhs) else {
                    return;
                };
                if rhs.width() == 0 {
                    return;
                }
                // All RHS reads in always_ff observe pre-edge values, so hoisting temps
                // to combinational wires preserves exact semantics without blocking '=' in always_ff.
                let rhs_str = self.lower_expr_module(rhs, false, false);
                let _ = writeln!(out, "{pad}{lhs_str} <= {rhs_str};");
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let cond_str = self.lower_expr_module(cond, false, false);
                let _ = writeln!(out, "{pad}if ({cond_str}) begin");
                for s in then_stmts {
                    self.emit_seq_stmt(s, indent + 1, out);
                }
                if else_stmts.is_empty() {
                    let _ = writeln!(out, "{pad}end");
                } else {
                    let _ = writeln!(out, "{pad}end else begin");
                    for s in else_stmts {
                        self.emit_seq_stmt(s, indent + 1, out);
                    }
                    let _ = writeln!(out, "{pad}end");
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => {
                let scr_str = self.lower_expr_module(scrutinee, false, true);
                let kw = if *unique { "unique case" } else { "case" };
                let _ = writeln!(out, "{pad}{kw} ({scr_str})");
                for item in items {
                    let pats: Vec<String> = item.patterns.iter().map(sv_bit_const).collect();
                    let _ = writeln!(out, "{pad}  {}: begin", pats.join(", "));
                    for s in &item.stmts {
                        self.emit_seq_stmt(s, indent + 2, out);
                    }
                    let _ = writeln!(out, "{pad}  end");
                }
                if !default.is_empty() {
                    let _ = writeln!(out, "{pad}  default: begin");
                    for s in default {
                        self.emit_seq_stmt(s, indent + 2, out);
                    }
                    let _ = writeln!(out, "{pad}  end");
                }
                let _ = writeln!(out, "{pad}endcase");
            }
        }
    }

    fn emit_instance(&self, inst: &neo_ir::IrInstance, out: &mut String) {
        let child_mod_name = self
            .mod_names
            .get(&inst.module)
            .map(String::as_str)
            .unwrap_or("unknown_mod");
        let child_mod = self.design.module(inst.module);
        let inst_name = sanitize_ident(&inst.name);

        let mut active_conns = Vec::new();
        for (port_name, parent_sig_id) in &inst.connections {
            let parent_w = self.sig_map.get(parent_sig_id).map_or(0, |s| s.width);
            if parent_w == 0 {
                continue;
            }
            if let Some(cm) = child_mod
                && let Some(cp) = cm.port_by_name(port_name)
                && self.is_port_elided(cm.id, cp.signal, parent_w)
            {
                continue;
            }
            let child_port_ident = sanitize_ident(port_name);
            let parent_ident = self.sig_name(*parent_sig_id);
            active_conns.push((child_port_ident, parent_ident.to_string()));
        }

        if active_conns.is_empty() {
            let _ = writeln!(out, "  {child_mod_name} {inst_name} ();");
        } else {
            let _ = writeln!(out, "  {child_mod_name} {inst_name} (");
            for (idx, (cp, ps)) in active_conns.iter().enumerate() {
                let comma = if idx + 1 < active_conns.len() { "," } else { "" };
                let _ = writeln!(out, "    .{cp}({ps}){comma}");
            }
            let _ = writeln!(out, "  );");
        }
    }

    fn format_lvalue(&self, lhs: &LValue) -> Option<String> {
        let sig = self.sig_map.get(&lhs.signal())?;
        if sig.width == 0 {
            return None;
        }
        let name = self.sig_name(sig.id);
        match lhs {
            LValue::Whole { .. } => Some(name.to_string()),
            LValue::Slice { lo, width, .. } => {
                if *width == 0 {
                    return None;
                }
                if *lo == 0 && *width == sig.width {
                    Some(name.to_string())
                } else if *width == 1 {
                    Some(format!("{name}[{lo}]"))
                } else {
                    Some(format!("{name}[{}:{lo}]", lo + width - 1))
                }
            }
        }
    }

    /// Lowers an expression in module context (hoists temps to module-level wires).
    fn lower_expr_module(&mut self, expr: &Expr, need_ident: bool, sensitive_ctx: bool) -> String {
        let mut sink = HoistTarget::Module;
        self.lower_expr(expr, need_ident, sensitive_ctx, &mut sink)
    }

    /// Lowers an expression inside an `always_comb` block (hoists temps as blocking prep statements).
    fn lower_expr_comb(
        &mut self,
        expr: &Expr,
        need_ident: bool,
        sensitive_ctx: bool,
        init_temps: &mut Vec<(String, u32)>,
        prep_stmts: &mut Vec<String>,
    ) -> String {
        let mut sink = HoistTarget::Comb {
            init_temps,
            prep_stmts,
        };
        self.lower_expr(expr, need_ident, sensitive_ctx, &mut sink)
    }

    fn hoist_wire(&mut self, width: u32, rhs: String, sink: &mut HoistTarget<'_>) -> String {
        let tname = self.fresh_temp("_t", width);
        match sink {
            HoistTarget::Module => {
                self.hoisted_assigns
                    .push(format!("  assign {tname} = {rhs};\n"));
            }
            HoistTarget::Comb {
                init_temps,
                prep_stmts,
            } => {
                init_temps.push((tname.clone(), width));
                prep_stmts.push(format!("{tname} = {rhs};"));
            }
        }
        tname
    }

    fn lower_expr(
        &mut self,
        expr: &Expr,
        need_ident: bool,
        sensitive_ctx: bool,
        sink: &mut HoistTarget<'_>,
    ) -> String {
        let w = expr.width();
        if w == 0 {
            return "1'b0".to_string();
        }

        // Always hoist Select into a temporary driven by a unique case block.
        if let Expr::Select {
            index,
            elements,
            width,
            ..
        } = expr
        {
            let idx_str = self.lower_expr(index, false, true, sink);
            let idx_w = index.width();
            let elems: Vec<String> = elements
                .iter()
                .map(|e| self.lower_expr(e, false, false, sink))
                .collect();
            let tname = self.fresh_temp("_sel", *width);
            match sink {
                HoistTarget::Module => {
                    let mut buf = String::new();
                    let _ = writeln!(buf, "  always_comb begin");
                    let _ = writeln!(buf, "    unique case ({idx_str})");
                    for (i, e) in elems.iter().enumerate() {
                        let _ = writeln!(buf, "      {idx_w}'d{i}: {tname} = {e};");
                    }
                    let _ = writeln!(buf, "      default: {tname} = {};", sv_zero_literal(*width));
                    let _ = writeln!(buf, "    endcase");
                    let _ = writeln!(buf, "  end");
                    self.hoisted_selects.push(buf);
                }
                HoistTarget::Comb {
                    init_temps,
                    prep_stmts,
                } => {
                    init_temps.push((tname.clone(), *width));
                    prep_stmts.push(format!("unique case ({idx_str})"));
                    for (i, e) in elems.iter().enumerate() {
                        prep_stmts.push(format!("  {idx_w}'d{i}: {tname} = {e};"));
                    }
                    prep_stmts.push(format!("  default: {tname} = {};", sv_zero_literal(*width)));
                    prep_stmts.push("endcase".to_string());
                }
            }
            return tname;
        }

        // Determine if this expression should be hoisted to preserve SV width rules or satisfy Slice.
        let is_signal = matches!(expr, Expr::Signal { .. });
        let is_width_sensitive = is_context_width_sensitive(expr);

        let raw = match expr {
            Expr::Const(c) => sv_bit_const(c),
            Expr::Signal { id, .. } => self.sig_name(*id).to_string(),
            Expr::Unary { op, operand, .. } => {
                if operand.width() == 0 {
                    match op {
                        UnaryOp::LogNot | UnaryOp::RedAnd => "1'b1".to_string(),
                        UnaryOp::RedOr | UnaryOp::RedXor | UnaryOp::BitNot => "1'b0".to_string(),
                    }
                } else {
                    let op_s = self.lower_expr(operand, false, true, sink);
                    match op {
                        UnaryOp::BitNot => format!("(~{op_s})"),
                        UnaryOp::LogNot => format!("(!{op_s})"),
                        UnaryOp::RedAnd => format!("(&{op_s})"),
                        UnaryOp::RedOr => format!("(|{op_s})"),
                        UnaryOp::RedXor => format!("(^{op_s})"),
                    }
                }
            }
            Expr::Binary { op, lhs, rhs, .. } => {
                let lw = lhs.width();
                let rw = rhs.width();
                match op {
                    BinaryOp::Eq | BinaryOp::ULte | BinaryOp::UGte | BinaryOp::SLte | BinaryOp::SGte
                        if lw == 0 =>
                    {
                        "1'b1".to_string()
                    }
                    BinaryOp::Neq | BinaryOp::ULt | BinaryOp::UGt | BinaryOp::SLt | BinaryOp::SGt
                        if lw == 0 =>
                    {
                        "1'b0".to_string()
                    }
                    BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr if rw == 0 => {
                        self.lower_expr(lhs, need_ident, sensitive_ctx, sink)
                    }
                    BinaryOp::AShr => {
                        let l = self.lower_expr(lhs, false, true, sink);
                        let r = self.lower_expr(rhs, false, true, sink);
                        format!("($signed({l}) >>> {r})")
                    }
                    BinaryOp::SLt | BinaryOp::SLte | BinaryOp::SGt | BinaryOp::SGte => {
                        let l = self.lower_expr(lhs, false, true, sink);
                        let r = self.lower_expr(rhs, false, true, sink);
                        let tok = match op {
                            BinaryOp::SLt => "<",
                            BinaryOp::SLte => "<=",
                            BinaryOp::SGt => ">",
                            BinaryOp::SGte => ">=",
                            _ => unreachable!(),
                        };
                        format!("($signed({l}) {tok} $signed({r}))")
                    }
                    BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::ULt
                    | BinaryOp::ULte
                    | BinaryOp::UGt
                    | BinaryOp::UGte => {
                        let l = self.lower_expr(lhs, false, true, sink);
                        let r = self.lower_expr(rhs, false, true, sink);
                        let tok = match op {
                            BinaryOp::Eq => "==",
                            BinaryOp::Neq => "!=",
                            BinaryOp::ULt => "<",
                            BinaryOp::ULte => "<=",
                            BinaryOp::UGt => ">",
                            BinaryOp::UGte => ">=",
                            _ => unreachable!(),
                        };
                        format!("({l} {tok} {r})")
                    }
                    BinaryOp::BitAnd
                    | BinaryOp::BitOr
                    | BinaryOp::BitXor
                    | BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Rem
                    | BinaryOp::Shl
                    | BinaryOp::LShr => {
                        let child_sens = matches!(
                            op,
                            BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem | BinaryOp::Shl | BinaryOp::LShr
                        );
                        let l = self.lower_expr(lhs, false, child_sens, sink);
                        let r = self.lower_expr(rhs, false, child_sens, sink);
                        let tok = match op {
                            BinaryOp::BitAnd => "&",
                            BinaryOp::BitOr => "|",
                            BinaryOp::BitXor => "^",
                            BinaryOp::Add => "+",
                            BinaryOp::Sub => "-",
                            BinaryOp::Mul => "*",
                            BinaryOp::Div => "/",
                            BinaryOp::Rem => "%",
                            BinaryOp::Shl => "<<",
                            BinaryOp::LShr => ">>",
                            _ => unreachable!(),
                        };
                        format!("({l} {tok} {r})")
                    }
                }
            }
            Expr::Slice { operand, hi, lo } => {
                let ow = operand.width();
                if *lo == 0 && *hi + 1 == ow {
                    self.lower_expr(operand, need_ident, sensitive_ctx, sink)
                } else {
                    let base = self.lower_expr(operand, true, true, sink);
                    if hi == lo {
                        format!("{base}[{lo}]")
                    } else {
                        format!("{base}[{hi}:{lo}]")
                    }
                }
            }
            Expr::Concat { parts, .. } => {
                let rendered: Vec<String> = parts
                    .iter()
                    .filter(|p| p.width() > 0)
                    .map(|p| self.lower_expr(p, false, true, sink))
                    .collect();
                if rendered.len() == 1 {
                    rendered.into_iter().next().unwrap()
                } else {
                    format!("{{{}}}", rendered.join(", "))
                }
            }
            Expr::Repeat { operand, count, .. } => {
                let op_s = self.lower_expr(operand, false, true, sink);
                if *count == 1 {
                    op_s
                } else {
                    format!("{{{count}{{{op_s}}}}}")
                }
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                if ow == *width {
                    self.lower_expr(operand, need_ident, sensitive_ctx, sink)
                } else if ow == 0 {
                    sv_zero_literal(*width)
                } else {
                    let pad = width - ow;
                    let op_s = self.lower_expr(operand, false, true, sink);
                    format!("{{{}, {op_s}}}", sv_zero_literal(pad))
                }
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                if ow == *width {
                    self.lower_expr(operand, need_ident, sensitive_ctx, sink)
                } else if ow == 0 {
                    sv_zero_literal(*width)
                } else if ow == 1 {
                    let op_s = self.lower_expr(operand, false, true, sink);
                    format!("{{{width}{{{op_s}}}}}")
                } else {
                    let pad = width - ow;
                    let base = self.lower_expr(operand, true, true, sink);
                    let msb = ow - 1;
                    format!("{{{{{pad}{{{base}[{msb}]}}}}, {base}}}")
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                let c = self.lower_expr(cond, false, true, sink);
                let t = self.lower_expr(then_val, false, true, sink);
                let e = self.lower_expr(else_val, false, true, sink);
                format!("({c} ? {t} : {e})")
            }
            Expr::Select { .. } => unreachable!(),
        };

        if (need_ident && !is_signal) || (sensitive_ctx && is_width_sensitive) {
            self.hoist_wire(w, raw, sink)
        } else {
            raw
        }
    }
}

enum HoistTarget<'a> {
    Module,
    Comb {
        init_temps: &'a mut Vec<(String, u32)>,
        prep_stmts: &'a mut Vec<String>,
    },
}

fn is_context_width_sensitive(expr: &Expr) -> bool {
    match expr {
        Expr::Unary {
            op: UnaryOp::BitNot,
            ..
        } => true,
        Expr::Binary { op, .. } => matches!(
            op,
            BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Rem
                | BinaryOp::Shl
                | BinaryOp::LShr
                | BinaryOp::AShr
        ),
        Expr::Mux { .. } | Expr::Select { .. } => true,
        _ => false,
    }
}

fn sv_logic_prefix(width: u32) -> String {
    if width <= 1 {
        "logic ".to_string()
    } else {
        format!("logic [{}:0] ", width - 1)
    }
}

fn sv_zero_literal(width: u32) -> String {
    if width <= 1 {
        "1'b0".to_string()
    } else {
        format!("{width}'d0")
    }
}

fn sv_bit_const(c: &BitConst) -> String {
    if c.width == 0 {
        return "1'b0".to_string();
    }
    if c.bits.bytes().all(|b| b == b'0') {
        return sv_zero_literal(c.width);
    }
    format!("{}'b{}", c.width, c.bits)
}

fn alloc_unique_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut idx = 1u32;
    loop {
        let candidate = format!("{base}_{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}
