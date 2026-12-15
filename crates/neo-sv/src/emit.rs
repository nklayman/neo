use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, IrAssign, IrCombBlock, IrDesign, IrLoc, IrModule,
    IrResetKind, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt, UnaryOp,
    alloc_unique_ident, module_port_names, sanitize_ident,
};

/// Configuration options for SystemVerilog code generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SvOptions {}

/// Emits synthesizable IEEE 1800-2012/2017 SystemVerilog for all modules in `design`.
pub fn emit_sv(design: &IrDesign, _opts: &SvOptions) -> String {
    let mod_names = neo_ir::design_module_names(design);
    let child_port_names = build_child_port_name_map(design);

    let mut out = String::new();
    for (idx, module) in design.modules.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let loc = design.module_locs.get(&module.id);
        let mut emitter = ModuleEmitter::new(module, loc, &mod_names, &child_port_names);
        emitter.emit(&mut out);
    }
    out
}

/// Emits one SystemVerilog source unit per module in `design`, returning `(module_name, sv_code)` pairs.
pub fn emit_sv_split(design: &IrDesign, _opts: &SvOptions) -> Vec<(String, String)> {
    let mod_names = neo_ir::design_module_names(design);
    let child_port_names = build_child_port_name_map(design);

    design
        .modules
        .iter()
        .filter(|m| !matches!(m.implementation, neo_ir::Implementation::External))
        .map(|module| {
            let name = mod_names
                .get(&module.id)
                .cloned()
                .unwrap_or_else(|| sanitize_ident(&module.name));
            let loc = design.module_locs.get(&module.id);
            let mut out = String::new();
            let mut emitter = ModuleEmitter::new(module, loc, &mod_names, &child_port_names);
            emitter.emit(&mut out);
            (name, out)
        })
        .collect()
}

fn build_child_port_name_map(design: &IrDesign) -> HashMap<ModuleId, HashMap<String, String>> {
    let mut all = HashMap::new();
    for m in &design.modules {
        let mut pmap = HashMap::new();
        for (port, (_, emitted)) in m.ports.iter().zip(module_port_names(m)) {
            pmap.insert(port.name.clone(), emitted);
        }
        all.insert(m.id, pmap);
    }
    all
}

struct ModuleEmitter<'a> {
    module: &'a IrModule,
    loc: Option<&'a IrLoc>,
    mod_names: &'a HashMap<ModuleId, String>,
    child_port_names: &'a HashMap<ModuleId, HashMap<String, String>>,
    sig_map: HashMap<SignalId, &'a IrSignal>,
    sig_names: HashMap<SignalId, String>,
    inst_names: Vec<String>,
    used_names: HashSet<String>,
    temp_counter: u32,
    hoisted_decls: Vec<(String, u32)>,
    hoisted_assigns: Vec<String>,
    hoisted_module_exprs: HashMap<(u32, String), String>,
    hoisted_selects: Vec<String>,
    expr_depth: usize,
}

impl<'a> ModuleEmitter<'a> {
    fn new(
        module: &'a IrModule,
        loc: Option<&'a IrLoc>,
        mod_names: &'a HashMap<ModuleId, String>,
        child_port_names: &'a HashMap<ModuleId, HashMap<String, String>>,
    ) -> Self {
        let sig_map = module.signals.iter().map(|s| (s.id, s)).collect();
        let sig_names = signal_names(module);
        let mut used_names = sig_names.values().cloned().collect::<HashSet<_>>();
        // Allocate instance names from the same namespace so instances never collide with
        // signals or hoisted temporaries (_tN / _selN).
        let inst_names: Vec<String> = module
            .instances
            .iter()
            .map(|inst| {
                let base = sanitize_ident(&inst.name);
                alloc_unique_ident(&base, &mut used_names)
            })
            .collect();

        Self {
            module,
            loc,
            mod_names,
            child_port_names,
            sig_map,
            sig_names,
            inst_names,
            used_names,
            temp_counter: 0,
            hoisted_decls: Vec::new(),
            hoisted_assigns: Vec::new(),
            hoisted_module_exprs: HashMap::new(),
            hoisted_selects: Vec::new(),
            expr_depth: 0,
        }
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
        if matches!(self.module.implementation, neo_ir::Implementation::External) {
            return;
        }
        let mod_name = self
            .mod_names
            .get(&self.module.id)
            .map(String::as_str)
            .unwrap_or("module_");

        // Collect active (non-zero-width) ports.
        let mut active_ports = Vec::new();
        for port in &self.module.ports {
            let w = self.sig_map.get(&port.signal).map_or(0, |s| s.width);
            if w > 0 {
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
        for (inst_idx, inst) in self.module.instances.iter().enumerate() {
            self.emit_instance(inst_idx, inst, &mut body_insts);
        }

        // Module header & ports.
        if let Some(loc) = self.loc {
            let _ = writeln!(out, "// source: {}:{}:{}", loc.file, loc.line, loc.col);
        }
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

        // A feed-forward chain such as carry[i+1] = f(carry[i]) is acyclic
        // at bit granularity. Ask Verilator to schedule these slices separately.
        let mut split = HashSet::new();
        let mut reads = Vec::new();
        for assign in &self.module.assigns {
            if let LValue::Slice { signal, .. } = assign.lhs {
                reads.clear();
                neo_ir::opt::collect_expr_signals(&assign.rhs, &mut reads);
                if reads.contains(&signal) {
                    split.insert(signal);
                }
            }
        }
        self.emit_memory(out);
        // Internal signal declarations (wires and regs; elide 0-width).
        for sig in &self.module.signals {
            if matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) && sig.width > 0 {
                let sname = self.sig_name(sig.id);
                let hint = if split.contains(&sig.id) {
                    " /* verilator split_var */"
                } else {
                    ""
                };
                let _ = writeln!(out, "  {}{sname}{hint};", sv_logic_prefix(sig.width));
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
        for p in &self.module.properties {
            let clock = self.sig_name(p.clock);
            let pred = self.sig_name(p.predicate);
            let gate = p
                .reset
                .map(|r| format!("if (!{}) ", self.sig_name(r)))
                .unwrap_or_default();
            let msg = format!("{}:{}:{}: {}", p.loc.file, p.loc.line, p.loc.col, p.message)
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%");
            let _ = writeln!(out, "`ifndef SYNTHESIS");
            let _ = writeln!(out, "  always @(posedge {clock}) {gate}begin");
            match p.kind {
                neo_ir::PropertyKind::Assert => {
                    let _ = writeln!(out, "    assert ({pred}) else $fatal(1, \"{msg}\");");
                }
                neo_ir::PropertyKind::Assume => {
                    let _ = writeln!(out, "    assume ({pred});");
                }
                neo_ir::PropertyKind::Cover => {
                    let _ = writeln!(out, "    cover ({pred});");
                }
            }
            let _ = writeln!(out, "  end\n`endif");
        }
        out.push_str(&body_insts);

        let _ = writeln!(out, "endmodule");
    }

    fn emit_memory(&self, out: &mut String) {
        let neo_ir::Implementation::Memory {
            clock,
            depth,
            width,
            reads,
            writes,
            synchronous,
            initial,
            enable,
        } = &self.module.implementation
        else {
            return;
        };
        // On a gated clock, every update is conditional on the enable.
        let guard = enable.map_or(String::new(), |en| format!("if ({}) ", self.sig_name(en)));
        let (width, depth) = (*width, *depth);
        let aw = u32::BITS - (depth - 1).leading_zeros();
        let clock = self.sig_name(*clock);
        let _ = writeln!(out, "  logic [{}:0] _words [0:{}];", width - 1, depth - 1);
        if let Some(init) = initial {
            let _ = writeln!(
                out,
                "  initial for (integer i = 0; i < {depth}; i = i + 1) _words[i] = {};",
                sv_bit_const(init)
            );
        }
        let part = |name: &str, at: u32, w: u32, full: u32| {
            if w == 0 {
                "0".into()
            } else if w == full {
                name.to_string()
            } else if w == 1 {
                format!("{name}[{at}]")
            } else {
                format!("{name}[{}:{at}]", at + w - 1)
            }
        };
        let read = |i| {
            let idx = part("raddr", i * aw, aw, *reads * aw);
            let word = format!("_words[{idx}]");
            if depth.is_power_of_two() {
                word
            } else {
                format!("({idx} < {aw}'d{depth} ? {word} : {width}'d0)")
            }
        };
        for i in 0..*reads {
            let dst = part("rdata", i * width, width, *reads * width);
            if *synchronous {
                let _ = writeln!(
                    out,
                    "  always @(posedge {clock}) {guard}{dst} <= {};",
                    read(i)
                );
            } else {
                let _ = writeln!(out, "  assign {dst} = {};", read(i));
            }
        }
        let _ = writeln!(out, "  always @(posedge {clock}) {guard}begin");
        for i in 0..*writes {
            let idx = part("waddr", i * aw, aw, *writes * aw);
            let valid = if depth.is_power_of_two() {
                String::new()
            } else {
                format!(" && ({idx} < {aw}'d{depth})")
            };
            for lane in 0..width / 8 {
                let mask = part("wmask", i * (width / 8) + lane, 1, *writes * (width / 8));
                let src = part("wdata", i * width + lane * 8, 8, *writes * width);
                let _ = writeln!(
                    out,
                    "    if ({mask}{valid}) _words[{idx}][{}:{}] <= {src};",
                    lane * 8 + 7,
                    lane * 8
                );
            }
        }
        let _ = writeln!(out, "  end");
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
        // Pre-initialize any target that is not definitely assigned along every
        // path through the block so synthesizers and linters (e.g. Verilator -Wall)
        // never infer latches.
        let mut ordered_targets: Vec<(String, u32)> = Vec::new();
        let mut seen_targets: HashSet<String> = HashSet::new();
        let (all_written, definitely_written) =
            self.analyze_comb_stmts(&block.stmts, &mut seen_targets, &mut ordered_targets);
        let cond_inits: Vec<(String, u32)> = ordered_targets
            .into_iter()
            .filter(|(t, _)| all_written.contains(t) && !definitely_written.contains(t))
            .collect();

        let _ = writeln!(out, "  always_comb begin");
        for (target, w) in &cond_inits {
            let _ = writeln!(out, "    {target} = {};", sv_zero_literal(*w));
        }
        for (tname, w) in &init_temps {
            let _ = writeln!(out, "    {tname} = {};", sv_zero_literal(*w));
        }
        out.push_str(&stmts_buf);
        let _ = writeln!(out, "  end");
    }

    fn analyze_comb_stmts(
        &self,
        stmts: &[Stmt],
        seen_order: &mut HashSet<String>,
        ordered_targets: &mut Vec<(String, u32)>,
    ) -> (HashSet<String>, HashSet<String>) {
        let mut all_written = HashSet::new();
        let mut definitely_written = HashSet::new();
        for stmt in stmts {
            let (s_all, s_def) = self.analyze_comb_stmt(stmt, seen_order, ordered_targets);
            all_written.extend(s_all);
            definitely_written.extend(s_def);
        }
        (all_written, definitely_written)
    }

    fn analyze_comb_stmt(
        &self,
        stmt: &Stmt,
        seen_order: &mut HashSet<String>,
        ordered_targets: &mut Vec<(String, u32)>,
    ) -> (HashSet<String>, HashSet<String>) {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                let mut set = HashSet::new();
                if let Some(lhs_str) = self.format_lvalue(lhs) {
                    let w = match lhs {
                        LValue::Whole { signal } => self.sig_map.get(signal).map_or(0, |s| s.width),
                        LValue::Slice { width, .. } => *width,
                    };
                    if w > 0 {
                        if seen_order.insert(lhs_str.clone()) {
                            ordered_targets.push((lhs_str.clone(), w));
                        }
                        set.insert(lhs_str);
                    }
                }
                (set.clone(), set)
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                let (all_t, def_t) =
                    self.analyze_comb_stmts(then_stmts, seen_order, ordered_targets);
                let (all_e, def_e) =
                    self.analyze_comb_stmts(else_stmts, seen_order, ordered_targets);
                let mut all = all_t;
                all.extend(all_e);
                let def = if else_stmts.is_empty() {
                    HashSet::new()
                } else {
                    def_t.intersection(&def_e).cloned().collect()
                };
                (all, def)
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let mut all = HashSet::new();
                let mut branch_defs: Vec<HashSet<String>> = Vec::new();
                for item in items {
                    let (i_all, i_def) =
                        self.analyze_comb_stmts(&item.stmts, seen_order, ordered_targets);
                    all.extend(i_all);
                    branch_defs.push(i_def);
                }
                let (d_all, d_def) = self.analyze_comb_stmts(default, seen_order, ordered_targets);
                all.extend(d_all);

                let full = case_is_full(scrutinee.width(), items, default);
                let def = if !full {
                    HashSet::new()
                } else {
                    let items_alone_full = case_is_full(scrutinee.width(), items, &[]);
                    if !default.is_empty() || !items_alone_full {
                        branch_defs.push(d_def);
                    }
                    let mut iter = branch_defs.into_iter();
                    if let Some(first) = iter.next() {
                        iter.fold(first, |acc, b| acc.intersection(&b).cloned().collect())
                    } else {
                        HashSet::new()
                    }
                };
                (all, def)
            }
        }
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
                } else if !case_is_full(scrutinee.width(), items, default) {
                    let _ = writeln!(out, "{pad}  default: ;");
                }
                let _ = writeln!(out, "{pad}endcase");
            }
        }
    }

    fn emit_seq_block(&mut self, block: &IrSeqBlock, out: &mut String) {
        let clk_name = self.sig_name(block.clock).to_string();
        let edge = match block.edge {
            ClockEdge::Posedge => "posedge",
            ClockEdge::Negedge => "negedge",
        };
        let Some(reset) = &block.reset else {
            let mut stmts_buf = String::new();
            for stmt in &block.stmts {
                self.emit_seq_stmt(stmt, 2, &mut stmts_buf);
            }
            if stmts_buf.is_empty() {
                return;
            }
            let _ = writeln!(out, "  always_ff @({edge} {clk_name}) begin");
            out.push_str(&stmts_buf);
            let _ = writeln!(out, "  end");
            return;
        };
        let mut reset_buf = String::new();
        for stmt in &reset.stmts {
            self.emit_seq_stmt(stmt, 3, &mut reset_buf);
        }
        let mut stmts_buf = String::new();
        for stmt in &block.stmts {
            self.emit_seq_stmt(stmt, 3, &mut stmts_buf);
        }
        if reset_buf.is_empty() && stmts_buf.is_empty() {
            return;
        }
        let rst_name = self.sig_name(reset.signal).to_string();
        match reset.kind {
            IrResetKind::Sync => {
                let _ = writeln!(out, "  always_ff @({edge} {clk_name}) begin");
            }
            IrResetKind::Async => {
                let _ = writeln!(out, "  always_ff @({edge} {clk_name} or posedge {rst_name}) begin");
            }
        }
        let _ = writeln!(out, "    if ({rst_name}) begin");
        out.push_str(&reset_buf);
        if !stmts_buf.is_empty() {
            let _ = writeln!(out, "    end else begin");
            out.push_str(&stmts_buf);
        }
        let _ = writeln!(out, "    end");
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
                } else if !case_is_full(scrutinee.width(), items, default) {
                    let _ = writeln!(out, "{pad}  default: ;");
                }
                let _ = writeln!(out, "{pad}endcase");
            }
        }
    }

    fn emit_instance(&self, inst_idx: usize, inst: &neo_ir::IrInstance, out: &mut String) {
        let child_mod_name = self
            .mod_names
            .get(&inst.module)
            .map(String::as_str)
            .unwrap_or("unknown_mod");
        let inst_name = self
            .inst_names
            .get(inst_idx)
            .map(String::as_str)
            .unwrap_or("_inst");
        let child_ports = self.child_port_names.get(&inst.module);

        let mut active_conns = Vec::new();
        for (port_name, parent_sig_id) in &inst.connections {
            let parent_w = self.sig_map.get(parent_sig_id).map_or(0, |s| s.width);
            if parent_w == 0 {
                continue;
            }
            let child_port_ident = child_ports
                .and_then(|pm| pm.get(port_name))
                .cloned()
                .unwrap_or_else(|| sanitize_ident(port_name));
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
        if matches!(sink, HoistTarget::Module)
            && let Some(existing) = self.hoisted_module_exprs.get(&(width, rhs.clone()))
        {
            return existing.clone();
        }
        let tname = self.fresh_temp("_t", width);
        match sink {
            HoistTarget::Module => {
                self.hoisted_assigns
                    .push(format!("  assign {tname} = {rhs};\n"));
                self.hoisted_module_exprs
                    .insert((width, rhs), tname.clone());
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
        let depth = self.expr_depth;
        self.expr_depth = depth + 1;
        let out = self.lower_expr_inner(expr, need_ident, sensitive_ctx, sink, depth);
        self.expr_depth = depth;
        out
    }

    fn lower_expr_inner(
        &mut self,
        expr: &Expr,
        need_ident: bool,
        sensitive_ctx: bool,
        sink: &mut HoistTarget<'_>,
        depth: usize,
    ) -> String {
        let w = expr.width();

        // Always hoist Select into a temporary driven by a unique case block.
        if let Expr::Select {
            index,
            elements,
            default_zero,
            width,
        } = expr
        {
            let idx_str = self.lower_expr(index, false, true, sink);
            let idx_w = index.width();
            let elems: Vec<String> = elements
                .iter()
                .map(|e| self.lower_expr(e, false, false, sink))
                .collect();
            let (case_arms, default_val) = if *default_zero {
                (&elems[..], sv_zero_literal(*width))
            } else if let Some((last, init)) = elems.split_last() {
                (init, last.clone())
            } else {
                (&elems[..], sv_zero_literal(*width))
            };
            let tname = self.fresh_temp("_sel", *width);
            match sink {
                HoistTarget::Module => {
                    let mut buf = String::new();
                    let _ = writeln!(buf, "  always_comb begin");
                    let _ = writeln!(buf, "    unique case ({idx_str})");
                    for (i, e) in case_arms.iter().enumerate() {
                        let _ = writeln!(buf, "      {idx_w}'d{i}: {tname} = {e};");
                    }
                    let _ = writeln!(buf, "      default: {tname} = {default_val};");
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
                    for (i, e) in case_arms.iter().enumerate() {
                        prep_stmts.push(format!("  {idx_w}'d{i}: {tname} = {e};"));
                    }
                    prep_stmts.push(format!("  default: {tname} = {default_val};"));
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
                        // Always hoist AShr into its own typed temporary assignment with a plain
                        // W-bit LHS identifier so IEEE 1800 context-determined unsignedness from
                        // enclosing expressions (e.g. `(x >>> s) + y`) can never silently turn
                        // `>>>` into a logical right shift.
                        let l = self.lower_expr(lhs, true, true, sink);
                        let r = self.lower_expr(rhs, false, true, sink);
                        return self.hoist_wire(w, format!("($signed({l}) >>> {r})"), sink);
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
                let mut cur_op = operand.as_ref();
                let mut eff_lo = *lo;
                let mut eff_hi = *hi;
                while let Expr::Slice {
                    operand: inner,
                    lo: inner_lo,
                    ..
                } = cur_op
                {
                    eff_lo += inner_lo;
                    eff_hi += inner_lo;
                    cur_op = inner.as_ref();
                }
                let ow = cur_op.width();
                if eff_lo == 0 && eff_hi + 1 == ow {
                    self.lower_expr(cur_op, need_ident, sensitive_ctx, sink)
                } else if eff_lo == 0
                    && matches!(
                        cur_op,
                        Expr::Binary {
                            op: BinaryOp::LShr,
                            ..
                        }
                    )
                {
                    let shifted = self.lower_expr(cur_op, false, false, sink);
                    format!("{}'({shifted})", eff_hi + 1)
                } else {
                    let base = self.lower_expr(cur_op, true, true, sink);
                    if eff_hi == eff_lo {
                        format!("{base}[{eff_lo}]")
                    } else {
                        format!("{base}[{eff_hi}:{eff_lo}]")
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

        let is_const = matches!(expr, Expr::Const(_));
        let periodic_hoist = depth > 0 && depth.is_multiple_of(24) && !is_signal && !is_const;
        if (need_ident && !is_signal) || (sensitive_ctx && is_width_sensitive) || periodic_hoist {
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

fn case_is_full(scrutinee_width: u32, items: &[neo_ir::CaseItem], default: &[Stmt]) -> bool {
    if !default.is_empty() {
        return true;
    }
    if scrutinee_width == 0 || scrutinee_width > 16 {
        return false;
    }
    let total = 1usize << scrutinee_width;
    let mut covered = HashSet::new();
    for item in items {
        for pat in &item.patterns {
            if let Some(v) = pat.as_u128() {
                covered.insert(v);
            }
        }
    }
    covered.len() >= total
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

/// Formats a strictly two-state [`BitConst`] as a sized SystemVerilog literal.
fn sv_bit_const(c: &BitConst) -> String {
    debug_assert!(
        c.bits.bytes().all(|b| b == b'0' || b == b'1'),
        "BitConst must be strictly two-state, got \"{}\"",
        c.bits
    );
    if c.width == 0 {
        return "1'b0".to_string();
    }
    if c.bits.bytes().all(|b| b == b'0') {
        return sv_zero_literal(c.width);
    }
    if c.width > 16 {
        return format!("{}'h{}", c.width, bin_to_hex(&c.bits));
    }
    format!("{}'b{}", c.width, c.bits)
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

/// The same keyword escaping and collision resolution used by the SV writer.
pub fn signal_names(module: &IrModule) -> HashMap<SignalId, String> {
    let mut names = HashMap::new();
    let mut used = HashSet::new();
    // Allocate port names first, consistently with FIRRTL and ROHD.
    for (id, name) in module_port_names(module) {
        used.insert(name.clone());
        names.insert(id, name);
    }
    for sig in &module.signals {
        names.entry(sig.id).or_insert_with(|| {
            alloc_unique_ident(&sanitize_ident(&sig.name), &mut used)
        });
    }
    names
}
