use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;

use neo_ir::{
    BinaryOp, BitConst, CaseItem, ClockEdge, Expr, IrAssign, IrCombBlock, IrDesign, IrInstance,
    IrModule, IrResetKind, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind,
    Stmt, UnaryOp, alloc_unique_ident, module_port_names, sanitize_ident,
};

use crate::ffi::{
    DynoBuilder, FfiBinaryOp, FfiSensMode, FfiUnaryOp, ModHandle, RegHandle, TrigHandle, ValHandle,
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

/// Lowers an [`IrDesign`] into [Dyno-IR](https://github.com/dyno-ir/dyno) using Dyno's C++
/// `HWInstrBuilderStack`, verifies the constructed IR with `dyno::CheckPass`, and serializes it
/// with `dyno::HWCtxPrinter`.
pub fn emit_dyno(design: &IrDesign, _opts: &DynoOptions) -> Result<String, DynoError> {
    if design
        .modules
        .iter()
        .any(|m| !matches!(m.implementation, neo_ir::Implementation::Rtl))
    {
        return Err(DynoError::InvalidIr(
            "external and memory modules require SystemVerilog output".into(),
        ));
    }
    if design.modules.iter().any(|m| !m.properties.is_empty()) {
        return Err(DynoError::InvalidIr(
            "clocked properties require SystemVerilog output".into(),
        ));
    }
    if design.modules.is_empty() {
        return Err(DynoError::NoModules);
    }

    let mod_names: HashMap<ModuleId, String> = neo_ir::design_module_names(design);
    let ordered = topo_order_modules(design);

    let mut builder = DynoBuilder::new()?;
    let mut mod_handles: HashMap<ModuleId, ModHandle> = HashMap::with_capacity(ordered.len());

    for module in ordered {
        let mut emitter = ModuleEmitter::new(design, module, &mod_names, &mod_handles, &mut builder);
        let mod_h = emitter.emit()?;
        mod_handles.insert(module.id, mod_h);
    }

    builder.check()?;
    builder.print()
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

/// A lowered expression value: either a Dyno `HWValue` handle or an unmaterialized two-state
/// constant kept in Rust for lightweight constant folding.
#[derive(Debug, Clone)]
enum Val {
    Handle(ValHandle),
    Const(BitConst),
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

struct ModuleEmitter<'a, 'b> {
    design: &'a IrDesign,
    module: &'a IrModule,
    mod_names: &'a HashMap<ModuleId, String>,
    mod_handles: &'a HashMap<ModuleId, ModHandle>,
    builder: &'b mut DynoBuilder,
    sig_map: HashMap<SignalId, &'a IrSignal>,
    sig_display_names: HashMap<SignalId, String>,
    sig_regs: HashMap<SignalId, RegHandle>,
    inst_names: Vec<String>,
}

impl<'a, 'b> ModuleEmitter<'a, 'b> {
    fn new(
        design: &'a IrDesign,
        module: &'a IrModule,
        mod_names: &'a HashMap<ModuleId, String>,
        mod_handles: &'a HashMap<ModuleId, ModHandle>,
        builder: &'b mut DynoBuilder,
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

        Self {
            design,
            module,
            mod_names,
            mod_handles,
            builder,
            sig_map,
            sig_display_names,
            sig_regs: HashMap::new(),
            inst_names,
        }
    }

    fn sig_reg(&self, id: SignalId) -> Result<RegHandle, DynoError> {
        self.sig_regs.get(&id).copied().ok_or_else(|| {
            DynoError::InvalidIr(format!(
                "module '{}': unknown or zero-width SignalId({})",
                self.module.name, id.0
            ))
        })
    }

    fn materialize(&mut self, val: &Val) -> Result<ValHandle, DynoError> {
        match val {
            Val::Handle(h) => Ok(*h),
            Val::Const(c) => {
                validate_bit_const(c, &self.module.name)?;
                if c.width == 0 {
                    self.builder.const_u64(0, 1)
                } else {
                    self.builder.const_from_bits(&c.bits)
                }
            }
        }
    }

    fn emit(&mut self) -> Result<ModHandle, DynoError> {
        let mod_name = self
            .mod_names
            .get(&self.module.id)
            .map(String::as_str)
            .unwrap_or("module_");

        let loc = self.design.module_locs.get(&self.module.id).and_then(|l| {
            if is_valid_dyno_src_loc_file(&l.file) {
                Some((l.file.as_str(), l.line, l.col))
            } else {
                None
            }
        });

        let mod_h = self.builder.build_module(mod_name, loc)?;

        let debug = self.design.module_debug.get(&self.module.id);

        // 1. Ports (must come first in the module block for Dyno's ModuleIRef::ports()).
        for port in &self.module.ports {
            let Some(&sig) = self.sig_map.get(&port.signal) else {
                continue;
            };
            if sig.width == 0 {
                continue;
            }
            let disp = self
                .sig_display_names
                .get(&port.signal)
                .map(String::as_str)
                .unwrap_or(&port.name);
            let is_output = matches!(port.dir, PortDir::Output);
            let sig_loc = debug
                .and_then(|d| d.signal_locs.get(&port.signal))
                .and_then(|l| is_valid_dyno_src_loc_file(&l.file).then_some((l.file.as_str(), l.line, l.col)));
            self.builder.set_src_loc(sig_loc);
            let reg_h = self.builder.build_port(mod_h, is_output, sig.width, disp)?;
            self.builder.clear_src_loc();
            self.sig_regs.insert(port.signal, reg_h);
        }

        // 2. Internal registers (must immediately follow ports for Dyno's ModuleIRef::regs()).
        for sig in &self.module.signals {
            if !matches!(sig.kind, SignalKind::Wire | SignalKind::Reg) || sig.width == 0 {
                continue;
            }
            let disp = self
                .sig_display_names
                .get(&sig.id)
                .map(String::as_str)
                .unwrap_or(&sig.name);
            let sig_loc = debug
                .and_then(|d| d.signal_locs.get(&sig.id))
                .and_then(|l| is_valid_dyno_src_loc_file(&l.file).then_some((l.file.as_str(), l.line, l.col)));
            self.builder.set_src_loc(sig_loc);
            let reg_h = self.builder.build_register(sig.width, Some(disp))?;
            self.builder.clear_src_loc();
            self.sig_regs.insert(sig.id, reg_h);
        }

        // Plan instances while still in the register header section so any dummy registers for
        // unconnected child ports are created before triggers/instances/processes.
        let mut planned_instances: Vec<(String, String, ModHandle, Vec<RegHandle>)> = Vec::new();
        for (inst_idx, inst) in self.module.instances.iter().enumerate() {
            let planned = self.plan_instance(inst_idx, inst)?;
            planned_instances.push((inst.name.clone(), planned.0, planned.1, planned.2));
        }

        // 3. Deduplicated triggers (immediately follow registers for ModuleIRef::header_end()).
        let mut trigger_map: HashMap<TriggerKey, TrigHandle> = HashMap::new();
        let mut active_seqs: Vec<(usize, &'a IrSeqBlock, TrigHandle)> = Vec::new();
        for (seq_idx, seq) in self.module.seq_blocks.iter().enumerate() {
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
            let trig_h = match trigger_map.entry(key) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let clk_reg = self.sig_reg(key.clock)?;
                    let clk_mode = match key.edge {
                        ClockEdge::Posedge => FfiSensMode::Posedge,
                        ClockEdge::Negedge => FfiSensMode::Negedge,
                    };
                    let mut entries = vec![(clk_reg, clk_mode)];
                    if let Some(rst_id) = key.async_reset {
                        let rst_reg = self.sig_reg(rst_id)?;
                        entries.push((rst_reg, FfiSensMode::Posedge));
                    }
                    let trig_h = self.builder.build_trigger(&entries)?;
                    *entry.insert(trig_h)
                }
            };
            active_seqs.push((seq_idx, seq, trig_h));
        }
        drop(trigger_map);

        // 4. Child module instances.
        for (raw_inst_name, inst_name, child_mod_h, port_regs) in planned_instances {
            let inst_loc = debug
                .and_then(|d| d.instance_locs.get(&raw_inst_name))
                .and_then(|l| is_valid_dyno_src_loc_file(&l.file).then_some((l.file.as_str(), l.line, l.col)));
            self.builder.set_src_loc(inst_loc);
            self.builder
                .build_instance(child_mod_h, &port_regs, &inst_name)?;
            self.builder.clear_src_loc();
        }

        // 5. Continuous assignments (one COMB_PROCESS_DEF each for order-independent concurrency).
        for assign in &self.module.assigns {
            let assign_loc = debug
                .and_then(|d| d.assign_locs.get(&assign.lhs.signal()))
                .and_then(|l| is_valid_dyno_src_loc_file(&l.file).then_some((l.file.as_str(), l.line, l.col)));
            self.builder.set_src_loc(assign_loc);
            let res = self.emit_assign(mod_h, assign);
            self.builder.clear_src_loc();
            res?;
        }

        // 6. Combinational procedural blocks.
        for (comb_idx, comb) in self.module.comb_blocks.iter().enumerate() {
            let comb_loc = debug
                .and_then(|d| d.comb_locs.get(&comb_idx))
                .and_then(|l| is_valid_dyno_src_loc_file(&l.file).then_some((l.file.as_str(), l.line, l.col)));
            self.builder.set_src_loc(comb_loc);
            let res = self.emit_comb_block(mod_h, comb);
            self.builder.clear_src_loc();
            res?;
        }

        // 7. Sequential procedural blocks.
        for (seq_idx, seq, trig_h) in active_seqs {
            let seq_loc = debug
                .and_then(|d| d.seq_locs.get(&seq_idx))
                .and_then(|l| is_valid_dyno_src_loc_file(&l.file).then_some((l.file.as_str(), l.line, l.col)));
            self.builder.set_src_loc(seq_loc);
            let res = self.emit_seq_block(mod_h, seq, trig_h);
            self.builder.clear_src_loc();
            res?;
        }

        Ok(mod_h)
    }

    fn plan_instance(
        &mut self,
        inst_idx: usize,
        inst: &IrInstance,
    ) -> Result<(String, ModHandle, Vec<RegHandle>), DynoError> {
        let child_mod = self.design.module(inst.module).ok_or_else(|| {
            DynoError::InvalidIr(format!(
                "module '{}': instance '{}' references unknown ModuleId({})",
                self.module.name, inst.name, inst.module.0
            ))
        })?;
        let child_mod_h = self.mod_handles.get(&inst.module).copied().ok_or_else(|| {
            DynoError::InvalidIr(format!(
                "module '{}': instance '{}' references cyclic or unemitted ModuleId({})",
                self.module.name, inst.name, inst.module.0
            ))
        })?;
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
                port_regs.push(self.sig_reg(parent_sig_id)?);
            } else {
                // Unconnected child port (e.g. unused output): bind a fresh dummy register.
                let dummy = self.builder.build_register(child_w, None)?;
                port_regs.push(dummy);
            }
        }

        Ok((inst_name, child_mod_h, port_regs))
    }

    fn seq_block_has_work(&self, seq: &IrSeqBlock) -> bool {
        let body_has = stmts_have_nonzero_assign(&seq.stmts, &self.sig_map);
        let reset_has = seq
            .reset
            .as_ref()
            .is_some_and(|r| stmts_have_nonzero_assign(&r.stmts, &self.sig_map));
        body_has || reset_has
    }

    fn emit_assign(&mut self, mod_h: ModHandle, assign: &IrAssign) -> Result<(), DynoError> {
        let Some((sig_id, lo, width)) = self.resolve_lvalue(&assign.lhs)? else {
            return Ok(());
        };
        if width == 0 || assign.rhs.width() == 0 {
            return Ok(());
        }

        self.builder.set_insert_module_end(mod_h)?;
        self.builder.begin_comb_process()?;
        let val = self.lower_expr(&assign.rhs)?;
        self.emit_store(sig_id, lo, &val, false)
    }

    fn emit_comb_block(
        &mut self,
        mod_h: ModHandle,
        block: &IrCombBlock,
    ) -> Result<(), DynoError> {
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

        self.builder.set_insert_module_end(mod_h)?;
        self.builder.begin_comb_process()?;

        for target in cond_inits {
            let zero = Val::Const(BitConst::zero(target.width));
            self.emit_store(target.signal, target.lo, &zero, false)?;
        }
        for stmt in &block.stmts {
            self.emit_stmt(stmt, false)?;
        }
        Ok(())
    }

    fn emit_seq_block(
        &mut self,
        mod_h: ModHandle,
        block: &IrSeqBlock,
        trig_h: TrigHandle,
    ) -> Result<(), DynoError> {
        self.builder.set_insert_module_end(mod_h)?;
        self.builder.begin_seq_process(trig_h)?;

        if let Some(reset) = &block.reset {
            let rst_reg = self.sig_reg(reset.signal)?;
            let rst_val = self.builder.build_load(rst_reg, 1, 0)?;

            let has_body = stmts_have_nonzero_assign(&block.stmts, &self.sig_map);
            let if_h = self.builder.begin_if(rst_val, has_body)?;
            for stmt in &reset.stmts {
                self.emit_stmt(stmt, true)?;
            }
            if has_body {
                self.builder.if_else(if_h)?;
                for stmt in &block.stmts {
                    self.emit_stmt(stmt, true)?;
                }
            }
            self.builder.end_if()?;
        } else {
            for stmt in &block.stmts {
                self.emit_stmt(stmt, true)?;
            }
        }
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
        &mut self,
        sig_id: SignalId,
        lo: u32,
        val: &Val,
        deferred: bool,
    ) -> Result<(), DynoError> {
        let reg_h = self.sig_reg(sig_id)?;
        let val_h = self.materialize(val)?;
        self.builder.build_store(reg_h, val_h, deferred, lo)
    }

    fn emit_stmt(&mut self, stmt: &Stmt, deferred: bool) -> Result<(), DynoError> {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                let Some((sig_id, lo, width)) = self.resolve_lvalue(lhs)? else {
                    return Ok(());
                };
                if width == 0 || rhs.width() == 0 {
                    return Ok(());
                }
                let val = self.lower_expr(rhs)?;
                self.emit_store(sig_id, lo, &val, deferred)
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
                    self.lower_expr(cond)?
                };

                // Constant-fold statically known branch conditions.
                if let Val::Const(c) = &cond_val {
                    validate_bit_const(c, &self.module.name)?;
                    let taken = c.bits.bytes().any(|b| b == b'1');
                    let branch = if taken { then_stmts } else { else_stmts };
                    for s in branch {
                        self.emit_stmt(s, deferred)?;
                    }
                    return Ok(());
                }

                let cond_h = self.materialize(&cond_val)?;
                let if_h = self.builder.begin_if(cond_h, else_has)?;
                for s in then_stmts {
                    self.emit_stmt(s, deferred)?;
                }
                if else_has {
                    self.builder.if_else(if_h)?;
                    for s in else_stmts {
                        self.emit_stmt(s, deferred)?;
                    }
                }
                self.builder.end_if()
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
                        self.emit_stmt(s, deferred)?;
                    }
                    return Ok(());
                }

                if scrutinee.width() == 1 && non_empty_items.len() <= 2 {
                    let mut arm_true: Option<&[Stmt]> = None;
                    let mut arm_false: Option<&[Stmt]> = None;
                    let mut is_1bit_if = true;
                    for item in &non_empty_items {
                        if item.patterns.len() != 1 {
                            is_1bit_if = false;
                            break;
                        }
                        match item.patterns[0].as_u128() {
                            Some(1) if arm_true.is_none() => arm_true = Some(&item.stmts),
                            Some(0) if arm_false.is_none() => arm_false = Some(&item.stmts),
                            _ => {
                                is_1bit_if = false;
                                break;
                            }
                        }
                    }
                    if is_1bit_if {
                        let on_true = arm_true.unwrap_or(default);
                        let on_false = arm_false.unwrap_or(default);
                        let then_has = stmts_have_nonzero_assign(on_true, &self.sig_map);
                        let else_has = stmts_have_nonzero_assign(on_false, &self.sig_map);
                        if !then_has && !else_has {
                            return Ok(());
                        }
                        let scr_val = self.lower_expr(scrutinee)?;
                        if let Val::Const(c) = &scr_val {
                            validate_bit_const(c, &self.module.name)?;
                            let taken = c.bits.bytes().any(|b| b == b'1');
                            let branch = if taken { on_true } else { on_false };
                            for s in branch {
                                self.emit_stmt(s, deferred)?;
                            }
                            return Ok(());
                        }
                        let cond_h = self.materialize(&scr_val)?;
                        if !then_has {
                            let neg_h = self.builder.build_unary(FfiUnaryOp::LogNot, cond_h)?;
                            let _if_h = self.builder.begin_if(neg_h, false)?;
                            for s in on_false {
                                self.emit_stmt(s, deferred)?;
                            }
                            return self.builder.end_if();
                        }
                        let if_h = self.builder.begin_if(cond_h, else_has)?;
                        for s in on_true {
                            self.emit_stmt(s, deferred)?;
                        }
                        if else_has {
                            self.builder.if_else(if_h)?;
                            for s in on_false {
                                self.emit_stmt(s, deferred)?;
                            }
                        }
                        return self.builder.end_if();
                    }
                }

                let scr_val = self.lower_expr(scrutinee)?;
                let scr_h = self.materialize(&scr_val)?;
                let sw_h = self.builder.begin_switch(scr_h)?;

                for item in non_empty_items {
                    let mut labels = Vec::with_capacity(item.patterns.len());
                    for pat in &item.patterns {
                        validate_bit_const(pat, &self.module.name)?;
                        let lbl_h = if pat.width == 0 {
                            self.builder.const_u64(0, 1)?
                        } else {
                            self.builder.const_from_bits(&pat.bits)?
                        };
                        labels.push(lbl_h);
                    }
                    self.builder.begin_case(sw_h, &labels)?;
                    if stmts_have_nonzero_assign(&item.stmts, &self.sig_map) {
                        for s in &item.stmts {
                            self.emit_stmt(s, deferred)?;
                        }
                    }
                    self.builder.end_case()?;
                }

                let emit_default =
                    !default.is_empty() || !case_is_full(scrutinee.width(), items, &[]);
                if emit_default {
                    self.builder.begin_case_default(sw_h)?;
                    if stmts_have_nonzero_assign(default, &self.sig_map) {
                        for s in default {
                            self.emit_stmt(s, deferred)?;
                        }
                    }
                    self.builder.end_case()?;
                }

                self.builder.end_switch()
            }
        }
    }

    fn lower_expr(&mut self, expr: &Expr) -> Result<Val, DynoError> {
        let w = expr.width();
        if w == 0 {
            return Ok(Val::Const(BitConst::zero(1)));
        }

        match expr {
            Expr::Const(c) => {
                validate_bit_const(c, &self.module.name)?;
                Ok(Val::Const(c.clone()))
            }
            Expr::Signal { id, width } => {
                let reg_h = self.sig_reg(*id)?;
                let val_h = self.builder.build_load(reg_h, *width, 0)?;
                Ok(Val::Handle(val_h))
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
                let x = self.lower_expr(operand)?;
                if let Val::Const(c) = &x {
                    return Ok(Val::Const(eval_unary_const(*op, c)));
                }
                if *op == UnaryOp::RedXor && ow == 1 {
                    return Ok(x);
                }
                let x_h = self.materialize(&x)?;
                let ffi_op = match op {
                    UnaryOp::BitNot => FfiUnaryOp::BitNot,
                    UnaryOp::LogNot => FfiUnaryOp::LogNot,
                    UnaryOp::RedAnd => FfiUnaryOp::RedAnd,
                    UnaryOp::RedOr => FfiUnaryOp::RedOr,
                    UnaryOp::RedXor => FfiUnaryOp::RedXor,
                };
                Ok(Val::Handle(self.builder.build_unary(ffi_op, x_h)?))
            }
            Expr::Binary { op, lhs, rhs, .. } => {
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
                    return self.lower_expr(lhs);
                }

                let a = self.lower_expr(lhs)?;
                let b = self.lower_expr(rhs)?;

                if matches!(op, BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr) {
                    return self.lower_shift(*op, a, lw, b, rw);
                }

                let a_h = self.materialize(&a)?;
                let b_h = self.materialize(&b)?;
                let ffi_op = match op {
                    BinaryOp::BitAnd => FfiBinaryOp::BitAnd,
                    BinaryOp::BitOr => FfiBinaryOp::BitOr,
                    BinaryOp::BitXor => FfiBinaryOp::BitXor,
                    BinaryOp::Add => FfiBinaryOp::Add,
                    BinaryOp::Sub => FfiBinaryOp::Sub,
                    BinaryOp::Mul => FfiBinaryOp::Mul,
                    BinaryOp::Div => FfiBinaryOp::UDiv,
                    BinaryOp::Rem => FfiBinaryOp::UMod,
                    BinaryOp::Eq => FfiBinaryOp::Eq,
                    BinaryOp::Neq => FfiBinaryOp::Neq,
                    BinaryOp::ULt => FfiBinaryOp::ULt,
                    BinaryOp::ULte => FfiBinaryOp::ULte,
                    BinaryOp::UGt => FfiBinaryOp::UGt,
                    BinaryOp::UGte => FfiBinaryOp::UGte,
                    BinaryOp::SLt => FfiBinaryOp::SLt,
                    BinaryOp::SLte => FfiBinaryOp::SLte,
                    BinaryOp::SGt => FfiBinaryOp::SGt,
                    BinaryOp::SGte => FfiBinaryOp::SGte,
                    BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => unreachable!(),
                };
                Ok(Val::Handle(self.builder.build_binary(ffi_op, a_h, b_h)?))
            }
            Expr::Slice { operand, hi, lo } => {
                let mut cur_op = operand.as_ref();
                let mut eff_lo = *lo;
                let mut eff_hi = *hi;
                if eff_lo > eff_hi || eff_hi >= cur_op.width() {
                    return Err(DynoError::InvalidIr(format!(
                        "module '{}': slice [{eff_hi}:{eff_lo}] out of bounds for {}-bit operand",
                        self.module.name,
                        cur_op.width()
                    )));
                }
                while let Expr::Slice {
                    operand: inner,
                    lo: inner_lo,
                    hi: inner_hi,
                } = cur_op
                {
                    let inner_w = inner.width();
                    if *inner_lo > *inner_hi || *inner_hi >= inner_w {
                        return Err(DynoError::InvalidIr(format!(
                            "module '{}': slice [{inner_hi}:{inner_lo}] out of bounds for {inner_w}-bit operand",
                            self.module.name
                        )));
                    }
                    eff_lo = eff_lo.checked_add(*inner_lo).ok_or_else(|| {
                        DynoError::InvalidIr(format!(
                            "module '{}': nested slice offset overflow",
                            self.module.name
                        ))
                    })?;
                    eff_hi = eff_hi.checked_add(*inner_lo).ok_or_else(|| {
                        DynoError::InvalidIr(format!(
                            "module '{}': nested slice offset overflow",
                            self.module.name
                        ))
                    })?;
                    cur_op = inner.as_ref();
                }
                let ow = cur_op.width();
                if eff_hi >= ow {
                    return Err(DynoError::InvalidIr(format!(
                        "module '{}': slice [{eff_hi}:{eff_lo}] out of bounds for {ow}-bit operand",
                        self.module.name
                    )));
                }
                let slice_w = eff_hi
                    .checked_sub(eff_lo)
                    .and_then(|d| d.checked_add(1))
                    .ok_or_else(|| {
                        DynoError::InvalidIr(format!(
                            "module '{}': invalid slice width [{eff_hi}:{eff_lo}]",
                            self.module.name
                        ))
                    })?;
                if let Expr::Signal { id, .. } = cur_op {
                    if !self.sig_map.get(id).is_some_and(|s| eff_hi < s.width) {
                        return Err(DynoError::InvalidIr(format!(
                            "module '{}': slice [{eff_hi}:{eff_lo}] out of bounds for SignalId({})",
                            self.module.name, id.0
                        )));
                    }
                    let reg_h = self.sig_reg(*id)?;
                    let val_h = self.builder.build_load(reg_h, slice_w, eff_lo)?;
                    return Ok(Val::Handle(val_h));
                }
                let x = self.lower_expr(cur_op)?;
                if eff_lo == 0 && slice_w == ow {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    return Ok(Val::Const(slice_bit_const(
                        c,
                        eff_hi,
                        eff_lo,
                        &self.module.name,
                    )?));
                }
                let x_h = self.materialize(&x)?;
                Ok(Val::Handle(self.builder.build_splice(x_h, slice_w, eff_lo)?))
            }
            Expr::Concat { parts, width } => {
                let mut lowered = Vec::new();
                for p in parts {
                    if p.width() > 0 {
                        lowered.push(self.lower_expr(p)?);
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
                let mut handles = Vec::with_capacity(lowered.len());
                for v in &lowered {
                    handles.push(self.materialize(v)?);
                }
                Ok(Val::Handle(self.builder.build_concat(&handles)?))
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                if *count == 0 || *width == 0 {
                    return Ok(Val::Const(BitConst::zero(1)));
                }
                let x = self.lower_expr(operand)?;
                if *count == 1 {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    return Ok(Val::Const(BitConst {
                        width: *width,
                        bits: c.bits.repeat(*count as usize),
                    }));
                }
                let x_h = self.materialize(&x)?;
                Ok(Val::Handle(self.builder.build_repeat(x_h, *count)?))
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                if *width < ow {
                    return Err(DynoError::InvalidIr(format!(
                        "module '{}': ZeroExtend target width {width} is smaller than operand width {ow}",
                        self.module.name
                    )));
                }
                if ow == 0 {
                    return Ok(Val::Const(BitConst::zero(*width)));
                }
                let x = self.lower_expr(operand)?;
                if ow == *width {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    validate_bit_const(c, &self.module.name)?;
                    if c.width != ow {
                        return Err(DynoError::InvalidIr(format!(
                            "module '{}': ZeroExtend operand width mismatch ({} vs {ow})",
                            self.module.name, c.width
                        )));
                    }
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
                let x_h = self.materialize(&x)?;
                Ok(Val::Handle(self.builder.build_zext(x_h, *width)?))
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                if *width < ow {
                    return Err(DynoError::InvalidIr(format!(
                        "module '{}': SignExtend target width {width} is smaller than operand width {ow}",
                        self.module.name
                    )));
                }
                if ow == 0 {
                    return Ok(Val::Const(BitConst::zero(*width)));
                }
                let x = self.lower_expr(operand)?;
                if ow == *width {
                    return Ok(x);
                }
                if let Val::Const(c) = &x {
                    validate_bit_const(c, &self.module.name)?;
                    if c.width != ow {
                        return Err(DynoError::InvalidIr(format!(
                            "module '{}': SignExtend operand width mismatch ({} vs {ow})",
                            self.module.name, c.width
                        )));
                    }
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
                let x_h = self.materialize(&x)?;
                Ok(Val::Handle(self.builder.build_sext(x_h, *width)?))
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                let c = self.lower_expr(cond)?;
                if let Val::Const(cc) = &c {
                    validate_bit_const(cc, &self.module.name)?;
                    let taken = cc.bits.bytes().any(|b| b == b'1');
                    return self.lower_expr(if taken { then_val } else { else_val });
                }
                let t = self.lower_expr(then_val)?;
                let e = self.lower_expr(else_val)?;
                let c_h = self.materialize(&c)?;
                let t_h = self.materialize(&t)?;
                let e_h = self.materialize(&e)?;
                Ok(Val::Handle(self.builder.build_mux(c_h, t_h, e_h)?))
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => {
                if elements.is_empty() {
                    return Ok(Val::Const(BitConst::zero(*width)));
                }
                let idx_w = index.width();
                let idx = self.lower_expr(index)?;
                if let Val::Const(c) = &idx {
                    validate_bit_const(c, &self.module.name)?;
                    if let Some(elem) = c
                        .as_u128()
                        .and_then(|v| usize::try_from(v).ok())
                        .and_then(|i| elements.get(i))
                    {
                        return self.lower_expr(elem);
                    }
                    return if *default_zero {
                        Ok(Val::Const(BitConst::zero(*width)))
                    } else {
                        self.lower_expr(elements.last().unwrap())
                    };
                }
                let mut lowered_elems = Vec::with_capacity(elements.len());
                for elem in elements {
                    lowered_elems.push(self.lower_expr(elem)?);
                }
                let idx_h = self.materialize(&idx)?;
                let tree = self.emit_balanced_select_mux(idx_h, idx_w, &lowered_elems, 0)?;
                let total_slots = if idx_w >= 32 {
                    u64::MAX
                } else {
                    1u64 << idx_w
                };
                if *default_zero && (lowered_elems.len() as u64) < total_slots {
                    let len_h = self.builder.const_u64(lowered_elems.len() as u64, idx_w)?;
                    let in_range = self.builder.build_binary(FfiBinaryOp::ULt, idx_h, len_h)?;
                    let tree_h = self.materialize(&tree)?;
                    let zero_h = self.builder.const_u64(0, *width)?;
                    Ok(Val::Handle(self.builder.build_mux(in_range, tree_h, zero_h)?))
                } else {
                    Ok(tree)
                }
            }
        }
    }

    /// Lowers `Shl`, `LShr`, and `AShr` while strictly satisfying Dyno's `CheckPass` invariant
    /// that all operands of `SLL`/`SRL`/`SRA` match the output width (`lw`).
    fn lower_shift(
        &mut self,
        op: BinaryOp,
        lhs: Val,
        lw: u32,
        rhs: Val,
        rw: u32,
    ) -> Result<Val, DynoError> {
        let ffi_op = match op {
            BinaryOp::Shl => FfiBinaryOp::Shl,
            BinaryOp::LShr => FfiBinaryOp::LShr,
            BinaryOp::AShr => FfiBinaryOp::AShr,
            _ => unreachable!(),
        };

        // Constant shift amount: handle out-of-bounds cleanly and resize constant to `lw`.
        if let Val::Const(rc) = &rhs {
            let shamt = rc.as_u128().unwrap_or(u128::MAX);
            if shamt == 0 {
                return Ok(lhs);
            }
            if shamt >= lw as u128 {
                return self.emit_shift_oob_val(op, &lhs, lw);
            }
            let a_h = self.materialize(&lhs)?;
            let sh_const = BitConst::from_u128(shamt, lw);
            let sh_h = self.builder.const_from_bits(&sh_const.bits)?;
            return Ok(Val::Handle(self.builder.build_binary(ffi_op, a_h, sh_h)?));
        }

        let a_h = self.materialize(&lhs)?;
        let b_h = self.materialize(&rhs)?;

        if rw == lw {
            Ok(Val::Handle(self.builder.build_binary(ffi_op, a_h, b_h)?))
        } else if rw < lw {
            let ext_sh = self.builder.build_zext(b_h, lw)?;
            Ok(Val::Handle(
                self.builder.build_binary(ffi_op, a_h, ext_sh)?,
            ))
        } else {
            // `rw > lw`: guard against shift amounts >= `lw` before truncating `rhs` to `lw` bits.
            let lw_h = self.builder.const_u64(lw as u64, rw)?;
            let oob = self.builder.build_binary(FfiBinaryOp::UGte, b_h, lw_h)?;
            let trunc_sh = self.builder.build_splice(b_h, lw, 0)?;
            let shifted = self.builder.build_binary(ffi_op, a_h, trunc_sh)?;
            let oob_val = self.emit_shift_oob_val(op, &lhs, lw)?;
            let oob_val_h = self.materialize(&oob_val)?;
            Ok(Val::Handle(self.builder.build_mux(oob, oob_val_h, shifted)?))
        }
    }

    fn emit_shift_oob_val(&mut self, op: BinaryOp, lhs: &Val, lw: u32) -> Result<Val, DynoError> {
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
        let a_h = self.materialize(lhs)?;
        let sign = self.builder.build_splice(a_h, 1, lw - 1)?;
        let rep = self.builder.build_repeat(sign, lw)?;
        Ok(Val::Handle(rep))
    }

    fn emit_balanced_select_mux(
        &mut self,
        idx_h: ValHandle,
        idx_w: u32,
        elems: &[Val],
        base: usize,
    ) -> Result<Val, DynoError> {
        if elems.len() == 1 {
            return Ok(elems[0].clone());
        }
        let mid = elems.len() / 2;
        let pivot = base + mid;
        if idx_w < usize::BITS && pivot >= (1usize << idx_w) {
            return self.emit_balanced_select_mux(idx_h, idx_w, &elems[..mid], base);
        }
        let lo = self.emit_balanced_select_mux(idx_h, idx_w, &elems[..mid], base)?;
        let hi = self.emit_balanced_select_mux(idx_h, idx_w, &elems[mid..], pivot)?;
        let cond = if elems.len() == 2 {
            let base_h = self.builder.const_u64(base as u64, idx_w)?;
            self.builder.build_binary(FfiBinaryOp::Eq, idx_h, base_h)?
        } else {
            let pivot_h = self.builder.const_u64(pivot as u64, idx_w)?;
            self.builder
                .build_binary(FfiBinaryOp::ULt, idx_h, pivot_h)?
        };
        let lo_h = self.materialize(&lo)?;
        let hi_h = self.materialize(&hi)?;
        Ok(Val::Handle(self.builder.build_mux(cond, lo_h, hi_h)?))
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

fn slice_bit_const(
    c: &BitConst,
    hi: u32,
    lo: u32,
    module_name: &str,
) -> Result<BitConst, DynoError> {
    validate_bit_const(c, module_name)?;
    if lo > hi || hi >= c.width {
        return Err(DynoError::InvalidIr(format!(
            "module '{module_name}': slice [{hi}:{lo}] out of bounds for {}-bit BitConst",
            c.width
        )));
    }
    let slice_w = hi
        .checked_sub(lo)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| {
            DynoError::InvalidIr(format!(
                "module '{module_name}': invalid slice width [{hi}:{lo}]"
            ))
        })?;
    // `c.bits` is MSB-first: bit `c.width - 1` is at index 0, bit `0` is at index `c.width - 1`.
    let start = (c.width - 1 - hi) as usize;
    let end = (c.width - lo) as usize;
    Ok(BitConst {
        width: slice_w,
        bits: c.bits[start..end].to_string(),
    })
}

fn is_valid_dyno_src_loc_file(file: &str) -> bool {
    !file.is_empty()
        && !file
            .chars()
            .any(|c| matches!(c, ':' | '"' | '\\' | '\n' | '\r'))
}
