use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, CaseItem, ClockEdge, Expr, IrAssign, IrCombBlock, IrDesign, IrInstance,
    IrModule, IrResetKind, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind,
    Stmt, UnaryOp, alloc_unique_ident, module_port_names, sanitize_ident,
};

/// Configuration options for Dyno-IR code generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DynoOptions {}

/// Errors produced during Dyno-IR emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynoError {
    /// The design contains no modules to emit.
    NoModules,
    /// Structural or value error encountered during lowering.
    InvalidIr(String),
}

impl fmt::Display for DynoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DynoError::NoModules => write!(f, "design contains no modules for Dyno-IR emission"),
            DynoError::InvalidIr(msg) => write!(f, "invalid IR for Dyno-IR emission: {msg}"),
        }
    }
}

impl std::error::Error for DynoError {}

/// Emits valid textual Dyno-IR (`.dyno`) targeting the `core`, `op`, and `hw` dialects of
/// [Dyno-IR](https://github.com/dyno-ir/dyno).
pub fn emit_dyno(design: &IrDesign, _opts: &DynoOptions) -> Result<String, DynoError> {
    if design.modules.is_empty() {
        return Err(DynoError::NoModules);
    }

    let mod_names: HashMap<ModuleId, String> = neo_ir::design_module_names(design);
    let ordered = topo_order_modules(design);

    let mut id_gen = GlobalIdGen::new(mod_names.values().cloned());

    let mut out = String::new();
    for (idx, module) in ordered.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut emitter = ModuleEmitter::new(design, module, &mod_names, &mut id_gen);
        emitter.emit(&mut out)?;
    }

    Ok(out)
}

/// Orders modules topologically so every instantiated child module is defined before any parent
/// module that references it (with top modules emitted last).
fn topo_order_modules(design: &IrDesign) -> Vec<&IrModule> {
    let mod_map: HashMap<ModuleId, &IrModule> =
        design.modules.iter().map(|m| (m.id, m)).collect();
    let top_set: HashSet<ModuleId> = design
        .top_modules
        .iter()
        .copied()
        .chain(design.modules.iter().filter(|m| m.is_top).map(|m| m.id))
        .collect();

    let mut visited: HashSet<ModuleId> = HashSet::new();
    let mut visiting: HashSet<ModuleId> = HashSet::new();
    let mut ordered: Vec<&IrModule> = Vec::with_capacity(design.modules.len());

    fn dfs<'a>(
        id: ModuleId,
        mod_map: &HashMap<ModuleId, &'a IrModule>,
        visited: &mut HashSet<ModuleId>,
        visiting: &mut HashSet<ModuleId>,
        ordered: &mut Vec<&'a IrModule>,
    ) {
        if visited.contains(&id) || !visiting.insert(id) {
            return;
        }
        if let Some(&m) = mod_map.get(&id) {
            for inst in &m.instances {
                dfs(inst.module, mod_map, visited, visiting, ordered);
            }
            ordered.push(m);
        }
        visiting.remove(&id);
        visited.insert(id);
    }

    for m in &design.modules {
        if !top_set.contains(&m.id) {
            dfs(m.id, &mod_map, &mut visited, &mut visiting, &mut ordered);
        }
    }
    for m in &design.modules {
        if top_set.contains(&m.id) {
            dfs(m.id, &mod_map, &mut visited, &mut visiting, &mut ordered);
        }
    }

    ordered
}

/// File-global SSA identifier allocator.
///
/// Dyno's `ParserBase` keeps a single `identMap` across the entire `.dyno` file, so every
/// `%ident` defined anywhere in the file is allocated from this collision-free namespace.
struct GlobalIdGen {
    reserved: HashSet<String>,
    reg_counter: u32,
    wire_counter: u32,
    block_counter: u32,
    proc_counter: u32,
    trig_counter: u32,
    inst_counter: u32,
}

impl GlobalIdGen {
    fn new(reserved_modules: impl IntoIterator<Item = String>) -> Self {
        Self {
            reserved: reserved_modules.into_iter().collect(),
            reg_counter: 0,
            wire_counter: 0,
            block_counter: 0,
            proc_counter: 0,
            trig_counter: 0,
            inst_counter: 0,
        }
    }

    fn alloc(&mut self, prefix: char, counter: &mut u32) -> String {
        loop {
            let candidate = format!("{prefix}{}", *counter);
            *counter += 1;
            if self.reserved.insert(candidate.clone()) {
                return format!("%{candidate}");
            }
        }
    }

    fn fresh_reg(&mut self) -> String {
        let mut c = self.reg_counter;
        let s = self.alloc('r', &mut c);
        self.reg_counter = c;
        s
    }

    fn fresh_wire(&mut self) -> String {
        let mut c = self.wire_counter;
        let s = self.alloc('w', &mut c);
        self.wire_counter = c;
        s
    }

    fn fresh_block(&mut self) -> String {
        let mut c = self.block_counter;
        let s = self.alloc('b', &mut c);
        self.block_counter = c;
        s
    }

    fn fresh_proc(&mut self) -> String {
        let mut c = self.proc_counter;
        let s = self.alloc('p', &mut c);
        self.proc_counter = c;
        s
    }

    fn fresh_trigger(&mut self) -> String {
        let mut c = self.trig_counter;
        let s = self.alloc('t', &mut c);
        self.trig_counter = c;
        s
    }

    fn fresh_inst_str(&mut self) -> String {
        let mut c = self.inst_counter;
        let s = self.alloc('i', &mut c);
        self.inst_counter = c;
        s
    }
}

/// A lowered Dyno-IR `HWValue`: either an SSA `%wN` wire or an inline two-state constant.
#[derive(Debug, Clone)]
enum Val {
    Wire(String),
    Const(BitConst),
}

impl Val {
    fn render(&self, module_name: &str) -> Result<String, DynoError> {
        match self {
            Val::Wire(w) => Ok(w.clone()),
            Val::Const(c) => format_dyno_const(c, module_name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TriggerKey {
    clock: SignalId,
    edge: ClockEdge,
    async_reset: Option<SignalId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CombTarget {
    signal: SignalId,
    lo: u32,
    width: u32,
}

struct ModuleEmitter<'a, 'g> {
    design: &'a IrDesign,
    module: &'a IrModule,
    mod_names: &'a HashMap<ModuleId, String>,
    id_gen: &'g mut GlobalIdGen,
    sig_map: HashMap<SignalId, &'a IrSignal>,
    sig_display_names: HashMap<SignalId, String>,
    sig_ssa_ids: HashMap<SignalId, String>,
    inst_names: Vec<String>,
}

impl<'a, 'g> ModuleEmitter<'a, 'g> {
    fn new(
        design: &'a IrDesign,
        module: &'a IrModule,
        mod_names: &'a HashMap<ModuleId, String>,
        id_gen: &'g mut GlobalIdGen,
    ) -> Self {
        let mut sig_map = HashMap::new();
        let mut sig_display_names = HashMap::new();
        let mut used_names = HashSet::new();

        for sig in &module.signals {
            sig_map.insert(sig.id, sig);
        }

        // Allocate port display names first using the shared deterministic allocator so
        // SystemVerilog, FIRRTL, ROHD stubs, and Dyno-IR agree 1:1 on every port name.
        for (sig_id, unique) in module_port_names(module) {
            used_names.insert(unique.clone());
            sig_display_names.insert(sig_id, unique);
        }
        for sig in &module.signals {
            sig_display_names.entry(sig.id).or_insert_with(|| {
                let base = sanitize_ident(&sig.name);
                alloc_unique_ident(&base, &mut used_names)
            });
        }

        let inst_names: Vec<String> = module
            .instances
            .iter()
            .map(|inst| {
                let base = sanitize_ident(&inst.name);
                alloc_unique_ident(&base, &mut used_names)
            })
            .collect();

        // Allocate SSA register identifiers in exact Dyno header order:
        //   1. Non-zero-width ports (in module.ports order)
        //   2. Non-zero-width internal signals (Wire and Reg)
        let mut sig_ssa_ids = HashMap::new();
        for port in &module.ports {
            if sig_map.get(&port.signal).is_some_and(|s| s.width > 0) {
                sig_ssa_ids.insert(port.signal, id_gen.fresh_reg());
            }
        }
        for sig in &module.signals {
            if matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) && sig.width > 0 {
                sig_ssa_ids.insert(sig.id, id_gen.fresh_reg());
            }
        }

        Self {
            design,
            module,
            mod_names,
            id_gen,
            sig_map,
            sig_display_names,
            sig_ssa_ids,
            inst_names,
        }
    }

    fn sig_ssa(&self, id: SignalId) -> Result<&str, DynoError> {
        self.sig_ssa_ids.get(&id).map(String::as_str).ok_or_else(|| {
            DynoError::InvalidIr(format!(
                "module '{}': unknown or zero-width SignalId({})",
                self.module.name, id.0
            ))
        })
    }

    fn emit(&mut self, out: &mut String) -> Result<(), DynoError> {
        let mod_name = self
            .mod_names
            .get(&self.module.id)
            .map(String::as_str)
            .unwrap_or("module_");
        let mod_block = self.id_gen.fresh_block();

        let loc_opt = self.design.module_locs.get(&self.module.id);
        let inline_loc = loc_opt.and_then(|loc| {
            if is_valid_dyno_src_loc_file(&loc.file) {
                Some(format!("  [\"{}:{}:{}\"]", loc.file, loc.line, loc.col))
            } else {
                None
            }
        });
        if inline_loc.is_none()
            && let Some(loc) = loc_opt
        {
            let _ = writeln!(out, "// source: {}:{}:{}", loc.file, loc.line, loc.col);
        }

        // Pre-plan instance port lists so any dummy registers for unconnected child output ports
        // are emitted in the register header section before triggers/instances/processes.
        let mut dummy_regs: Vec<(String, u32)> = Vec::new();
        let mut planned_instances: Vec<(String, String, Vec<String>)> = Vec::new();
        for (inst_idx, inst) in self.module.instances.iter().enumerate() {
            let planned = self.plan_instance(inst_idx, inst, &mut dummy_regs)?;
            planned_instances.push(planned);
        }

        // Pre-plan deduplicated triggers for non-empty sequential blocks.
        let mut triggers: Vec<(TriggerKey, String)> = Vec::new();
        let mut trigger_map: HashMap<TriggerKey, String> = HashMap::new();
        for seq in &self.module.seq_blocks {
            if !self.seq_block_has_work(seq) {
                continue;
            }
            let async_reset = seq.reset.as_ref().and_then(|r| {
                if r.kind == IrResetKind::Async {
                    Some(r.signal)
                } else {
                    None
                }
            });
            let key = TriggerKey {
                clock: seq.clock,
                edge: seq.edge,
                async_reset,
            };
            if let Entry::Vacant(entry) = trigger_map.entry(key) {
                let tid = self.id_gen.fresh_trigger();
                entry.insert(tid.clone());
                triggers.push((key, tid));
            }
        }

        let _ = writeln!(
            out,
            "MODULE_DEF %{mod_name}:module(\"{}\"), {mod_block}:block {{",
            escape_dyno_string(mod_name)
        );

        // 1. Ports (must come first in the module block for Dyno's ModuleIRef::ports()).
        for port in &self.module.ports {
            let Some(&sig) = self.sig_map.get(&port.signal) else {
                continue;
            };
            if sig.width == 0 {
                continue;
            }
            let opc = match port.dir {
                PortDir::Input => "INPUT_REGISTER_DEF",
                PortDir::Output => "OUTPUT_REGISTER_DEF",
            };
            let ssa = self.sig_ssa(port.signal)?;
            let disp = self
                .sig_display_names
                .get(&port.signal)
                .map(String::as_str)
                .unwrap_or(&port.name);
            let _ = writeln!(
                out,
                "  {opc} {ssa}:register({}, \"{}\")",
                sig.width,
                escape_dyno_string(disp)
            );
        }

        // 2. Internal registers (must immediately follow ports for Dyno's ModuleIRef::regs()).
        for sig in &self.module.signals {
            if !matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) || sig.width == 0 {
                continue;
            }
            let ssa = self.sig_ssa(sig.id)?;
            let disp = self
                .sig_display_names
                .get(&sig.id)
                .map(String::as_str)
                .unwrap_or(&sig.name);
            let _ = writeln!(
                out,
                "  REGISTER_DEF {ssa}:register({}, \"{}\")",
                sig.width,
                escape_dyno_string(disp)
            );
        }
        for (dummy_ssa, width) in &dummy_regs {
            let _ = writeln!(out, "  REGISTER_DEF {dummy_ssa}:register({width})");
        }

        // 3. Triggers (immediately follow registers for Dyno's ModuleIRef::header_end()).
        for (key, tid) in &triggers {
            let clk_ssa = self.sig_ssa(key.clock)?.to_string();
            let clk_mode = match key.edge {
                ClockEdge::Posedge => "pos",
                ClockEdge::Negedge => "neg",
            };
            if let Some(rst_id) = key.async_reset {
                let rst_ssa = self.sig_ssa(rst_id)?.to_string();
                let _ = writeln!(
                    out,
                    "  TRIGGER_DEF {tid}:trigger({clk_mode}, pos), {clk_ssa}, {rst_ssa}"
                );
            } else {
                let _ = writeln!(out, "  TRIGGER_DEF {tid}:trigger({clk_mode}), {clk_ssa}");
            }
        }

        // 4. Child module instances.
        for (inst_name, child_mod_name, port_regs) in planned_instances {
            let inst_str_id = self.id_gen.fresh_inst_str();
            if port_regs.is_empty() {
                let _ = writeln!(
                    out,
                    "  INSTANCE {inst_str_id}:string(\"{}\"), %{child_mod_name}",
                    escape_dyno_string(&inst_name)
                );
            } else {
                let _ = writeln!(
                    out,
                    "  INSTANCE {inst_str_id}:string(\"{}\"), %{child_mod_name}, {}",
                    escape_dyno_string(&inst_name),
                    port_regs.join(", ")
                );
            }
        }

        // 5. Continuous assignments (one COMB_PROCESS_DEF each for order-independent concurrency).
        for assign in &self.module.assigns {
            self.emit_assign(assign, out)?;
        }

        // 6. Combinational procedural blocks.
        for comb in &self.module.comb_blocks {
            self.emit_comb_block(comb, out)?;
        }

        // 7. Sequential procedural blocks.
        for seq in &self.module.seq_blocks {
            if !self.seq_block_has_work(seq) {
                continue;
            }
            let async_reset = seq.reset.as_ref().and_then(|r| {
                if r.kind == IrResetKind::Async {
                    Some(r.signal)
                } else {
                    None
                }
            });
            let key = TriggerKey {
                clock: seq.clock,
                edge: seq.edge,
                async_reset,
            };
            let tid = trigger_map[&key].clone();
            self.emit_seq_block(seq, &tid, out)?;
        }

        if let Some(loc_suffix) = inline_loc {
            let _ = writeln!(out, "}}{loc_suffix}");
        } else {
            let _ = writeln!(out, "}}");
        }

        Ok(())
    }

    fn plan_instance(
        &mut self,
        inst_idx: usize,
        inst: &IrInstance,
        dummy_regs: &mut Vec<(String, u32)>,
    ) -> Result<(String, String, Vec<String>), DynoError> {
        let child_mod = self.design.module(inst.module).ok_or_else(|| {
            DynoError::InvalidIr(format!(
                "module '{}': instance '{}' references unknown ModuleId({})",
                self.module.name, inst.name, inst.module.0
            ))
        })?;
        let child_mod_name = self
            .mod_names
            .get(&inst.module)
            .cloned()
            .unwrap_or_else(|| sanitize_ident(&child_mod.name));
        let inst_name = self
            .inst_names
            .get(inst_idx)
            .cloned()
            .unwrap_or_else(|| sanitize_ident(&inst.name));

        let conn_map: HashMap<&str, SignalId> = inst
            .connections
            .iter()
            .map(|(p, s)| (p.as_str(), *s))
            .collect();

        let mut port_regs = Vec::new();
        for child_port in &child_mod.ports {
            let child_w = child_mod.signal(child_port.signal).map_or(0, |s| s.width);
            if child_w == 0 {
                continue;
            }
            if let Some(&parent_sig_id) = conn_map.get(child_port.name.as_str()) {
                let ssa = self.sig_ssa(parent_sig_id)?.to_string();
                port_regs.push(ssa);
            } else {
                // Unconnected child port (e.g. unused output): bind a fresh dummy register.
                let dummy = self.id_gen.fresh_reg();
                dummy_regs.push((dummy.clone(), child_w));
                port_regs.push(dummy);
            }
        }

        Ok((inst_name, child_mod_name, port_regs))
    }

    fn seq_block_has_work(&self, seq: &IrSeqBlock) -> bool {
        let body_has = stmts_have_nonzero_assign(&seq.stmts, &self.sig_map);
        let reset_has = seq
            .reset
            .as_ref()
            .is_some_and(|r| stmts_have_nonzero_assign(&r.stmts, &self.sig_map));
        body_has || reset_has
    }

    fn emit_assign(&mut self, assign: &IrAssign, out: &mut String) -> Result<(), DynoError> {
        let Some((sig_id, lo, width)) = self.resolve_lvalue(&assign.lhs)? else {
            return Ok(());
        };
        if width == 0 || assign.rhs.width() == 0 {
            return Ok(());
        }

        let proc_id = self.id_gen.fresh_proc();
        let block_id = self.id_gen.fresh_block();
        let _ = writeln!(
            out,
            "  COMB_PROCESS_DEF {proc_id}:process, {block_id}:block {{"
        );
        let val = self.lower_expr(&assign.rhs, 2, out)?;
        self.emit_store(sig_id, lo, &val, false, 2, out)?;
        let _ = writeln!(out, "  }}");
        Ok(())
    }

    fn emit_comb_block(&mut self, block: &IrCombBlock, out: &mut String) -> Result<(), DynoError> {
        if !stmts_have_nonzero_assign(&block.stmts, &self.sig_map) {
            return Ok(());
        }

        // Pre-initialize any combinational target that is not definitely assigned on every path
        // through the block so Dyno never infers latches and unmatched case values yield 0.
        let mut ordered_targets: Vec<CombTarget> = Vec::new();
        let mut seen_targets: HashSet<CombTarget> = HashSet::new();
        let (all_written, definitely_written) =
            self.analyze_comb_stmts(&block.stmts, &mut seen_targets, &mut ordered_targets);
        let cond_inits: Vec<CombTarget> = ordered_targets
            .into_iter()
            .filter(|t| all_written.contains(t) && !definitely_written.contains(t))
            .collect();

        let proc_id = self.id_gen.fresh_proc();
        let block_id = self.id_gen.fresh_block();
        let _ = writeln!(
            out,
            "  COMB_PROCESS_DEF {proc_id}:process, {block_id}:block {{"
        );

        for target in cond_inits {
            let zero = Val::Const(BitConst::zero(target.width));
            self.emit_store(target.signal, target.lo, &zero, false, 2, out)?;
        }
        for stmt in &block.stmts {
            self.emit_stmt(stmt, false, 2, out)?;
        }
        let _ = writeln!(out, "  }}");
        Ok(())
    }

    fn emit_seq_block(
        &mut self,
        block: &IrSeqBlock,
        trigger_id: &str,
        out: &mut String,
    ) -> Result<(), DynoError> {
        let proc_id = self.id_gen.fresh_proc();
        let block_id = self.id_gen.fresh_block();
        let _ = writeln!(
            out,
            "  SEQ_PROCESS_DEF {proc_id}:process, {block_id}:block, {trigger_id} {{"
        );

        if let Some(reset) = &block.reset {
            let rst_ssa = self.sig_ssa(reset.signal)?.to_string();
            let rst_wire = self.id_gen.fresh_wire();
            let _ = writeln!(out, "    LOAD {rst_wire}:wire(1), {rst_ssa}");

            let has_body = stmts_have_nonzero_assign(&block.stmts, &self.sig_map);
            let then_block = self.id_gen.fresh_block();
            if has_body {
                let else_block = self.id_gen.fresh_block();
                let _ = writeln!(
                    out,
                    "    IF {then_block}:block, {else_block}:block, {rst_wire} {{"
                );
                for stmt in &reset.stmts {
                    self.emit_stmt(stmt, true, 3, out)?;
                }
                let _ = writeln!(out, "    }} {{");
                for stmt in &block.stmts {
                    self.emit_stmt(stmt, true, 3, out)?;
                }
                let _ = writeln!(out, "    }}");
            } else {
                let _ = writeln!(out, "    IF {then_block}:block, {rst_wire} {{");
                for stmt in &reset.stmts {
                    self.emit_stmt(stmt, true, 3, out)?;
                }
                let _ = writeln!(out, "    }}");
            }
        } else {
            for stmt in &block.stmts {
                self.emit_stmt(stmt, true, 2, out)?;
            }
        }

        let _ = writeln!(out, "  }}");
        Ok(())
    }

    fn analyze_comb_stmts(
        &self,
        stmts: &[Stmt],
        seen_order: &mut HashSet<CombTarget>,
        ordered_targets: &mut Vec<CombTarget>,
    ) -> (HashSet<CombTarget>, HashSet<CombTarget>) {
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
        seen_order: &mut HashSet<CombTarget>,
        ordered_targets: &mut Vec<CombTarget>,
    ) -> (HashSet<CombTarget>, HashSet<CombTarget>) {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                let mut set = HashSet::new();
                if let Some(&sig) = self.sig_map.get(&lhs.signal())
                    && sig.width > 0
                {
                    let (lo, width) = match lhs {
                        LValue::Whole { .. } => (0, sig.width),
                        LValue::Slice { lo, width, .. } => (*lo, *width),
                    };
                    if width > 0 {
                        let target = CombTarget {
                            signal: sig.id,
                            lo,
                            width,
                        };
                        if seen_order.insert(target) {
                            ordered_targets.push(target);
                        }
                        set.insert(target);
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
                    def_t.intersection(&def_e).copied().collect()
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
                let mut branch_defs: Vec<HashSet<CombTarget>> = Vec::new();
                for item in items {
                    let (i_all, i_def) =
                        self.analyze_comb_stmts(&item.stmts, seen_order, ordered_targets);
                    all.extend(i_all);
                    branch_defs.push(i_def);
                }
                let (d_all, d_def) =
                    self.analyze_comb_stmts(default, seen_order, ordered_targets);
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
                        iter.fold(first, |acc, b| acc.intersection(&b).copied().collect())
                    } else {
                        HashSet::new()
                    }
                };
                (all, def)
            }
        }
    }

    fn resolve_lvalue(&self, lhs: &LValue) -> Result<Option<(SignalId, u32, u32)>, DynoError> {
        let sig_id = lhs.signal();
        let Some(&sig) = self.sig_map.get(&sig_id) else {
            return Err(DynoError::InvalidIr(format!(
                "module '{}': lvalue references unknown SignalId({})",
                self.module.name, sig_id.0
            )));
        };
        if sig.width == 0 {
            return Ok(None);
        }
        match lhs {
            LValue::Whole { .. } => Ok(Some((sig_id, 0, sig.width))),
            LValue::Slice { lo, width, .. } => {
                if *width == 0 {
                    Ok(None)
                } else {
                    Ok(Some((sig_id, *lo, *width)))
                }
            }
        }
    }

    fn emit_store(
        &self,
        sig_id: SignalId,
        lo: u32,
        val: &Val,
        deferred: bool,
        indent: usize,
        out: &mut String,
    ) -> Result<(), DynoError> {
        let pad = "  ".repeat(indent);
        let opc = if deferred { "STORE_DEFER" } else { "STORE" };
        let val_s = val.render(&self.module.name)?;
        let reg_ssa = self.sig_ssa(sig_id)?;
        if lo == 0 {
            let _ = writeln!(out, "{pad}{opc} {val_s}, {reg_ssa}");
        } else {
            let _ = writeln!(out, "{pad}{opc} {val_s}, {reg_ssa}, #32'd{lo}");
        }
        Ok(())
    }

    fn emit_stmt(
        &mut self,
        stmt: &Stmt,
        deferred: bool,
        indent: usize,
        out: &mut String,
    ) -> Result<(), DynoError> {
        let pad = "  ".repeat(indent);
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                let Some((sig_id, lo, width)) = self.resolve_lvalue(lhs)? else {
                    return Ok(());
                };
                if width == 0 || rhs.width() == 0 {
                    return Ok(());
                }
                let val = self.lower_expr(rhs, indent, out)?;
                self.emit_store(sig_id, lo, &val, deferred, indent, out)
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let then_has = stmts_have_nonzero_assign(then_stmts, &self.sig_map);
                let else_has = stmts_have_nonzero_assign(else_stmts, &self.sig_map);
                if !then_has && !else_has {
                    return Ok(());
                }

                let cond_val = if cond.width() == 0 {
                    Val::Const(BitConst::zero(1))
                } else {
                    self.lower_expr(cond, indent, out)?
                };

                // Constant-fold statically known branch conditions.
                if let Val::Const(c) = &cond_val {
                    validate_bit_const(c, &self.module.name)?;
                    let taken = c.bits.bytes().any(|b| b == b'1');
                    let branch = if taken { then_stmts } else { else_stmts };
                    for s in branch {
                        self.emit_stmt(s, deferred, indent, out)?;
                    }
                    return Ok(());
                }

                let cond_s = cond_val.render(&self.module.name)?;
                let then_block = self.id_gen.fresh_block();
                if else_has {
                    let else_block = self.id_gen.fresh_block();
                    let _ = writeln!(
                        out,
                        "{pad}IF {then_block}:block, {else_block}:block, {cond_s} {{"
                    );
                    for s in then_stmts {
                        self.emit_stmt(s, deferred, indent + 1, out)?;
                    }
                    let _ = writeln!(out, "{pad}}} {{");
                    for s in else_stmts {
                        self.emit_stmt(s, deferred, indent + 1, out)?;
                    }
                    let _ = writeln!(out, "{pad}}}");
                } else {
                    let _ = writeln!(out, "{pad}IF {then_block}:block, {cond_s} {{");
                    for s in then_stmts {
                        self.emit_stmt(s, deferred, indent + 1, out)?;
                    }
                    let _ = writeln!(out, "{pad}}}");
                }
                Ok(())
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let non_empty_items: Vec<&CaseItem> =
                    items.iter().filter(|it| !it.patterns.is_empty()).collect();
                if non_empty_items.is_empty() {
                    for s in default {
                        self.emit_stmt(s, deferred, indent, out)?;
                    }
                    return Ok(());
                }

                let scr_val = self.lower_expr(scrutinee, indent, out)?;
                let scr_s = scr_val.render(&self.module.name)?;
                let sw_block = self.id_gen.fresh_block();
                let _ = writeln!(out, "{pad}SWITCH {sw_block}:block, {scr_s} {{");

                let arm_pad = "  ".repeat(indent + 1);
                for item in non_empty_items {
                    let case_block = self.id_gen.fresh_block();
                    let mut pats = Vec::with_capacity(item.patterns.len());
                    for pat in &item.patterns {
                        pats.push(format_dyno_const(pat, &self.module.name)?);
                    }
                    if stmts_have_nonzero_assign(&item.stmts, &self.sig_map) {
                        let _ = writeln!(
                            out,
                            "{arm_pad}CASE {case_block}:block, {} {{",
                            pats.join(", ")
                        );
                        for s in &item.stmts {
                            self.emit_stmt(s, deferred, indent + 2, out)?;
                        }
                        let _ = writeln!(out, "{arm_pad}}}");
                    } else {
                        let _ = writeln!(
                            out,
                            "{arm_pad}CASE {case_block}:block, {} {{}}",
                            pats.join(", ")
                        );
                    }
                }

                let emit_default =
                    !default.is_empty() || !case_is_full(scrutinee.width(), items, &[]);
                if emit_default {
                    let def_block = self.id_gen.fresh_block();
                    if stmts_have_nonzero_assign(default, &self.sig_map) {
                        let _ = writeln!(out, "{arm_pad}CASE_DEFAULT {def_block}:block {{");
                        for s in default {
                            self.emit_stmt(s, deferred, indent + 2, out)?;
                        }
                        let _ = writeln!(out, "{arm_pad}}}");
                    } else {
                        let _ = writeln!(out, "{arm_pad}CASE_DEFAULT {def_block}:block {{}}");
                    }
                }

                let _ = writeln!(out, "{pad}}}");
                Ok(())
            }
        }
    }

    fn lower_expr(
        &mut self,
        expr: &Expr,
        indent: usize,
        out: &mut String,
    ) -> Result<Val, DynoError> {
        let w = expr.width();
        if w == 0 {
            return Ok(Val::Const(BitConst::zero(1)));
        }
        let pad = "  ".repeat(indent);

        match expr {
            Expr::Const(c) => {
                validate_bit_const(c, &self.module.name)?;
                Ok(Val::Const(c.clone()))
            }
            Expr::Signal { id, width } => {
                let reg_ssa = self.sig_ssa(*id)?.to_string();
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(out, "{pad}LOAD {dst}:wire({width}), {reg_ssa}");
                Ok(Val::Wire(dst))
            }
            Expr::Unary { op, operand, .. } => {
                let ow = operand.width();
                if ow == 0 {
                    let bit = match op {
                        UnaryOp::LogNot | UnaryOp::RedAnd => BitConst::from_u64(1, 1),
                        UnaryOp::RedOr | UnaryOp::RedXor | UnaryOp::BitNot => BitConst::zero(1),
                    };
                    return Ok(Val::Const(bit));
                }
                let x = self.lower_expr(operand, indent, out)?;
                if let Val::Const(c) = &x {
                    return Ok(Val::Const(eval_unary_const(*op, c)));
                }
                let x_s = x.render(&self.module.name)?;
                match op {
                    UnaryOp::BitNot => {
                        let dst = self.id_gen.fresh_wire();
                        let _ = writeln!(out, "{pad}NOT {dst}:wire({ow}), {x_s}");
                        Ok(Val::Wire(dst))
                    }
                    UnaryOp::LogNot => {
                        let dst = self.id_gen.fresh_wire();
                        let _ = writeln!(out, "{pad}ICMP_EQ {dst}:wire(1), {x_s}, #{ow}'d0");
                        Ok(Val::Wire(dst))
                    }
                    UnaryOp::RedAnd => {
                        let ones = format_all_ones(ow);
                        let dst = self.id_gen.fresh_wire();
                        let _ = writeln!(out, "{pad}ICMP_EQ {dst}:wire(1), {x_s}, {ones}");
                        Ok(Val::Wire(dst))
                    }
                    UnaryOp::RedOr => {
                        let dst = self.id_gen.fresh_wire();
                        let _ = writeln!(out, "{pad}ICMP_NE {dst}:wire(1), {x_s}, #{ow}'d0");
                        Ok(Val::Wire(dst))
                    }
                    UnaryOp::RedXor => {
                        if ow == 1 {
                            return Ok(x);
                        }
                        // Lower reduction XOR to a balanced binary XOR tree over 1-bit slices
                        // (Dyno's HW_RED_XOR opcode is not yet implemented in its backend passes).
                        let mut bits = Vec::with_capacity(ow as usize);
                        let b0 = self.id_gen.fresh_wire();
                        let _ = writeln!(out, "{pad}TRUNC {b0}:wire(1), {x_s}");
                        bits.push(b0);
                        for idx in 1..ow {
                            let bi = self.id_gen.fresh_wire();
                            let _ = writeln!(out, "{pad}SPLICE {bi}:wire(1), {x_s}, #32'd{idx}");
                            bits.push(bi);
                        }
                        let reduced = self.emit_balanced_xor_tree(&bits, indent, out);
                        Ok(Val::Wire(reduced))
                    }
                }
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
                    let bit = match op {
                        BinaryOp::Eq
                        | BinaryOp::ULte
                        | BinaryOp::UGte
                        | BinaryOp::SLte
                        | BinaryOp::SGte => BitConst::from_u64(1, 1),
                        _ => BitConst::zero(1),
                    };
                    return Ok(Val::Const(bit));
                }
                if matches!(op, BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr) && rw == 0 {
                    return self.lower_expr(lhs, indent, out);
                }

                let a = self.lower_expr(lhs, indent, out)?;
                let b = self.lower_expr(rhs, indent, out)?;

                if matches!(op, BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr) {
                    return self.lower_shift(*op, a, lw, b, rw, indent, out);
                }

                let a_s = a.render(&self.module.name)?;
                let b_s = b.render(&self.module.name)?;
                let (opc, out_w) = match op {
                    BinaryOp::BitAnd => ("AND", *width),
                    BinaryOp::BitOr => ("OR", *width),
                    BinaryOp::BitXor => ("XOR", *width),
                    BinaryOp::Add => ("ADD", *width),
                    BinaryOp::Sub => ("SUB", *width),
                    BinaryOp::Mul => ("MUL", *width),
                    BinaryOp::Div => ("UDIV", *width),
                    BinaryOp::Rem => ("UMOD", *width),
                    BinaryOp::Eq => ("ICMP_EQ", 1),
                    BinaryOp::Neq => ("ICMP_NE", 1),
                    BinaryOp::ULt => ("ICMP_ULT", 1),
                    BinaryOp::ULte => ("ICMP_ULE", 1),
                    BinaryOp::UGt => ("ICMP_UGT", 1),
                    BinaryOp::UGte => ("ICMP_UGE", 1),
                    BinaryOp::SLt => ("ICMP_SLT", 1),
                    BinaryOp::SLte => ("ICMP_SLE", 1),
                    BinaryOp::SGt => ("ICMP_SGT", 1),
                    BinaryOp::SGte => ("ICMP_SGE", 1),
                    BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => unreachable!(),
                };
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(out, "{pad}{opc} {dst}:wire({out_w}), {a_s}, {b_s}");
                Ok(Val::Wire(dst))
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
                let slice_w = eff_hi - eff_lo + 1;
                if let Expr::Signal { id, .. } = cur_op {
                    let reg_ssa = self.sig_ssa(*id)?.to_string();
                    let dst = self.id_gen.fresh_wire();
                    if eff_lo == 0 {
                        let _ = writeln!(out, "{pad}LOAD {dst}:wire({slice_w}), {reg_ssa}");
                    } else {
                        let _ = writeln!(
                            out,
                            "{pad}LOAD {dst}:wire({slice_w}), {reg_ssa}, #32'd{eff_lo}"
                        );
                    }
                    return Ok(Val::Wire(dst));
                }
                let x = self.lower_expr(cur_op, indent, out)?;
                if eff_lo == 0 && slice_w == ow {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    return Ok(Val::Const(slice_bit_const(c, eff_hi, eff_lo)));
                }
                let x_s = x.render(&self.module.name)?;
                let dst = self.id_gen.fresh_wire();
                if eff_lo == 0 {
                    let _ = writeln!(out, "{pad}TRUNC {dst}:wire({slice_w}), {x_s}");
                } else {
                    let _ = writeln!(
                        out,
                        "{pad}SPLICE {dst}:wire({slice_w}), {x_s}, #32'd{eff_lo}"
                    );
                }
                Ok(Val::Wire(dst))
            }
            Expr::Concat { parts, width } => {
                let mut lowered = Vec::new();
                for p in parts {
                    if p.width() > 0 {
                        lowered.push(self.lower_expr(p, indent, out)?);
                    }
                }
                if lowered.is_empty() {
                    return Ok(Val::Const(BitConst::zero(1)));
                }
                if lowered.len() == 1 {
                    return Ok(lowered.into_iter().next().unwrap());
                }
                if lowered.iter().all(|v| matches!(v, Val::Const(_))) {
                    let mut bits = String::with_capacity(*width as usize);
                    for v in lowered {
                        if let Val::Const(c) = v {
                            bits.push_str(&c.bits);
                        }
                    }
                    return Ok(Val::Const(BitConst {
                        width: *width,
                        bits,
                    }));
                }
                let mut rendered = Vec::with_capacity(lowered.len());
                for v in &lowered {
                    rendered.push(v.render(&self.module.name)?);
                }
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(
                    out,
                    "{pad}CONCAT {dst}:wire({width}), {}",
                    rendered.join(", ")
                );
                Ok(Val::Wire(dst))
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                if *count == 0 || *width == 0 {
                    return Ok(Val::Const(BitConst::zero(1)));
                }
                let x = self.lower_expr(operand, indent, out)?;
                if *count == 1 {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    return Ok(Val::Const(BitConst {
                        width: *width,
                        bits: c.bits.repeat(*count as usize),
                    }));
                }
                let x_s = x.render(&self.module.name)?;
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(out, "{pad}REPEAT {dst}:wire({width}), {x_s}");
                Ok(Val::Wire(dst))
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                if ow == 0 {
                    return Ok(Val::Const(BitConst::zero(*width)));
                }
                let x = self.lower_expr(operand, indent, out)?;
                if ow == *width {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    let pad_len = (*width - ow) as usize;
                    let mut bits = String::with_capacity(*width as usize);
                    for _ in 0..pad_len {
                        bits.push('0');
                    }
                    bits.push_str(&c.bits);
                    return Ok(Val::Const(BitConst {
                        width: *width,
                        bits,
                    }));
                }
                let x_s = x.render(&self.module.name)?;
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(out, "{pad}ZEXT {dst}:wire({width}), {x_s}");
                Ok(Val::Wire(dst))
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                if ow == 0 {
                    return Ok(Val::Const(BitConst::zero(*width)));
                }
                let x = self.lower_expr(operand, indent, out)?;
                if ow == *width {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    let sign_ch = c.bits.chars().next().unwrap_or('0');
                    let pad_len = (*width - ow) as usize;
                    let mut bits = String::with_capacity(*width as usize);
                    for _ in 0..pad_len {
                        bits.push(sign_ch);
                    }
                    bits.push_str(&c.bits);
                    return Ok(Val::Const(BitConst {
                        width: *width,
                        bits,
                    }));
                }
                let x_s = x.render(&self.module.name)?;
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(out, "{pad}SEXT {dst}:wire({width}), {x_s}");
                Ok(Val::Wire(dst))
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                width,
            } => {
                let c = self.lower_expr(cond, indent, out)?;
                let t = self.lower_expr(then_val, indent, out)?;
                let e = self.lower_expr(else_val, indent, out)?;
                if let Val::Const(cc) = &c {
                    let taken = cc.bits.bytes().any(|b| b == b'1');
                    return Ok(if taken { t } else { e });
                }
                let c_s = c.render(&self.module.name)?;
                let t_s = t.render(&self.module.name)?;
                let e_s = e.render(&self.module.name)?;
                let dst = self.id_gen.fresh_wire();
                let _ = writeln!(out, "{pad}MUX {dst}:wire({width}), {c_s}, {t_s}, {e_s}");
                Ok(Val::Wire(dst))
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => {
                let idx_w = index.width();
                let idx = self.lower_expr(index, indent, out)?;
                let mut lowered_elems = Vec::with_capacity(elements.len());
                for elem in elements {
                    lowered_elems.push(self.lower_expr(elem, indent, out)?);
                }
                if lowered_elems.is_empty() {
                    return Ok(Val::Const(BitConst::zero(*width)));
                }
                let idx_s = idx.render(&self.module.name)?;
                let tree = self.emit_balanced_select_mux(
                    &idx_s,
                    idx_w,
                    &lowered_elems,
                    0,
                    *width,
                    indent,
                    out,
                )?;
                let total_slots = if idx_w >= 32 {
                    u64::MAX
                } else {
                    1u64 << idx_w
                };
                if *default_zero && (lowered_elems.len() as u64) < total_slots {
                    let in_range = self.id_gen.fresh_wire();
                    let len_lit = format_dyno_const(
                        &BitConst::from_u64(lowered_elems.len() as u64, idx_w),
                        &self.module.name,
                    )?;
                    let _ = writeln!(
                        out,
                        "{pad}ICMP_ULT {in_range}:wire(1), {idx_s}, {len_lit}"
                    );
                    let tree_s = tree.render(&self.module.name)?;
                    let dst = self.id_gen.fresh_wire();
                    let _ = writeln!(
                        out,
                        "{pad}MUX {dst}:wire({width}), {in_range}, {tree_s}, #{width}'d0"
                    );
                    Ok(Val::Wire(dst))
                } else {
                    Ok(tree)
                }
            }
        }
    }

    /// Lowers `Shl`, `LShr`, and `AShr` while strictly satisfying Dyno's `CheckPass` invariant
    /// that all operands of `SLL`/`SRL`/`SRA` match the output width (`lw`).
    #[allow(clippy::too_many_arguments)]
    fn lower_shift(
        &mut self,
        op: BinaryOp,
        lhs: Val,
        lw: u32,
        rhs: Val,
        rw: u32,
        indent: usize,
        out: &mut String,
    ) -> Result<Val, DynoError> {
        let pad = "  ".repeat(indent);
        let opc = match op {
            BinaryOp::Shl => "SLL",
            BinaryOp::LShr => "SRL",
            BinaryOp::AShr => "SRA",
            _ => unreachable!(),
        };

        // Constant shift amount: handle out-of-bounds cleanly and resize constant to `lw`.
        if let Val::Const(rc) = &rhs {
            let shamt = rc.as_u128().unwrap_or(u128::MAX);
            if shamt == 0 {
                return Ok(lhs);
            }
            if shamt >= lw as u128 {
                return self.emit_shift_oob_val(op, &lhs, lw, indent, out);
            }
            let a_s = lhs.render(&self.module.name)?;
            let sh_const = format_dyno_const(&BitConst::from_u128(shamt, lw), &self.module.name)?;
            let dst = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}{opc} {dst}:wire({lw}), {a_s}, {sh_const}");
            return Ok(Val::Wire(dst));
        }

        let a_s = lhs.render(&self.module.name)?;
        let b_s = rhs.render(&self.module.name)?;

        if rw == lw {
            let dst = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}{opc} {dst}:wire({lw}), {a_s}, {b_s}");
            Ok(Val::Wire(dst))
        } else if rw < lw {
            let ext_sh = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}ZEXT {ext_sh}:wire({lw}), {b_s}");
            let dst = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}{opc} {dst}:wire({lw}), {a_s}, {ext_sh}");
            Ok(Val::Wire(dst))
        } else {
            // `rw > lw`: guard against shift amounts >= `lw` before truncating `rhs` to `lw` bits.
            let lw_lit = format_dyno_const(&BitConst::from_u64(lw as u64, rw), &self.module.name)?;
            let oob = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}ICMP_UGE {oob}:wire(1), {b_s}, {lw_lit}");
            let trunc_sh = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}TRUNC {trunc_sh}:wire({lw}), {b_s}");
            let shifted = self.id_gen.fresh_wire();
            let _ = writeln!(out, "{pad}{opc} {shifted}:wire({lw}), {a_s}, {trunc_sh}");
            let oob_val = self.emit_shift_oob_val(op, &lhs, lw, indent, out)?;
            let oob_val_s = oob_val.render(&self.module.name)?;
            let dst = self.id_gen.fresh_wire();
            let _ = writeln!(
                out,
                "{pad}MUX {dst}:wire({lw}), {oob}, {oob_val_s}, {shifted}"
            );
            Ok(Val::Wire(dst))
        }
    }

    fn emit_shift_oob_val(
        &mut self,
        op: BinaryOp,
        lhs: &Val,
        lw: u32,
        indent: usize,
        out: &mut String,
    ) -> Result<Val, DynoError> {
        if op != BinaryOp::AShr {
            return Ok(Val::Const(BitConst::zero(lw)));
        }
        if let Val::Const(c) = lhs {
            let sign_ch = c.bits.chars().next().unwrap_or('0');
            return Ok(Val::Const(BitConst {
                width: lw,
                bits: std::iter::repeat_n(sign_ch, lw as usize).collect(),
            }));
        }
        if lw == 1 {
            return Ok(lhs.clone());
        }
        let pad = "  ".repeat(indent);
        let a_s = lhs.render(&self.module.name)?;
        let sign = self.id_gen.fresh_wire();
        let _ = writeln!(out, "{pad}SPLICE {sign}:wire(1), {a_s}, #32'd{}", lw - 1);
        let rep = self.id_gen.fresh_wire();
        let _ = writeln!(out, "{pad}REPEAT {rep}:wire({lw}), {sign}");
        Ok(Val::Wire(rep))
    }

    fn emit_balanced_xor_tree(&mut self, wires: &[String], indent: usize, out: &mut String) -> String {
        debug_assert!(!wires.is_empty());
        if wires.len() == 1 {
            return wires[0].clone();
        }
        let mid = wires.len() / 2;
        let lo = self.emit_balanced_xor_tree(&wires[..mid], indent, out);
        let hi = self.emit_balanced_xor_tree(&wires[mid..], indent, out);
        let pad = "  ".repeat(indent);
        let dst = self.id_gen.fresh_wire();
        let _ = writeln!(out, "{pad}XOR {dst}:wire(1), {lo}, {hi}");
        dst
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_balanced_select_mux(
        &mut self,
        idx_s: &str,
        idx_w: u32,
        elems: &[Val],
        base: usize,
        width: u32,
        indent: usize,
        out: &mut String,
    ) -> Result<Val, DynoError> {
        if elems.len() == 1 {
            return Ok(elems[0].clone());
        }
        let mid = elems.len() / 2;
        let pivot = base + mid;
        if idx_w < usize::BITS && pivot >= (1usize << idx_w) {
            return self.emit_balanced_select_mux(
                idx_s,
                idx_w,
                &elems[..mid],
                base,
                width,
                indent,
                out,
            );
        }
        let lo = self.emit_balanced_select_mux(
            idx_s,
            idx_w,
            &elems[..mid],
            base,
            width,
            indent,
            out,
        )?;
        let hi = self.emit_balanced_select_mux(
            idx_s,
            idx_w,
            &elems[mid..],
            pivot,
            width,
            indent,
            out,
        )?;
        let pad = "  ".repeat(indent);
        let cond = self.id_gen.fresh_wire();
        if elems.len() == 2 {
            let base_lit =
                format_dyno_const(&BitConst::from_u64(base as u64, idx_w), &self.module.name)?;
            let _ = writeln!(out, "{pad}ICMP_EQ {cond}:wire(1), {idx_s}, {base_lit}");
        } else {
            let pivot_lit =
                format_dyno_const(&BitConst::from_u64(pivot as u64, idx_w), &self.module.name)?;
            let _ = writeln!(out, "{pad}ICMP_ULT {cond}:wire(1), {idx_s}, {pivot_lit}");
        }
        let lo_s = lo.render(&self.module.name)?;
        let hi_s = hi.render(&self.module.name)?;
        let dst = self.id_gen.fresh_wire();
        let _ = writeln!(out, "{pad}MUX {dst}:wire({width}), {cond}, {lo_s}, {hi_s}");
        Ok(Val::Wire(dst))
    }
}

fn stmts_have_nonzero_assign(stmts: &[Stmt], sig_map: &HashMap<SignalId, &IrSignal>) -> bool {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                if rhs.width() == 0 {
                    continue;
                }
                let Some(&sig) = sig_map.get(&lhs.signal()) else {
                    return true;
                };
                if sig.width == 0 {
                    continue;
                }
                let lw = match lhs {
                    LValue::Whole { .. } => sig.width,
                    LValue::Slice { width, .. } => *width,
                };
                if lw > 0 {
                    return true;
                }
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                if stmts_have_nonzero_assign(then_stmts, sig_map)
                    || stmts_have_nonzero_assign(else_stmts, sig_map)
                {
                    return true;
                }
            }
            Stmt::Case { items, default, .. } => {
                if items
                    .iter()
                    .any(|it| stmts_have_nonzero_assign(&it.stmts, sig_map))
                    || stmts_have_nonzero_assign(default, sig_map)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn case_is_full(scrutinee_width: u32, items: &[CaseItem], default: &[Stmt]) -> bool {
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

fn validate_bit_const(c: &BitConst, module_name: &str) -> Result<(), DynoError> {
    if !c.bits.bytes().all(|b| b == b'0' || b == b'1') {
        return Err(DynoError::InvalidIr(format!(
            "module '{module_name}': non-binary BitConst \"{}\"",
            c.bits
        )));
    }
    if c.bits.len() != c.width as usize {
        return Err(DynoError::InvalidIr(format!(
            "module '{module_name}': BitConst width {} does not match bit string length {}",
            c.width,
            c.bits.len()
        )));
    }
    Ok(())
}

/// Formats a strictly two-state [`BitConst`] as a Dyno-IR constant operand (`#<width>'d<val>` or
/// `#<width>'h<hex>`), matching `dyno::BigInt::parseDyno`.
fn format_dyno_const(c: &BitConst, module_name: &str) -> Result<String, DynoError> {
    validate_bit_const(c, module_name)?;
    if c.width == 0 {
        return Ok("#1'd0".to_string());
    }
    if c.bits.bytes().all(|b| b == b'0') {
        return Ok(format!("#{}'d0", c.width));
    }
    if c.bits.len() <= 64 {
        let val = u64::from_str_radix(&c.bits, 2).unwrap_or(0);
        if val <= 255 {
            return Ok(format!("#{}'d{val}", c.width));
        }
    }
    Ok(format!("#{}'h{}", c.width, bin_to_hex(&c.bits)))
}

fn format_all_ones(width: u32) -> String {
    if width <= 8 {
        let val = (1u64 << width) - 1;
        format!("#{width}'d{val}")
    } else {
        let bits = "1".repeat(width as usize);
        format!("#{width}'h{}", bin_to_hex(&bits))
    }
}

fn eval_unary_const(op: UnaryOp, c: &BitConst) -> BitConst {
    match op {
        UnaryOp::BitNot => BitConst {
            width: c.width,
            bits: c
                .bits
                .bytes()
                .map(|b| if b == b'1' { '0' } else { '1' })
                .collect(),
        },
        UnaryOp::LogNot => BitConst::from_u64(u64::from(c.bits.bytes().all(|b| b == b'0')), 1),
        UnaryOp::RedAnd => BitConst::from_u64(u64::from(c.bits.bytes().all(|b| b == b'1')), 1),
        UnaryOp::RedOr => BitConst::from_u64(u64::from(c.bits.bytes().any(|b| b == b'1')), 1),
        UnaryOp::RedXor => {
            let parity = c.bits.bytes().filter(|&b| b == b'1').count() & 1;
            BitConst::from_u64(parity as u64, 1)
        }
    }
}

fn slice_bit_const(c: &BitConst, hi: u32, lo: u32) -> BitConst {
    // `c.bits` is MSB-first: bit `c.width - 1` is at index 0, bit `0` is at index `c.width - 1`.
    let n = c.bits.len() as u32;
    let start = (n - 1 - hi) as usize;
    let end = (n - lo) as usize;
    BitConst {
        width: hi - lo + 1,
        bits: c.bits[start..end].to_string(),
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

fn escape_dyno_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn is_valid_dyno_src_loc_file(file: &str) -> bool {
    !file.is_empty()
        && !file
            .chars()
            .any(|c| matches!(c, ':' | '"' | '\\' | '\n' | '\r'))
}
