use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IrAssign, IrCombBlock, IrDesign, IrLoc, IrModule,
    IrModuleDebug, IrModuleTiming, IrResetKind, IrSeqBlock, IrSignal, IrTiming, LValue, ModuleId,
    PortDir, SignalId, SignalKind, Stmt, UnaryOp, alloc_unique_ident, module_port_names,
    sanitize_ident,
};

/// Configuration options for SystemVerilog code generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvOptions {
    /// Emit provenance headers, layout/timing comments, and non-obvious annotations.
    pub emit_comments: bool,
}

impl Default for SvOptions {
    fn default() -> Self {
        Self { emit_comments: true }
    }
}

/// Emits synthesizable IEEE 1800-2012/2017 SystemVerilog for all modules in `design`.
pub fn emit_sv(design: &IrDesign, opts: &SvOptions) -> String {
    let mod_names = neo_ir::design_module_names(design);
    let child_port_names = build_child_port_name_map(design);
    let child_signal_names = build_child_signal_name_map(design);
    let mut reset_kind_cache = HashMap::new();

    let mut out = String::new();
    for (idx, module) in design.modules.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let loc = design.module_locs.get(&module.id);
        let debug = design.module_debug.get(&module.id);
        let timing = design.module_timing.get(&module.id);
        let (sync_rsts, async_rsts) =
            collect_module_reset_kinds(design, module.id, &mut reset_kind_cache);
        let mixed_resets: HashSet<SignalId> = sync_rsts.intersection(&async_rsts).copied().collect();
        let mut emitter = ModuleEmitter::new(
            module,
            loc,
            debug,
            timing,
            opts.emit_comments,
            &mod_names,
            &child_port_names,
            &child_signal_names,
            mixed_resets,
        );
        emitter.emit(&mut out);
    }
    out
}

/// Emits one SystemVerilog source unit per module in `design`, returning `(module_name, sv_code)` pairs.
pub fn emit_sv_split(design: &IrDesign, opts: &SvOptions) -> Vec<(String, String)> {
    let mod_names = neo_ir::design_module_names(design);
    let child_port_names = build_child_port_name_map(design);
    let child_signal_names = build_child_signal_name_map(design);
    let mut reset_kind_cache = HashMap::new();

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
            let debug = design.module_debug.get(&module.id);
            let timing = design.module_timing.get(&module.id);
            let (sync_rsts, async_rsts) =
                collect_module_reset_kinds(design, module.id, &mut reset_kind_cache);
            let mixed_resets: HashSet<SignalId> =
                sync_rsts.intersection(&async_rsts).copied().collect();
            let mut out = String::new();
            let mut emitter = ModuleEmitter::new(
                module,
                loc,
                debug,
                timing,
                opts.emit_comments,
                &mod_names,
                &child_port_names,
                &child_signal_names,
                mixed_resets,
            );
            emitter.emit(&mut out);
            (name, out)
        })
        .collect()
}

fn collect_module_reset_kinds(
    design: &IrDesign,
    mod_id: ModuleId,
    cache: &mut HashMap<ModuleId, (HashSet<SignalId>, HashSet<SignalId>)>,
) -> (HashSet<SignalId>, HashSet<SignalId>) {
    if let Some(cached) = cache.get(&mod_id) {
        return cached.clone();
    }
    // Insert an empty entry first so cyclic unverified IR cannot infinitely recurse.
    cache.insert(mod_id, (HashSet::new(), HashSet::new()));
    let mut sync_resets = HashSet::new();
    let mut async_resets = HashSet::new();
    if let Some(module) = design.module(mod_id) {
        for sb in &module.seq_blocks {
            if let Some(rst) = &sb.reset {
                match rst.kind {
                    IrResetKind::Sync => {
                        sync_resets.insert(rst.signal);
                    }
                    IrResetKind::Async => {
                        async_resets.insert(rst.signal);
                    }
                }
            }
        }
        for inst in &module.instances {
            let (child_sync, child_async) = collect_module_reset_kinds(design, inst.module, cache);
            if let Some(child_mod) = design.module(inst.module) {
                for (port_name, parent_sig) in &inst.connections {
                    if let Some(cp) = child_mod.port_by_name(port_name) {
                        if child_sync.contains(&cp.signal) {
                            sync_resets.insert(*parent_sig);
                        }
                        if child_async.contains(&cp.signal) {
                            async_resets.insert(*parent_sig);
                        }
                    }
                }
            }
        }
    }
    cache.insert(mod_id, (sync_resets.clone(), async_resets.clone()));
    (sync_resets, async_resets)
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

fn build_child_signal_name_map(design: &IrDesign) -> HashMap<ModuleId, HashSet<String>> {
    let mut all = HashMap::new();
    for m in &design.modules {
        let sigs: HashSet<String> = signal_names(m).into_values().collect();
        all.insert(m.id, sigs);
    }
    all
}

fn alloc_instance_name(
    base: &str,
    used_names: &mut HashSet<String>,
    child_sigs: Option<&HashSet<String>>,
) -> String {
    let collides = |cand: &str| {
        used_names.contains(cand) || child_sigs.is_some_and(|s| s.contains(cand))
    };
    if !collides(base) {
        used_names.insert(base.to_string());
        return base.to_string();
    }
    // Prefix hierarchical collisions with `u_` first so Verilator `-Wall` does
    // not report `VARHIDDEN` when an instance shadows a child signal or port.
    let preferred = if child_sigs.is_some_and(|s| s.contains(base)) {
        format!("u_{base}")
    } else {
        base.to_string()
    };
    if !collides(&preferred) {
        used_names.insert(preferred.clone());
        return preferred;
    }
    let mut idx = 1usize;
    loop {
        let cand = format!("{preferred}_{idx}");
        if !collides(&cand) {
            used_names.insert(cand.clone());
            return cand;
        }
        idx += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Prec {
    Ternary = 1,
    BitOr = 2,
    BitXor = 3,
    BitAnd = 4,
    Equality = 5,
    Relational = 6,
    Shift = 7,
    AddSub = 8,
    MulDiv = 9,
    Unary = 10,
    Atom = 11,
}

impl Prec {
    fn next(self) -> Self {
        match self {
            Self::Ternary => Self::BitOr,
            Self::BitOr => Self::BitXor,
            Self::BitXor => Self::BitAnd,
            Self::BitAnd => Self::Equality,
            Self::Equality => Self::Relational,
            Self::Relational => Self::Shift,
            Self::Shift => Self::AddSub,
            Self::AddSub => Self::MulDiv,
            Self::MulDiv => Self::Unary,
            Self::Unary | Self::Atom => Self::Atom,
        }
    }
}

struct ModuleEmitter<'a> {
    module: &'a IrModule,
    loc: Option<&'a IrLoc>,
    debug: Option<&'a IrModuleDebug>,
    timing: Option<&'a IrModuleTiming>,
    emit_comments: bool,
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
    localparams: Vec<(String, u32, u64)>,
    localparam_lookup: HashMap<(String, u32, u64), String>,
    has_reset_seq: bool,
    has_unreset_seq: bool,
    mixed_resets: HashSet<SignalId>,
    expr_depth: usize,
}

impl<'a> ModuleEmitter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        module: &'a IrModule,
        loc: Option<&'a IrLoc>,
        debug: Option<&'a IrModuleDebug>,
        timing: Option<&'a IrModuleTiming>,
        emit_comments: bool,
        mod_names: &'a HashMap<ModuleId, String>,
        child_port_names: &'a HashMap<ModuleId, HashMap<String, String>>,
        child_signal_names: &'a HashMap<ModuleId, HashSet<String>>,
        mixed_resets: HashSet<SignalId>,
    ) -> Self {
        let sig_map = module.signals.iter().map(|s| (s.id, s)).collect();
        let sig_names = signal_names(module);
        let mut used_names = sig_names.values().cloned().collect::<HashSet<_>>();
        // Allocate instance names from the same namespace so instances never collide with
        // signals, hoisted temporaries (_tN / _selN), or child signal/port names (VARHIDDEN).
        let inst_names: Vec<String> = module
            .instances
            .iter()
            .map(|inst| {
                let base = sanitize_ident(&inst.name);
                alloc_instance_name(&base, &mut used_names, child_signal_names.get(&inst.module))
            })
            .collect();
        let has_reset_seq = module.seq_blocks.iter().any(|s| s.reset.is_some());
        let has_unreset_seq = module.seq_blocks.iter().any(|s| s.reset.is_none());

        Self {
            module,
            loc,
            debug,
            timing,
            emit_comments,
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
            localparams: Vec::new(),
            localparam_lookup: HashMap::new(),
            has_reset_seq,
            has_unreset_seq,
            mixed_resets,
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
        if matches!(self.module.implementation, neo_ir::Implementation::ClockGate) {
            let mod_name = self
                .mod_names
                .get(&self.module.id)
                .map(String::as_str)
                .unwrap_or("neo_clock_gate");
            let _ = writeln!(out, "module {mod_name} (");
            let _ = writeln!(out, "  input  logic clk,");
            let _ = writeln!(out, "  input  logic en,");
            let _ = writeln!(out, "  output logic gclk");
            let _ = writeln!(out, ");");
            let _ = writeln!(out, "  logic en_latched;");
            let _ = writeln!(out, "  always_latch begin");
            let _ = writeln!(out, "    if (!clk) en_latched = en;");
            let _ = writeln!(out, "  end");
            let _ = writeln!(out, "  assign gclk = clk & en_latched;");
            let _ = writeln!(out, "endmodule");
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
        if self.emit_comments {
            if let Some(loc) = self.loc {
                if let Some(summary) = self.debug.and_then(|d| d.spec_summary.as_deref()) {
                    let _ = writeln!(
                        out,
                        "// source: {}:{}:{} ({summary})",
                        loc.file, loc.line, loc.col
                    );
                } else {
                    let _ = writeln!(out, "// source: {}:{}:{}", loc.file, loc.line, loc.col);
                }
            } else if let Some(summary) = self.debug.and_then(|d| d.spec_summary.as_deref()) {
                let _ = writeln!(out, "// params: {summary}");
            }
        }
        let mut iface_headers: HashMap<SignalId, String> = HashMap::new();
        if self.emit_comments {
            for iface in &self.module.interfaces {
                if let Some(first_sig) = iface
                    .fields
                    .iter()
                    .find(|f| self.sig_map.get(&f.signal).is_some_and(|s| s.width > 0))
                    .map(|f| f.signal)
                {
                    iface_headers.insert(
                        first_sig,
                        format!("  // interface {} ({})", iface.name, iface.interface_type),
                    );
                }
            }
        }
        if active_ports.is_empty() {
            let _ = writeln!(out, "module {mod_name};");
        } else {
            let _ = writeln!(out, "module {mod_name} (");
            for (idx, (port, w)) in active_ports.iter().enumerate() {
                if let Some(hdr) = iface_headers.get(&port.signal) {
                    let _ = writeln!(out, "{hdr}");
                }
                let dir = match port.dir {
                    PortDir::Input => "input",
                    PortDir::Output => "output",
                };
                let pname = self.sig_name(port.signal);
                let comma = if idx + 1 < active_ports.len() { "," } else { "" };
                let comment = self
                    .sig_map
                    .get(&port.signal)
                    .and_then(|sig| self.signal_inline_comment(sig))
                    .map(|c| format!("  // {c}"))
                    .unwrap_or_default();
                let is_mixed_rst = self.mixed_resets.contains(&port.signal);
                if is_mixed_rst {
                    let _ = writeln!(out, "  /* verilator lint_off SYNCASYNCNET */");
                }
                let _ = writeln!(out, "  {dir} {}{pname}{comma}{comment}", sv_logic_prefix(*w));
                if is_mixed_rst {
                    let _ = writeln!(out, "  /* verilator lint_on SYNCASYNCNET */");
                }
            }
            let _ = writeln!(out, ");");
        }

        // Localparams (only those referenced by this module, avoiding UNUSEDPARAM warnings).
        for (pname, width, val) in &self.localparams {
            let decl = sv_bit_const(&BitConst::from_u64(*val, *width));
            if *width == 1 {
                let _ = writeln!(out, "  localparam logic {pname} = {decl};");
            } else {
                let _ = writeln!(out, "  localparam logic [{}:0] {pname} = {decl};", *width - 1);
            }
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
                let comment = self
                    .signal_inline_comment(sig)
                    .map(|c| format!("  // {c}"))
                    .unwrap_or_default();
                let is_mixed_rst = self.mixed_resets.contains(&sig.id);
                if is_mixed_rst {
                    let _ = writeln!(out, "  /* verilator lint_off SYNCASYNCNET */");
                }
                let _ = writeln!(out, "  {}{sname}{hint};{comment}", sv_logic_prefix(sig.width));
                if is_mixed_rst {
                    let _ = writeln!(out, "  /* verilator lint_on SYNCASYNCNET */");
                }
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
            let _ = writeln!(out, "`ifndef SYNTHESIS");
            let _ = writeln!(out, "  always @(posedge {clock}) {gate}begin");
            match p.kind {
                neo_ir::PropertyKind::Assert => {
                    let raw_msg =
                        format!("{}:{}:{}: {}", p.loc.file, p.loc.line, p.loc.col, p.message);
                    let msg = escape_sv_string(&raw_msg);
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
            read_clock,
            read_enable,
        } = &self.module.implementation
        else {
            return;
        };
        // On a gated clock, every update is conditional on its enable.
        let wr_guard = enable.map_or(String::new(), |en| format!("if ({}) ", self.sig_name(en)));
        let rd_en = if read_clock.is_some() {
            *read_enable
        } else {
            *enable
        };
        let rd_guard = rd_en.map_or(String::new(), |en| format!("if ({}) ", self.sig_name(en)));
        let (width, depth) = (*width, *depth);
        let aw = u32::BITS - (depth - 1).leading_zeros();
        let wr_clock = self.sig_name(*clock);
        let rd_clock = self.sig_name(read_clock.unwrap_or(*clock));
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
                    "  always @(posedge {rd_clock}) {rd_guard}{dst} <= {};",
                    read(i)
                );
            } else {
                let _ = writeln!(out, "  assign {dst} = {};", read(i));
            }
        }
        let _ = writeln!(out, "  always @(posedge {wr_clock}) {wr_guard}begin");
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

    fn resolve_lvalue_hw_type(&self, lhs: &LValue) -> Option<&'a HwType> {
        match lhs {
            LValue::Whole { signal } => self.sig_map.get(signal).map(|s| &s.hw_type),
            LValue::Slice { signal, lo, width } => {
                let sig = self.sig_map.get(signal)?;
                if *lo == 0 && *width == sig.width {
                    Some(&sig.hw_type)
                } else {
                    sig.hw_type
                        .resolve_slice_type(*lo, *width)
                        .or_else(|| sig.hw_type.resolve_union_tag(*lo, *width))
                }
            }
        }
    }

    fn try_symbolic_const(&mut self, ty: &HwType, c: &BitConst) -> Option<String> {
        let val_u128 = c.as_u128()?;
        let val = u64::try_from(val_u128).ok()?;
        let (type_name, expected_w, variant_name) = match ty {
            HwType::Enum {
                name,
                width,
                variants,
            } => {
                if *width == 0 || *width != c.width {
                    return None;
                }
                let v = variants.iter().find(|v| v.value == val)?;
                (name.as_str(), *width, v.name.as_str())
            }
            HwType::Union {
                name,
                tag_width,
                variants,
                ..
            } => {
                if name == "Option" || variants.len() < 2 || *tag_width == 0 || *tag_width != c.width {
                    return None;
                }
                let v = variants.iter().find(|v| v.tag == val)?;
                (name.as_str(), *tag_width, v.name.as_str())
            }
            _ => return None,
        };
        let raw_param = format!(
            "{}_{}",
            type_name.to_ascii_uppercase(),
            variant_name.to_ascii_uppercase()
        );
        let base_ident = sanitize_ident(&raw_param);
        let key = (base_ident.clone(), expected_w, val);
        if let Some(existing) = self.localparam_lookup.get(&key) {
            return Some(existing.clone());
        }
        let pname = alloc_unique_ident(&base_ident, &mut self.used_names);
        self.localparam_lookup.insert(key, pname.clone());
        self.localparams.push((pname.clone(), expected_w, val));
        Some(pname)
    }

    fn signal_inline_comment(&self, sig: &IrSignal) -> Option<String> {
        if !self.emit_comments {
            return None;
        }
        let mut parts = Vec::new();
        if let Some(layout) = sig.hw_type.describe_layout() {
            parts.push(layout);
        }
        if let Some(IrTiming::SingleCycle { offset, .. }) =
            self.timing.and_then(|t| t.signal_timings.get(&sig.id))
            && *offset != 0
        {
            if *offset > 0 {
                parts.push(format!("t+{offset}"));
            } else {
                parts.push(format!("t{offset}"));
            }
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
                        if let Some(path) = sig.hw_type.format_bit_range_path(sname, eff_lo, w)
                            && !paths.contains(&path)
                        {
                            paths.push(path);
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

    fn format_assign_comment(&self, lhs: &LValue, rhs: &Expr, used_sym: bool) -> String {
        if !self.emit_comments {
            return String::new();
        }
        let mut notes: Vec<String> = Vec::new();
        if !used_sym
            && let Expr::Const(c) = rhs
            && let Some(ty) = self.resolve_lvalue_hw_type(lhs)
            && let Some(desc) = describe_const_for_type(ty, c)
        {
            notes.push(desc);
        }

        let mut slice_paths = Vec::new();
        if let LValue::Slice { signal, lo, width } = lhs
            && let Some(sig) = self.sig_map.get(signal)
            && is_comment_aggregate_type(&sig.hw_type)
        {
            let sname = self.sig_name(*signal);
            if let Some(path) = sig.hw_type.format_bit_range_path(sname, *lo, *width) {
                slice_paths.push(path);
            }
        }
        self.collect_slice_paths_in_expr(rhs, &mut slice_paths);
        if !slice_paths.is_empty() {
            let truncated = if slice_paths.len() > 3 {
                format!("{}, ...", slice_paths[..3].join(", "))
            } else {
                slice_paths.join(", ")
            };
            notes.push(truncated);
        }

        if notes.is_empty() {
            String::new()
        } else {
            format!("  // {}", notes.join("; "))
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

    fn emit_assign(&mut self, assign: &IrAssign, out: &mut String) {
        let Some(lhs_str) = self.format_lvalue(&assign.lhs) else {
            return;
        };
        if assign.rhs.width() == 0 {
            return;
        }
        let mut used_sym = false;
        let rhs_str = if let Expr::Const(c) = &assign.rhs
            && let Some(ty) = self.resolve_lvalue_hw_type(&assign.lhs)
            && let Some(pname) = self.try_symbolic_const(ty, c)
        {
            used_sym = true;
            pname
        } else {
            self.lower_expr_module(&assign.rhs, false, false)
        };
        let comment = self.format_assign_comment(&assign.lhs, &assign.rhs, used_sym);
        let _ = writeln!(out, "  assign {lhs_str} = {rhs_str};{comment}");
    }

    fn emit_comb_block(&mut self, block: &IrCombBlock, out: &mut String) {
        let mut init_temps: Vec<(String, u32)> = Vec::new();
        let mut stmts_buf = String::new();
        {
            let mut prep_stmts = Vec::new();
            let mut target = HoistTarget::Comb {
                init_temps: &mut init_temps,
                prep_stmts: &mut prep_stmts,
            };
            self.emit_stmts(&block.stmts, 2, &mut target, &mut stmts_buf);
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

        if self.emit_comments
            && let Some(name) = block.name.as_deref()
            && name != "comb"
        {
            let _ = writeln!(out, "  // comb: {name}");
        }
        let _ = writeln!(out, "  always_comb begin");
        if self.emit_comments && !cond_inits.is_empty() {
            let _ = writeln!(out, "    // default zeros to prevent latches");
        }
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

    fn lower_stmt_expr(
        &mut self,
        expr: &Expr,
        unsigned_ctx: bool,
        pad: &str,
        target: &mut HoistTarget<'_>,
        out: &mut String,
    ) -> String {
        let rendered = self.lower_expr(expr, false, unsigned_ctx, target, Prec::Ternary);
        if let HoistTarget::Comb { prep_stmts, .. } = target {
            for line in prep_stmts.drain(..) {
                let _ = writeln!(out, "{pad}{line}");
            }
        }
        rendered
    }

    fn emit_stmts(
        &mut self,
        stmts: &[Stmt],
        indent: usize,
        target: &mut HoistTarget<'_>,
        out: &mut String,
    ) {
        let pad = "  ".repeat(indent);
        let mut i = 0;
        while i < stmts.len() {
            if let Some((consumed, run)) = match_decoded_write_run(&stmts[i..]) {
                self.emit_decoded_write_run(&run, &pad, target, out);
                i += consumed;
                continue;
            }
            self.emit_stmt(&stmts[i], indent, target, out);
            i += 1;
        }
    }

    fn emit_decoded_write_run(
        &mut self,
        run: &DecodedWriteRun<'_>,
        pad: &str,
        target: &mut HoistTarget<'_>,
        out: &mut String,
    ) {
        let Some(base_sig) = self.sig_map.get(&run.base_sig) else {
            return;
        };
        let base_w = base_sig.width;
        let base_name = self.sig_name(run.base_sig).to_string();
        let assign_op = match target {
            HoistTarget::Comb { .. } => "=",
            HoistTarget::Module => "<=",
        };

        let idx_w = run.index.width();
        let off_w = clog2(base_w).max(1);
        let full_cov = idx_w < 31 && (1u32 << idx_w) <= run.count;
        let need_idx_hoist = !is_simple_sig_or_sig_slice(run.index)
            && (!full_cov || idx_w > off_w || run.stride > 1);
        let idx_s = self.lower_expr(
            run.index,
            need_idx_hoist,
            true,
            target,
            Prec::Unary,
        );
        let rhs_s = self.lower_expr(run.rhs, false, false, target, Prec::Ternary);
        let mut idx_off = self.format_sized_index(run.index, &idx_s, idx_w, off_w, target);
        if let HoistTarget::Comb { prep_stmts, .. } = target {
            for line in prep_stmts.drain(..) {
                let _ = writeln!(out, "{pad}{line}");
            }
        }
        if idx_off.is_empty() {
            idx_off = idx_s.clone();
        }
        let target_lhs = if run.elem_w == 1 && run.base_lo == 0 && run.stride == 1 {
            format!("{base_name}[{idx_off}]")
        } else {
            let off_expr = format_strided_offset(run.base_lo, run.stride, &idx_off, off_w);
            format!("{base_name}[{off_expr} +: {}]", run.elem_w)
        };
        if full_cov {
            let _ = writeln!(out, "{pad}{target_lhs} {assign_op} {rhs_s};");
        } else {
            let _ = writeln!(out, "{pad}if ({idx_s} < {idx_w}'d{}) begin", run.count);
            let _ = writeln!(out, "{pad}  {target_lhs} {assign_op} {rhs_s};");
            let _ = writeln!(out, "{pad}end");
        }
    }

    fn emit_1bit_case_as_if(
        &mut self,
        scrutinee: &Expr,
        items: &[neo_ir::CaseItem],
        default: &[Stmt],
        indent: usize,
        target: &mut HoistTarget<'_>,
        out: &mut String,
    ) -> bool {
        if scrutinee.width() != 1 || items.is_empty() || items.len() > 2 {
            return false;
        }
        let mut arm_true: Option<&[Stmt]> = None;
        let mut arm_false: Option<&[Stmt]> = None;
        for item in items {
            if item.patterns.len() != 1 {
                return false;
            }
            match item.patterns[0].as_u128() {
                Some(1) if arm_true.is_none() => arm_true = Some(&item.stmts),
                Some(0) if arm_false.is_none() => arm_false = Some(&item.stmts),
                _ => return false,
            }
        }
        let on_true = arm_true.unwrap_or(default);
        let on_false = arm_false.unwrap_or(default);
        let pad = "  ".repeat(indent);
        if on_true.is_empty() && on_false.is_empty() {
            return true;
        }
        let opt_tags = self.emit_comments.then(|| {
            if matches!(
                self.resolve_expr_hw_type(scrutinee),
                Some(HwType::Union { name, .. }) if name == "Option"
            ) {
                Some(("  // Option::Valid", "  // Option::Invalid"))
            } else {
                None
            }
        }).flatten();
        if on_true.is_empty() {
            let neg_cond = Expr::Unary {
                op: UnaryOp::LogNot,
                operand: Box::new(scrutinee.clone()),
                width: 1,
            };
            let cond_str = self.lower_stmt_expr(&neg_cond, true, &pad, target, out);
            let comment = opt_tags.map(|(_, f)| f).unwrap_or("");
            let _ = writeln!(out, "{pad}if ({cond_str}) begin{comment}");
            self.emit_stmts(on_false, indent + 1, target, out);
            let _ = writeln!(out, "{pad}end");
            return true;
        }
        let cond_str = self.lower_stmt_expr(scrutinee, true, &pad, target, out);
        let then_comment = opt_tags.map(|(t, _)| t).unwrap_or("");
        let _ = writeln!(out, "{pad}if ({cond_str}) begin{then_comment}");
        self.emit_stmts(on_true, indent + 1, target, out);
        if on_false.is_empty() {
            let _ = writeln!(out, "{pad}end");
        } else if let [Stmt::If {
            cond: e_cond,
            then_stmts: e_then,
            else_stmts: e_else,
        }] = on_false
        {
            self.emit_else_if_chain(e_cond, e_then, e_else, indent, target, out);
        } else {
            let else_comment = opt_tags.map(|(_, f)| f).unwrap_or("");
            let _ = writeln!(out, "{pad}end else begin{else_comment}");
            self.emit_stmts(on_false, indent + 1, target, out);
            let _ = writeln!(out, "{pad}end");
        }
        true
    }

    fn emit_else_if_chain<'b>(
        &mut self,
        mut cond: &'b Expr,
        mut then_stmts: &'b [Stmt],
        mut else_stmts: &'b [Stmt],
        indent: usize,
        target: &mut HoistTarget<'_>,
        out: &mut String,
    ) {
        let pad = "  ".repeat(indent);
        loop {
            let cond_str = self.lower_expr(cond, false, true, target, Prec::Ternary);
            let has_prep = matches!(
                target,
                HoistTarget::Comb { prep_stmts, .. } if !prep_stmts.is_empty()
            );
            if has_prep {
                let _ = writeln!(out, "{pad}end else begin");
                let inner_pad = "  ".repeat(indent + 1);
                if let HoistTarget::Comb { prep_stmts, .. } = target {
                    for line in prep_stmts.drain(..) {
                        let _ = writeln!(out, "{inner_pad}{line}");
                    }
                }
                let _ = writeln!(out, "{inner_pad}if ({cond_str}) begin");
                self.emit_stmts(then_stmts, indent + 2, target, out);
                if else_stmts.is_empty() {
                    let _ = writeln!(out, "{inner_pad}end");
                } else {
                    let _ = writeln!(out, "{inner_pad}end else begin");
                    self.emit_stmts(else_stmts, indent + 2, target, out);
                    let _ = writeln!(out, "{inner_pad}end");
                }
                let _ = writeln!(out, "{pad}end");
                return;
            }
            let _ = writeln!(out, "{pad}end else if ({cond_str}) begin");
            self.emit_stmts(then_stmts, indent + 1, target, out);
            if else_stmts.is_empty() {
                let _ = writeln!(out, "{pad}end");
                return;
            } else if let [Stmt::If {
                cond: next_cond,
                then_stmts: next_then,
                else_stmts: next_else,
            }] = else_stmts
            {
                cond = next_cond;
                then_stmts = next_then;
                else_stmts = next_else;
            } else {
                let _ = writeln!(out, "{pad}end else begin");
                self.emit_stmts(else_stmts, indent + 1, target, out);
                let _ = writeln!(out, "{pad}end");
                return;
            }
        }
    }

    fn emit_stmt(
        &mut self,
        stmt: &Stmt,
        indent: usize,
        target: &mut HoistTarget<'_>,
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
                // For sequential blocks (HoistTarget::Module), all RHS reads in always_ff observe
                // pre-edge values, so hoisting temps to combinational wires preserves exact
                // semantics without blocking '=' in always_ff.
                let mut used_sym = false;
                let rhs_str = if let Expr::Const(c) = rhs
                    && let Some(ty) = self.resolve_lvalue_hw_type(lhs)
                    && let Some(pname) = self.try_symbolic_const(ty, c)
                {
                    used_sym = true;
                    pname
                } else {
                    self.lower_stmt_expr(rhs, false, &pad, target, out)
                };
                let assign_op = match target {
                    HoistTarget::Comb { .. } => "=",
                    HoistTarget::Module => "<=",
                };
                let comment = self.format_assign_comment(lhs, rhs, used_sym);
                let _ = writeln!(out, "{pad}{lhs_str} {assign_op} {rhs_str};{comment}");
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let cond_str = self.lower_stmt_expr(cond, true, &pad, target, out);
                let _ = writeln!(out, "{pad}if ({cond_str}) begin");
                self.emit_stmts(then_stmts, indent + 1, target, out);
                if else_stmts.is_empty() {
                    let _ = writeln!(out, "{pad}end");
                } else if let [Stmt::If {
                    cond: e_cond,
                    then_stmts: e_then,
                    else_stmts: e_else,
                }] = else_stmts.as_slice()
                {
                    self.emit_else_if_chain(e_cond, e_then, e_else, indent, target, out);
                } else {
                    let _ = writeln!(out, "{pad}end else begin");
                    self.emit_stmts(else_stmts, indent + 1, target, out);
                    let _ = writeln!(out, "{pad}end");
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => {
                if self.emit_1bit_case_as_if(scrutinee, items, default, indent, target, out) {
                    return;
                }
                let scr_ty = self.resolve_expr_hw_type(scrutinee);
                let masked_pats = self
                    .emit_comments
                    .then(|| self.find_masked_case_patterns(items))
                    .flatten();
                let scr_str = self.lower_stmt_expr(scrutinee, true, &pad, target, out);
                let kw = if *unique { "unique case" } else { "case" };
                let _ = writeln!(out, "{pad}{kw} ({scr_str})");
                for (arm_idx, item) in items.iter().enumerate() {
                    let pats: Vec<String> = item
                        .patterns
                        .iter()
                        .map(|pat| {
                            scr_ty
                                .and_then(|ty| self.try_symbolic_const(ty, pat))
                                .unwrap_or_else(|| sv_bit_const(pat))
                        })
                        .collect();
                    let comment = masked_pats
                        .and_then(|ps| {
                            let one_pos = item
                                .patterns
                                .first()
                                .and_then(|p| p.bits.chars().position(|c| c == '1'))
                                .unwrap_or(arm_idx);
                            ps.get(one_pos)
                        })
                        .map(|pat| format!("  // pattern: {pat}"))
                        .unwrap_or_default();
                    let _ = writeln!(out, "{pad}  {}: begin{comment}", pats.join(", "));
                    self.emit_stmts(&item.stmts, indent + 2, target, out);
                    let _ = writeln!(out, "{pad}  end");
                }
                if !default.is_empty() {
                    let _ = writeln!(out, "{pad}  default: begin");
                    self.emit_stmts(default, indent + 2, target, out);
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
        let mut target = HoistTarget::Module;
        let Some(reset) = &block.reset else {
            let mut stmts_buf = String::new();
            self.emit_stmts(&block.stmts, 2, &mut target, &mut stmts_buf);
            if stmts_buf.is_empty() {
                return;
            }
            if self.emit_comments && self.has_reset_seq && self.has_unreset_seq {
                let _ = writeln!(out, "  // unreset registers");
            }
            let _ = writeln!(out, "  always_ff @({edge} {clk_name}) begin");
            out.push_str(&stmts_buf);
            let _ = writeln!(out, "  end");
            return;
        };
        let mut reset_buf = String::new();
        self.emit_stmts(&reset.stmts, 3, &mut target, &mut reset_buf);
        let mut stmts_buf = String::new();
        self.emit_stmts(&block.stmts, 3, &mut target, &mut stmts_buf);
        if reset_buf.is_empty() && stmts_buf.is_empty() {
            return;
        }
        let rst_name = self.sig_name(reset.signal).to_string();
        if self.emit_comments && self.has_reset_seq && self.has_unreset_seq {
            let rkind = match reset.kind {
                IrResetKind::Sync => "sync",
                IrResetKind::Async => "async",
            };
            let _ = writeln!(out, "  // resettable registers ({rkind} reset: {rst_name})");
        }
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
    fn lower_expr_module(&mut self, expr: &Expr, need_ident: bool, unsigned_ctx: bool) -> String {
        let mut sink = HoistTarget::Module;
        self.lower_expr(expr, need_ident, unsigned_ctx, &mut sink, Prec::Ternary)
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

    fn try_simple_signal_or_slice(&self, expr: &Expr) -> Option<(String, String)> {
        let mut cur = expr;
        let mut eff_lo = 0u32;
        let mut eff_hi = expr.width().checked_sub(1)?;
        let mut sliced = false;
        while let Expr::Slice {
            operand,
            lo,
            hi,
        } = cur
        {
            if !sliced {
                eff_hi = *hi;
                eff_lo = *lo;
                sliced = true;
            } else {
                eff_hi = eff_hi.checked_add(*lo)?;
                eff_lo = eff_lo.checked_add(*lo)?;
            }
            cur = operand.as_ref();
        }
        let Expr::Signal { id, width } = cur else {
            return None;
        };
        if *width == 0 {
            return None;
        }
        let name = self.sig_name(*id);
        if !sliced || (eff_lo == 0 && eff_hi + 1 == *width) {
            Some((name.to_string(), format!("{name}[{}]", width - 1)))
        } else if eff_hi == eff_lo {
            Some((format!("{name}[{eff_lo}]"), format!("{name}[{eff_hi}]")))
        } else {
            Some((
                format!("{name}[{eff_hi}:{eff_lo}]"),
                format!("{name}[{eff_hi}]"),
            ))
        }
    }

    fn format_sized_index(
        &mut self,
        index: &Expr,
        idx_s: &str,
        idx_w: u32,
        off_w: u32,
        sink: &mut HoistTarget<'_>,
    ) -> String {
        if idx_w == off_w {
            return idx_s.to_string();
        }
        if idx_w < off_w {
            return format!("{{{}'d0, {idx_s}}}", off_w - idx_w);
        }
        // idx_w > off_w: narrow safely via constant bit-select on a simple signal or slice,
        // or hoist to a wire if compound.
        let mut cur = index;
        let mut base_lo = 0u32;
        while let Expr::Slice { operand, lo, .. } = cur {
            base_lo = base_lo.saturating_add(*lo);
            cur = operand.as_ref();
        }
        if let Expr::Signal { id, .. } = cur {
            let sname = self.sig_name(*id);
            return if off_w == 1 {
                format!("{sname}[{base_lo}]")
            } else {
                format!("{sname}[{}:{base_lo}]", base_lo + off_w - 1)
            };
        }
        let hoisted = if is_valid_sv_ident(idx_s) {
            idx_s.to_string()
        } else {
            self.hoist_wire(idx_w, idx_s.to_string(), sink)
        };
        if off_w == 1 {
            format!("{hoisted}[0]")
        } else {
            format!("{hoisted}[{}:0]", off_w - 1)
        }
    }

    fn lower_expr(
        &mut self,
        expr: &Expr,
        need_ident: bool,
        unsigned_ctx: bool,
        sink: &mut HoistTarget<'_>,
        min_prec: Prec,
    ) -> String {
        let w = expr.width();
        if w == 0 {
            return "1'b0".to_string();
        }
        let depth = self.expr_depth;
        self.expr_depth = depth + 1;
        let (out, prec) = self.lower_expr_inner(expr, need_ident, unsigned_ctx, sink, depth);
        self.expr_depth = depth;
        if prec < min_prec {
            format!("({out})")
        } else {
            out
        }
    }

    fn lower_expr_inner(
        &mut self,
        expr: &Expr,
        need_ident: bool,
        unsigned_ctx: bool,
        sink: &mut HoistTarget<'_>,
        depth: usize,
    ) -> (String, Prec) {
        let w = expr.width();

        if let Expr::Select {
            index,
            elements,
            default_zero,
            width,
        } = expr
        {
            if let Some((base_id, base_w, base_lo, stride)) = match_strided_select(elements, *width)
            {
                let count = elements.len() as u32;
                let idx_w = index.width();
                let off_w = clog2(base_w).max(1);
                let full_cov = idx_w < 31 && (1u32 << idx_w) <= count;
                let base_name = self.sig_name(base_id).to_string();
                let need_idx_hoist = !is_simple_sig_or_sig_slice(index)
                    && (!full_cov || idx_w > off_w || stride > 1);
                let idx_s = self.lower_expr(index, need_idx_hoist, true, sink, Prec::Unary);
                let idx_off = self.format_sized_index(index, &idx_s, idx_w, off_w, sink);
                let access = if *width == 1 && base_lo == 0 && stride == 1 {
                    format!("{base_name}[{idx_off}]")
                } else {
                    let off_expr = format_strided_offset(base_lo, stride, &idx_off, off_w);
                    format!("{base_name}[{off_expr} +: {width}]")
                };
                let (raw, prec) = if full_cov {
                    (access, Prec::Atom)
                } else {
                    let def_s = if *default_zero {
                        sv_zero_literal(*width)
                    } else {
                        self.lower_expr(
                            elements.last().unwrap(),
                            false,
                            true,
                            sink,
                            Prec::Ternary.next(),
                        )
                    };
                    (
                        format!("({idx_s} < {idx_w}'d{count}) ? {access} : {def_s}"),
                        Prec::Ternary,
                    )
                };
                if need_ident || (depth > 0 && depth.is_multiple_of(24)) {
                    return (self.hoist_wire(w, raw, sink), Prec::Atom);
                }
                return (raw, prec);
            }

            let idx_str = self.lower_expr(index, false, true, sink, Prec::Ternary);
            let idx_w = index.width();
            let elems: Vec<String> = elements
                .iter()
                .map(|e| self.lower_expr(e, false, false, sink, Prec::Ternary))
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
            return (tname, Prec::Atom);
        }

        let is_signal = matches!(expr, Expr::Signal { .. });

        let (raw, prec) = match expr {
            Expr::Const(c) => (sv_bit_const(c), Prec::Atom),
            Expr::Signal { id, .. } => (self.sig_name(*id).to_string(), Prec::Atom),
            Expr::Unary { op, operand, .. } => {
                if operand.width() == 0 {
                    let s = match op {
                        UnaryOp::LogNot | UnaryOp::RedAnd => "1'b1".to_string(),
                        UnaryOp::RedOr | UnaryOp::RedXor | UnaryOp::BitNot => "1'b0".to_string(),
                    };
                    (s, Prec::Atom)
                } else if matches!(op, UnaryOp::LogNot) && operand.width() > 1 {
                    let op_s = self.lower_expr(operand, false, true, sink, Prec::Shift);
                    (
                        format!("{op_s} == {}", sv_zero_literal(operand.width())),
                        Prec::Equality,
                    )
                } else {
                    let op_s = self.lower_expr(operand, false, true, sink, Prec::Atom);
                    let tok = match op {
                        UnaryOp::BitNot => "~",
                        UnaryOp::LogNot => "!",
                        UnaryOp::RedAnd => "&",
                        UnaryOp::RedOr => "|",
                        UnaryOp::RedXor => "^",
                    };
                    (format!("{tok}{op_s}"), Prec::Unary)
                }
            }
            Expr::Binary { op, lhs, rhs, .. } => {
                let lw = lhs.width();
                let rw = rhs.width();
                match op {
                    BinaryOp::Eq | BinaryOp::ULte | BinaryOp::UGte | BinaryOp::SLte | BinaryOp::SGte
                        if lw == 0 =>
                    {
                        ("1'b1".to_string(), Prec::Atom)
                    }
                    BinaryOp::Neq | BinaryOp::ULt | BinaryOp::UGt | BinaryOp::SLt | BinaryOp::SGt
                        if lw == 0 =>
                    {
                        ("1'b0".to_string(), Prec::Atom)
                    }
                    BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr if rw == 0 => {
                        return self.lower_expr_inner(lhs, need_ident, unsigned_ctx, sink, depth);
                    }
                    BinaryOp::AShr => {
                        let nested_ashr = matches!(
                            lhs.as_ref(),
                            Expr::Binary {
                                op: BinaryOp::AShr,
                                ..
                            }
                        );
                        let l = self.lower_expr(lhs, false, nested_ashr, sink, Prec::Ternary);
                        let r = self.lower_expr(rhs, false, true, sink, Prec::Shift.next());
                        let expr_s = format!("$signed({l}) >>> {r}");
                        if unsigned_ctx || need_ident {
                            return (self.hoist_wire(w, expr_s, sink), Prec::Atom);
                        }
                        (expr_s, Prec::Shift)
                    }
                    BinaryOp::SLt | BinaryOp::SLte | BinaryOp::SGt | BinaryOp::SGte => {
                        let l = self.lower_expr(lhs, false, true, sink, Prec::Ternary);
                        let r = self.lower_expr(rhs, false, true, sink, Prec::Ternary);
                        let tok = match op {
                            BinaryOp::SLt => "<",
                            BinaryOp::SLte => "<=",
                            BinaryOp::SGt => ">",
                            BinaryOp::SGte => ">=",
                            _ => unreachable!(),
                        };
                        (format!("$signed({l}) {tok} $signed({r})"), Prec::Relational)
                    }
                    BinaryOp::Eq | BinaryOp::Neq => {
                        let sym_rhs = if let Expr::Const(c) = rhs.as_ref()
                            && let Some(ty) = self.resolve_expr_hw_type(lhs)
                        {
                            self.try_symbolic_const(ty, c)
                        } else {
                            None
                        };
                        let sym_lhs = if sym_rhs.is_none()
                            && let Expr::Const(c) = lhs.as_ref()
                            && let Some(ty) = self.resolve_expr_hw_type(rhs)
                        {
                            self.try_symbolic_const(ty, c)
                        } else {
                            None
                        };
                        let l = sym_lhs.unwrap_or_else(|| {
                            self.lower_expr(lhs, false, true, sink, Prec::Shift)
                        });
                        let r = sym_rhs.unwrap_or_else(|| {
                            self.lower_expr(rhs, false, true, sink, Prec::Shift)
                        });
                        let tok = if matches!(op, BinaryOp::Eq) { "==" } else { "!=" };
                        (format!("{l} {tok} {r}"), Prec::Equality)
                    }
                    BinaryOp::ULt | BinaryOp::ULte | BinaryOp::UGt | BinaryOp::UGte => {
                        let l = self.lower_expr(lhs, false, true, sink, Prec::Shift);
                        let r = self.lower_expr(rhs, false, true, sink, Prec::Shift);
                        let tok = match op {
                            BinaryOp::ULt => "<",
                            BinaryOp::ULte => "<=",
                            BinaryOp::UGt => ">",
                            BinaryOp::UGte => ">=",
                            _ => unreachable!(),
                        };
                        (format!("{l} {tok} {r}"), Prec::Relational)
                    }
                    BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
                        let my_prec = match op {
                            BinaryOp::BitAnd => Prec::BitAnd,
                            BinaryOp::BitOr => Prec::BitOr,
                            BinaryOp::BitXor => Prec::BitXor,
                            _ => unreachable!(),
                        };
                        let child_min = |child: &Expr| {
                            if matches!(child, Expr::Binary { op: cop, .. } if cop == op) {
                                my_prec
                            } else {
                                Prec::Unary
                            }
                        };
                        let l = self.lower_expr(lhs, false, true, sink, child_min(lhs));
                        let r = self.lower_expr(rhs, false, true, sink, child_min(rhs));
                        let tok = match op {
                            BinaryOp::BitAnd => "&",
                            BinaryOp::BitOr => "|",
                            BinaryOp::BitXor => "^",
                            _ => unreachable!(),
                        };
                        (format!("{l} {tok} {r}"), my_prec)
                    }
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Rem
                    | BinaryOp::Shl
                    | BinaryOp::LShr => {
                        let (my_prec, tok, right_strict) = match op {
                            BinaryOp::Add => (Prec::AddSub, "+", false),
                            BinaryOp::Sub => (Prec::AddSub, "-", true),
                            BinaryOp::Mul => (Prec::MulDiv, "*", false),
                            BinaryOp::Div => (Prec::MulDiv, "/", true),
                            BinaryOp::Rem => (Prec::MulDiv, "%", true),
                            BinaryOp::Shl => (Prec::Shift, "<<", true),
                            BinaryOp::LShr => (Prec::Shift, ">>", true),
                            _ => unreachable!(),
                        };
                        let l_min = if matches!(op, BinaryOp::Shl | BinaryOp::LShr) {
                            Prec::MulDiv
                        } else {
                            my_prec
                        };
                        let r_min = if right_strict {
                            my_prec.next()
                        } else {
                            my_prec
                        };
                        let l = self.lower_expr(lhs, false, true, sink, l_min);
                        let r = self.lower_expr(rhs, false, true, sink, r_min);
                        (format!("{l} {tok} {r}"), my_prec)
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
                    return self.lower_expr_inner(cur_op, need_ident, unsigned_ctx, sink, depth);
                } else if eff_lo == 0
                    && matches!(
                        cur_op,
                        Expr::Binary {
                            op: BinaryOp::LShr,
                            ..
                        }
                    )
                {
                    let shifted = self.lower_expr(cur_op, false, false, sink, Prec::Ternary);
                    (format!("{}'({shifted})", eff_hi + 1), Prec::Atom)
                } else {
                    let base = self.lower_expr(cur_op, true, true, sink, Prec::Atom);
                    let s = if eff_hi == eff_lo {
                        format!("{base}[{eff_lo}]")
                    } else {
                        format!("{base}[{eff_hi}:{eff_lo}]")
                    };
                    (s, Prec::Atom)
                }
            }
            Expr::Concat { parts, .. } => {
                let rendered: Vec<String> = parts
                    .iter()
                    .filter(|p| p.width() > 0)
                    .map(|p| self.lower_expr(p, false, true, sink, Prec::Ternary))
                    .collect();
                if rendered.len() == 1 {
                    (rendered.into_iter().next().unwrap(), Prec::Atom)
                } else {
                    (format!("{{{}}}", rendered.join(", ")), Prec::Atom)
                }
            }
            Expr::Repeat { operand, count, .. } => {
                if *count == 1 {
                    return self.lower_expr_inner(operand, need_ident, unsigned_ctx, sink, depth);
                } else {
                    let op_s = self.lower_expr(operand, false, true, sink, Prec::Ternary);
                    (format!("{{{count}{{{op_s}}}}}"), Prec::Atom)
                }
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                if ow == *width {
                    return self.lower_expr_inner(operand, need_ident, unsigned_ctx, sink, depth);
                } else if ow == 0 {
                    (sv_zero_literal(*width), Prec::Atom)
                } else {
                    let pad = width - ow;
                    let op_s = self.lower_expr(operand, false, true, sink, Prec::Ternary);
                    (
                        format!("{{{}, {op_s}}}", sv_zero_literal(pad)),
                        Prec::Atom,
                    )
                }
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                if ow == *width {
                    return self.lower_expr_inner(operand, need_ident, unsigned_ctx, sink, depth);
                } else if ow == 0 {
                    (sv_zero_literal(*width), Prec::Atom)
                } else if ow == 1 {
                    let op_s = self.lower_expr(operand, false, true, sink, Prec::Ternary);
                    (format!("{{{width}{{{op_s}}}}}"), Prec::Atom)
                } else {
                    let pad = width - ow;
                    if let Some((base_s, msb_s)) = self.try_simple_signal_or_slice(operand) {
                        (format!("{{{{{pad}{{{msb_s}}}}}, {base_s}}}"), Prec::Atom)
                    } else {
                        let base = self.lower_expr(operand, true, true, sink, Prec::Atom);
                        let msb = ow - 1;
                        (
                            format!("{{{{{pad}{{{base}[{msb}]}}}}, {base}}}"),
                            Prec::Atom,
                        )
                    }
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                width,
            } => {
                if matches!(else_val.as_ref(), Expr::Mux { .. }) {
                    let mut arms: Vec<(&Expr, &Expr, u32)> =
                        vec![(cond.as_ref(), then_val.as_ref(), *width)];
                    let mut cur = else_val.as_ref();
                    while let Expr::Mux {
                        cond: nc,
                        then_val: nt,
                        else_val: ne,
                        width: nw,
                    } = cur
                    {
                        arms.push((nc.as_ref(), nt.as_ref(), *nw));
                        cur = ne.as_ref();
                    }
                    let mut rendered_arms = Vec::with_capacity(arms.len());
                    for (ac, at, aw) in arms {
                        let cs = self.lower_expr(ac, false, true, sink, Prec::Unary);
                        let ts = self.lower_expr(at, false, true, sink, Prec::BitOr);
                        rendered_arms.push((cs, ts, aw));
                    }
                    let mut cur_e = self.lower_expr(cur, false, true, sink, Prec::Ternary);
                    for (idx, (c, t, arm_w)) in rendered_arms.into_iter().enumerate().rev() {
                        let raw = format!("{c} ? {t} : {cur_e}");
                        cur_e = if idx > 0 && (depth + idx).is_multiple_of(24) {
                            self.hoist_wire(arm_w, raw, sink)
                        } else {
                            raw
                        };
                    }
                    (cur_e, Prec::Ternary)
                } else {
                    let c = self.lower_expr(cond, false, true, sink, Prec::Unary);
                    let t = self.lower_expr(then_val, false, true, sink, Prec::BitOr);
                    let e = self.lower_expr(else_val, false, true, sink, Prec::Ternary);
                    (format!("{c} ? {t} : {e}"), Prec::Ternary)
                }
            }
            Expr::Select { .. } => unreachable!(),
        };

        let is_const = matches!(expr, Expr::Const(_));
        let periodic_hoist = depth > 0 && depth.is_multiple_of(24) && !is_signal && !is_const;
        if (need_ident && !is_signal) || periodic_hoist {
            (self.hoist_wire(w, raw, sink), Prec::Atom)
        } else {
            (raw, prec)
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

struct DecodedWriteRun<'a> {
    index: &'a Expr,
    base_sig: SignalId,
    base_lo: u32,
    elem_w: u32,
    stride: u32,
    count: u32,
    rhs: &'a Expr,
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

fn describe_const_for_type(ty: &HwType, c: &BitConst) -> Option<String> {
    if c.bits.len() != c.width as usize || c.width == 0 {
        return None;
    }
    match ty {
        HwType::Union {
            name,
            tag_width,
            data_width,
            variants,
        } => {
            if *tag_width == 0 || c.width != tag_width.saturating_add(*data_width) {
                return None;
            }
            let tag_lo = (c.width - *tag_width) as usize;
            let tag_val = u64::from_str_radix(&c.bits[tag_lo..], 2).ok()?;
            let v = variants.iter().find(|v| v.tag == tag_val)?;
            if name == "Option" {
                if v.name == "Invalid" {
                    return Some("Option::Invalid".to_string());
                }
                if v.name == "Valid" {
                    let payload_bits = &c.bits[..tag_lo];
                    if *data_width > 0 && *data_width <= 64 {
                        return Some(format!("Option::Valid(0x{})", bin_to_hex(payload_bits)));
                    }
                    return Some("Option::Valid".to_string());
                }
            }
            Some(format!("{name}::{}", v.name))
        }
        HwType::Struct { name, .. } => {
            if c.bits.bytes().all(|b| b == b'0') {
                Some(format!("{name} (zero)"))
            } else {
                Some(name.clone())
            }
        }
        _ => None,
    }
}

fn is_valid_sv_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_simple_sig_or_sig_slice(mut expr: &Expr) -> bool {
    while let Expr::Slice { operand, .. } = expr {
        expr = operand.as_ref();
    }
    matches!(expr, Expr::Signal { .. })
}

fn format_strided_offset(base_lo: u32, stride: u32, idx_off: &str, off_w: u32) -> String {
    match (base_lo, stride) {
        (0, 1) => idx_off.to_string(),
        (_, 1) => format!("{off_w}'d{base_lo} + {idx_off}"),
        (0, _) => format!("{idx_off} * {off_w}'d{stride}"),
        (_, _) => format!("{off_w}'d{base_lo} + {idx_off} * {off_w}'d{stride}"),
    }
}

fn resolve_signal_slice(mut expr: &Expr, width: u32) -> Option<(SignalId, u32, u32)> {
    let mut off_lo = 0u32;
    while let Expr::Slice { operand, lo, .. } = expr {
        off_lo = off_lo.checked_add(*lo)?;
        expr = operand.as_ref();
    }
    let Expr::Signal { id, width: sig_w } = expr else {
        return None;
    };
    if off_lo.checked_add(width).is_some_and(|hi| hi <= *sig_w) {
        Some((*id, *sig_w, off_lo))
    } else {
        None
    }
}

fn match_strided_select(elements: &[Expr], elem_w: u32) -> Option<(SignalId, u32, u32, u32)> {
    if elements.len() < 2 || elem_w == 0 {
        return None;
    }
    let (sig_id, sig_w, base_lo) = resolve_signal_slice(&elements[0], elem_w)?;
    let (sig1, _, lo1) = resolve_signal_slice(&elements[1], elem_w)?;
    if sig1 != sig_id || lo1 < base_lo.saturating_add(elem_w) {
        return None;
    }
    let stride = lo1 - base_lo;
    for (i, elem) in elements.iter().enumerate().skip(2) {
        let expected_lo = base_lo.checked_add((i as u32).checked_mul(stride)?)?;
        if resolve_signal_slice(elem, elem_w) != Some((sig_id, sig_w, expected_lo)) {
            return None;
        }
    }
    Some((sig_id, sig_w, base_lo, stride))
}

fn expr_reads_signal(root: &Expr, target: SignalId) -> bool {
    let mut reads = Vec::new();
    neo_ir::opt::collect_expr_signals(root, &mut reads);
    reads.contains(&target)
}

fn parse_eq_index_const(cond: &Expr) -> Option<(&Expr, u32)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        lhs,
        rhs,
        ..
    } = cond
    else {
        return None;
    };
    let (idx_expr, c) = match (lhs.as_ref(), rhs.as_ref()) {
        (idx, Expr::Const(c)) | (Expr::Const(c), idx) => (idx, c),
        _ => return None,
    };
    if idx_expr.width() == 0 || c.width != idx_expr.width() {
        return None;
    }
    let val = u32::try_from(c.as_u128()?).ok()?;
    Some((idx_expr, val))
}

fn match_decoded_write_run<'a>(stmts: &'a [Stmt]) -> Option<(usize, DecodedWriteRun<'a>)> {
    if stmts.len() < 2 {
        return None;
    }
    let mut parsed: Option<(&Expr, SignalId, u32, u32, Option<u32>, &Expr, usize)> = None;
    for (i, stmt) in stmts.iter().enumerate() {
        let Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } = stmt
        else {
            break;
        };
        if !else_stmts.is_empty() || then_stmts.len() != 1 {
            break;
        }
        let Some((idx_expr, idx_val)) = parse_eq_index_const(cond) else {
            break;
        };
        if idx_val as usize != i {
            break;
        }
        let Stmt::Assign {
            lhs:
                LValue::Slice {
                    signal: base_sig,
                    lo,
                    width: elem_w,
                },
            rhs,
        } = &then_stmts[0]
        else {
            break;
        };
        if *elem_w == 0 || expr_reads_signal(idx_expr, *base_sig) {
            break;
        }
        match &mut parsed {
            None => {
                parsed = Some((idx_expr, *base_sig, *lo, *elem_w, None, rhs, 1));
            }
            Some((p_idx, p_sig, p_lo, p_w, p_stride, p_rhs, count)) => {
                if idx_expr != *p_idx || base_sig != p_sig || elem_w != p_w || rhs != *p_rhs {
                    break;
                }
                if *lo < p_lo.saturating_add(*p_w) {
                    break;
                }
                match *p_stride {
                    None => {
                        let s = *lo - *p_lo;
                        if i == 1 {
                            *p_stride = Some(s);
                        } else {
                            break;
                        }
                    }
                    Some(s) => {
                        if lo.checked_sub(*p_lo) != (i as u32).checked_mul(s) {
                            break;
                        }
                    }
                }
                *count += 1;
            }
        }
    }
    let (index, base_sig, base_lo, elem_w, Some(stride), rhs, count) = parsed? else {
        return None;
    };
    if count < 2 {
        return None;
    }
    Some((
        count,
        DecodedWriteRun {
            index,
            base_sig,
            base_lo,
            elem_w,
            stride,
            count: count as u32,
            rhs,
        },
    ))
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

/// Escapes special characters and ASCII control characters for an IEEE 1800 string literal.
fn escape_sv_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\x0d"),
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\x{:02x}", c as u8);
            }
            c => out.push(c),
        }
    }
    out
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
    if c.width == 1 {
        return format!("1'b{}", c.bits);
    }
    if c.width <= 64
        && let Some(v) = c.as_u128()
        && v <= 255
    {
        return format!("{}'d{}", c.width, v);
    }
    format!("{}'h{}", c.width, bin_to_hex(&c.bits))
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
