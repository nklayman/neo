use std::collections::HashMap;

use neo_diag::{FileId, Span};
use neo_ir::{
    BitConst, CaseItem, ClockEdge, Expr, InterfaceFieldPort, InterfacePortMeta, LValue,
    ModuleId, PortDir, SignalId, SignalKind, Stmt,
};
use neo_syntax::{
    AssignBody, BlockExpr, CasePattern, Expr as AstExpr, MatchPattern, ModuleIo, Stmt as AstStmt,
    TopLevelItem,
};

use crate::builder::ModuleBuilder;
use crate::eval::{
    emit_assign_target_to_builder, emit_assign_target_to_stmts, eval_const_bits, make_slice,
};
use crate::value::{
    AssignTarget, Builtin, CallArg, ConcreteArg, ElabClock, ElabType, HwExpr, InterfaceFieldVal,
    InterfaceInstVal, ModuleInstVal, ModulePortInfo, Scope, Val,
};
use crate::{ElaboratedIfaceMeta, ElaboratedModMeta, Elaborator, MAX_ELAB_DEPTH, MAX_EVAL_DEPTH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogicMode {
    Comb,
    Seq,
}

impl<'a> Elaborator<'a> {
    /// Elaborates (or returns cached) concrete `IrModule` for `(file_id, item_idx, args)`.
    pub(crate) fn elaborate_module(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        args: &[CallArg],
        is_top: bool,
        span: Span,
    ) -> Option<ModuleId> {
        let non_timing_args: Vec<ConcreteArg> = args.iter().filter_map(CallArg::to_concrete).collect();
        let cache_key = (file_id, item_idx, non_timing_args.clone());

        if self.active_modules.contains(&cache_key) {
            let name = match self.get_item(file_id, item_idx) {
                TopLevelItem::Module(d) => d.name.name.as_str(),
                _ => "<module>",
            };
            self.emit_error(
                "elab_recursive_module",
                span,
                format!("Recursive module instantiation cycle detected involving `{name}`."),
            );
            return None;
        }

        if let Some(&existing_id) = self.spec_cache.get(&cache_key) {
            if is_top && !self.top_modules.contains(&existing_id) {
                self.top_modules.push(existing_id);
                if let Some(m) = self.modules.iter_mut().find(|m| m.id == existing_id) {
                    m.is_top = true;
                }
            }
            return Some(existing_id);
        }

        if self.active_modules.len() >= MAX_ELAB_DEPTH {
            let name = match self.get_item(file_id, item_idx) {
                TopLevelItem::Module(d) => d.name.name.as_str(),
                _ => "<module>",
            };
            self.emit_error(
                "elab_max_depth",
                span,
                format!(
                    "Maximum module elaboration depth ({MAX_ELAB_DEPTH}) exceeded while elaborating `{name}`."
                ),
            );
            return None;
        }

        let TopLevelItem::Module(decl) = self.get_item(file_id, item_idx) else {
            self.emit_error("elab_not_a_module", span, "Expected a module declaration.");
            return None;
        };

        let source_name = decl.name.name.clone();
        let mangled_name = if non_timing_args.is_empty()
            && let Some(reserved) = self.reserved_top_names.remove(&(file_id, item_idx))
        {
            reserved
        } else if is_top {
            self.alloc_module_name(&source_name, true)
        } else if non_timing_args.is_empty() {
            self.alloc_module_name(&source_name, false)
        } else {
            let suffix: Vec<String> = non_timing_args.iter().map(ConcreteArg::mangle).collect();
            let raw = format!("{source_name}_{}", suffix.join("_"));
            self.alloc_module_name(&raw, false)
        };

        let mod_id = self.alloc_module_id();
        self.spec_cache.insert(cache_key.clone(), mod_id);
        if let Some(unit) = self.program.files.get(&file_id) {
            let (line, col) = unit.line_col(decl.span.start);
            self.module_locs.insert(
                mod_id,
                neo_ir::IrLoc {
                    file: unit.display_name.clone(),
                    line,
                    col,
                },
            );
        }
        if is_top {
            self.top_modules.push(mod_id);
        }

        self.active_modules.push(cache_key);
        let saved_eval_depth = self.eval_depth;
        self.eval_depth = 0;

        let mut builder = ModuleBuilder::new(mod_id, mangled_name, source_name, is_top);
        let mut mod_scope = self.file_scopes[&file_id].child();
        mod_scope.insert("connect", Val::builtin(Builtin::Connect));

        // Clock and timing parameters refer to this module's own generated clock ports, never
        // to the caller's signals (the caller connects them at instantiation).
        let hir_clocks = self.checked.hir.module_clocks.get(&(file_id, item_idx));
        for (param, arg) in decl.params.params.iter().zip(args.iter()) {
            self.validate_param_arg(&param.name.name, &param.ty.name, arg, span);
            let name = &param.name.name;
            let own_clock = |is_timing: bool| -> ElabClock {
                match hir_clocks.and_then(|cs| cs.iter().find(|c| &c.param == name)) {
                    Some(c) => ElabClock {
                        port: c.port.clone(),
                        param: c.canonical_param.clone(),
                    },
                    None => ElabClock {
                        port: if is_timing { format!("{name}_clk") } else { name.clone() },
                        param: name.clone(),
                    },
                }
            };
            let val = match param.ty.name.as_str() {
                "Clock" => {
                    let c = own_clock(false);
                    builder.declare_clock_port(&c.port, &c.param);
                    builder.bind_param_clock(name, &c.port);
                    Val::Clock(c)
                }
                "Timing" => {
                    let c = own_clock(true);
                    builder.declare_clock_port(&c.port, &c.param);
                    builder.bind_param_clock(name, &c.port);
                    Val::Timing(Some(c))
                }
                _ => arg.to_val(),
            };
            mod_scope.insert(name.clone(), val);
        }

        // 1. Elaborate module IO (scalar ports & flattened interfaces) in a separate stack frame.
        let mod_meta = self.elaborate_module_io(&decl.io, &mut mod_scope, &mut builder);

        // Record metadata early so sibling lookups see port signatures.
        self.module_meta.insert(mod_id, mod_meta);

        // 2. Elaborate module body statements.
        for stmt in &decl.body.stmts {
            self.lower_module_stmt(stmt, &mut mod_scope, &mut builder);
        }

        self.eval_depth = saved_eval_depth;
        self.active_modules.pop();

        let clock_ports = builder.used_clock_ports();
        if let Some(meta) = self.module_meta.get_mut(&mod_id) {
            meta.clock_ports = clock_ports;
        }
        let ir_mod = builder.finalize();
        self.modules.push(ir_mod);
        Some(mod_id)
    }

    #[inline(never)]
    fn elaborate_module_io(
        &mut self,
        ios: &[ModuleIo],
        mod_scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) -> ElaboratedModMeta {
        let mut meta_ports: Vec<(String, bool, ElabType, Option<String>)> = Vec::new();
        let mut meta_ifaces: Vec<ElaboratedIfaceMeta> = Vec::new();

        for io in ios {
            match io {
                ModuleIo::Port {
                    is_output,
                    name,
                    timing,
                    ty,
                    ..
                } => {
                    let Some(lty) =
                        self.eval_logic_type_opt(ty.as_ref(), mod_scope, Some(builder))
                    else {
                        continue;
                    };
                    let clock = self.eval_timing_clock(timing, mod_scope, Some(builder));
                    let dir = if *is_output {
                        PortDir::Output
                    } else {
                        PortDir::Input
                    };
                    let sig_id = builder.add_port(&name.name, dir, lty.to_hw_type());
                    if let Some(ref c) = clock {
                        builder.set_signal_clock(sig_id, &c.port);
                    }
                    let sig_expr = Expr::Signal {
                        id: sig_id,
                        width: lty.width(),
                    };
                    let hw = if *is_output {
                        HwExpr::assignable(sig_expr, lty.clone(), AssignTarget::whole(sig_id))
                    } else {
                        HwExpr::rvalue(sig_expr, lty.clone())
                    };
                    mod_scope.insert(name.name.clone(), Val::HwExpr(hw));
                    meta_ports.push((name.name.clone(), *is_output, lty, clock.map(|c| c.param)));
                }
                ModuleIo::Interface {
                    is_consumer,
                    name,
                    ty,
                    ..
                } => {
                    let iref = match self.eval_expr(ty, mod_scope, None, Some(builder)) {
                        Val::InterfaceRef(iref) => iref,
                        Val::Invalid => continue,
                        _ => {
                            self.emit_error(
                                "elab_type_error",
                                ty.span(),
                                "Expected a concrete interface type during elaboration.",
                            );
                            continue;
                        }
                    };
                    let mut inst_fields = Vec::with_capacity(iref.fields.len());
                    let mut ir_fields = Vec::with_capacity(iref.fields.len());
                    let mut meta_fields = Vec::with_capacity(iref.fields.len());

                    for f in &iref.fields {
                        let port_is_output = f.is_output ^ *is_consumer;
                        let dir = if port_is_output {
                            PortDir::Output
                        } else {
                            PortDir::Input
                        };
                        let flat_name = format!("{}_{}", name.name, f.name);
                        let sig_id = builder.add_port(&flat_name, dir, f.ty.to_hw_type());
                        if let Some(ref c) = f.clock {
                            builder.set_signal_clock(sig_id, &c.port);
                        }
                        inst_fields.push(InterfaceFieldVal {
                            name: f.name.clone(),
                            is_output: f.is_output,
                            ty: f.ty.clone(),
                            signal: sig_id,
                        });
                        ir_fields.push(InterfaceFieldPort {
                            field_path: f.name.clone(),
                            port_name: flat_name.clone(),
                            signal: sig_id,
                            dir,
                        });
                        meta_fields.push((
                            f.name.clone(),
                            f.is_output,
                            f.ty.clone(),
                            flat_name,
                            f.clock.as_ref().map(|c| c.param.clone()),
                        ));
                    }

                    builder.add_interface_meta(InterfacePortMeta {
                        name: name.name.clone(),
                        interface_type: iref.iface_type.clone(),
                        fields: ir_fields,
                    });
                    mod_scope.insert(
                        name.name.clone(),
                        Val::InterfaceInst(Box::new(InterfaceInstVal {
                            name: name.name.clone(),
                            is_consumer: *is_consumer,
                            is_submodule: false,
                            fields: inst_fields,
                        })),
                    );
                    meta_ifaces.push(ElaboratedIfaceMeta {
                        name: name.name.clone(),
                        is_consumer: *is_consumer,
                        fields: meta_fields,
                    });
                }
            }
        }

        ElaboratedModMeta {
            ports: meta_ports,
            interfaces: meta_ifaces,
            clock_ports: Vec::new(),
        }
    }

    fn lower_module_stmt(
        &mut self,
        stmt: &AstStmt,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        match stmt {
            AstStmt::LogicDecl {
                name,
                timing,
                ty,
                init,
                ..
            } => {
                let Some(lty) = self.eval_logic_type_opt(ty.as_ref(), scope, Some(builder)) else {
                    return;
                };
                let sig_id = builder.add_signal(&name.name, SignalKind::Wire, lty.to_hw_type());
                if let Some(c) = self.eval_timing_clock(timing, scope, Some(builder)) {
                    builder.set_signal_clock(sig_id, &c.port);
                }
                let sig_hw = HwExpr::assignable(
                    Expr::Signal {
                        id: sig_id,
                        width: lty.width(),
                    },
                    lty.clone(),
                    AssignTarget::whole(sig_id),
                );
                scope.insert(name.name.clone(), Val::HwExpr(sig_hw));
                if let Some(init_expr) = init
                    && let Some(rhs_hw) = self.eval_hw(init_expr, scope, Some(&lty), Some(builder))
                {
                    builder.push_assign(LValue::Whole { signal: sig_id }, rhs_hw.expr);
                }
            }

            AstStmt::Assign { body, .. } => match body {
                AssignBody::Expr(expr) => self.lower_assign_expr(expr, scope, builder),
                AssignBody::Block(block) => self.lower_assign_block(block, scope, builder),
            },

            AstStmt::Comb { body, .. } => {
                let mut stmts = Vec::new();
                let prev_inline = builder.begin_inline_comb();
                self.lower_logic_stmt_expr(
                    body,
                    scope,
                    LogicMode::Comb,
                    None,
                    0,
                    builder,
                    &mut stmts,
                    None,
                );
                let mut ic = builder.end_inline_comb(prev_inline);
                if !stmts.is_empty() || !ic.pending.is_empty() {
                    let mut all = ic.preamble;
                    all.append(&mut stmts);
                    all.append(&mut ic.pending);
                    builder.push_comb_block(None, all);
                }
            }

            AstStmt::Seq { clock, body, span } => {
                let clk_sig = match self.eval_expr(clock, scope, None, Some(builder)) {
                    Val::Clock(c) => builder.ensure_clock_port(&c.port),
                    Val::Invalid => return,
                    _ => {
                        self.emit_error(
                            "elab_invalid_clock",
                            clock.span(),
                            "`seq` clock does not evaluate to a `Clock`.",
                        );
                        return;
                    }
                };
                let _ = span;
                let mut seq_stmts = Vec::new();
                let mut comb_stmts = Vec::new();
                self.lower_logic_stmt_expr(
                    body,
                    scope,
                    LogicMode::Seq,
                    None,
                    0,
                    builder,
                    &mut seq_stmts,
                    Some(&mut comb_stmts),
                );
                builder.push_comb_block(None, comb_stmts);
                builder.push_seq_block(None, clk_sig, ClockEdge::Posedge, seq_stmts);
            }

            AstStmt::ModInst { name, expr, .. } => {
                if let Val::ModuleSpec(child_id, child_clocks) =
                    self.eval_expr(expr, scope, None, Some(builder))
                {
                    let inst_val = self.instantiate_child_module(
                        &name.name,
                        child_id,
                        &child_clocks,
                        expr.span(),
                        builder,
                    );
                    scope.insert(name.name.clone(), Val::ModuleInst(Box::new(inst_val)));
                }
            }

            AstStmt::Let { name, expr, .. } => {
                let val = self.eval_expr(expr, scope, None, Some(builder));
                scope.insert(name.name.clone(), val);
            }

            AstStmt::ExprStmt { expr, .. } => {
                self.eval_expr(expr, scope, None, Some(builder));
            }
        }
    }

    /// Evaluates a timing annotation and returns the clock it runs on, if any.
    pub(crate) fn eval_timing_clock(
        &mut self,
        timing: &neo_syntax::TimingExpr,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<ElabClock> {
        let neo_syntax::TimingExpr::SingleCycle { expr, .. } = timing else {
            return None;
        };
        match self.eval_expr(expr, scope, None, builder) {
            Val::Timing(Some(clock)) => Some(clock),
            _ => None,
        }
    }

    fn instantiate_child_module(
        &mut self,
        inst_name: &str,
        child_id: ModuleId,
        child_clocks: &HashMap<String, ElabClock>,
        span: Span,
        builder: &mut ModuleBuilder,
    ) -> ModuleInstVal {
        let mut connections: Vec<(String, SignalId)> = Vec::new();
        let mut ports = HashMap::new();
        let mut interfaces = HashMap::new();

        // Connect each clock port the child uses to the caller's clock for that parameter.
        let child_clock_ports = self.module_meta[&child_id].clock_ports.clone();
        for (port, param) in &child_clock_ports {
            match child_clocks.get(param) {
                Some(clk) => {
                    let sig = builder.ensure_clock_port(&clk.port);
                    connections.push((port.clone(), sig));
                }
                None => self.emit_error(
                    "elab_invalid_clock",
                    span,
                    format!("No clock is bound to parameter `{param}` of instance `{inst_name}`."),
                ),
            }
        }
        let meta = &self.module_meta[&child_id];

        for (pname, is_output, ty, clk_param) in &meta.ports {
            let wire_name = format!("{inst_name}_{pname}");
            let wire_id = builder.add_signal(&wire_name, SignalKind::Wire, ty.to_hw_type());
            if let Some(param) = clk_param
                && let Some(clk) = child_clocks.get(param)
            {
                builder.set_signal_clock(wire_id, &clk.port);
            }
            connections.push((pname.clone(), wire_id));
            ports.insert(
                pname.clone(),
                ModulePortInfo {
                    is_output: *is_output,
                    ty: ty.clone(),
                    signal: wire_id,
                },
            );
        }

        for iface in &meta.interfaces {
            let mut fields = Vec::with_capacity(iface.fields.len());
            for (fname, f_is_output, fty, flat_port_name, clk_param) in &iface.fields {
                let wire_name = format!("{inst_name}_{flat_port_name}");
                let wire_id = builder.add_signal(&wire_name, SignalKind::Wire, fty.to_hw_type());
                if let Some(param) = clk_param
                    && let Some(clk) = child_clocks.get(param)
                {
                    builder.set_signal_clock(wire_id, &clk.port);
                }
                connections.push((flat_port_name.clone(), wire_id));
                fields.push(InterfaceFieldVal {
                    name: fname.clone(),
                    is_output: *f_is_output,
                    ty: fty.clone(),
                    signal: wire_id,
                });
            }
            interfaces.insert(
                iface.name.clone(),
                InterfaceInstVal {
                    name: format!("{inst_name}.{}", iface.name),
                    is_consumer: iface.is_consumer,
                    is_submodule: true,
                    fields,
                },
            );
        }

        builder.add_instance(inst_name, child_id, connections);
        ModuleInstVal {
            inst_name: inst_name.to_string(),
            ports,
            interfaces,
        }
    }

    fn lower_assign_expr(&mut self, expr: &AstExpr, scope: &Scope, builder: &mut ModuleBuilder) {
        let AstExpr::Assign { lhs, rhs, .. } = expr else {
            return;
        };
        let Some(lhs_hw) = self.eval_hw(lhs, scope, None, Some(builder)) else {
            return;
        };
        let Some(target) = lhs_hw.lvalue else {
            self.emit_error(
                "elab_unassignable_lhs",
                lhs.span(),
                "Left-hand side of assignment cannot be lowered to a hardware target.",
            );
            return;
        };
        let Some(rhs_hw) = self.eval_hw(rhs, scope, Some(&lhs_hw.ty), Some(builder)) else {
            return;
        };
        emit_assign_target_to_builder(builder, &target, rhs_hw.expr);
    }

    fn lower_assign_block(
        &mut self,
        block: &BlockExpr,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        let mut child = scope.child();
        for stmt in &block.stmts {
            match stmt {
                AstStmt::ExprStmt { expr, .. } => self.lower_assign_expr(expr, &child, builder),
                AstStmt::Let { name, expr, .. } => {
                    let v = self.eval_expr(expr, &child, None, Some(builder));
                    child.insert(name.name.clone(), v);
                }
                AstStmt::LogicDecl {
                    name,
                    timing,
                    ty,
                    init,
                    ..
                } => {
                    if let Some(lty) = self.eval_logic_type_opt(ty.as_ref(), &child, Some(builder))
                    {
                        let sig_id =
                            builder.add_signal(&name.name, SignalKind::Wire, lty.to_hw_type());
                        if let Some(c) = self.eval_timing_clock(timing, &child, Some(builder)) {
                            builder.set_signal_clock(sig_id, &c.port);
                        }
                        let sig_hw = HwExpr::assignable(
                            Expr::Signal {
                                id: sig_id,
                                width: lty.width(),
                            },
                            lty.clone(),
                            AssignTarget::whole(sig_id),
                        );
                        child.insert(name.name.clone(), Val::HwExpr(sig_hw));
                        if let Some(init_expr) = init
                            && let Some(rhs_hw) =
                                self.eval_hw(init_expr, &child, Some(&lty), Some(builder))
                        {
                            builder.push_assign(LValue::Whole { signal: sig_id }, rhs_hw.expr);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(ref tail) = block.tail {
            self.lower_assign_expr(tail, &child, builder);
        }
    }

    /// Lowers an expression inside a `comb` or `seq` block (either in statement position when
    /// `ret` is `None`, or assigning its value into `ret` when `ret` is `Some`).
    ///
    /// When lowering inside `seq`, `seq_comb` collects parallel combinational statements for
    /// writes targeting `seq`-local combinational wires, preserving enclosing `if`/`case`/`match`
    /// conditions instead of flattening them to unconditional module-level assigns.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lower_logic_stmt_expr(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<(&AssignTarget, &ElabType)>,
        branch_depth: usize,
        builder: &mut ModuleBuilder,
        out_stmts: &mut Vec<Stmt>,
        seq_comb: Option<&mut Vec<Stmt>>,
    ) {
        if self.eval_depth >= MAX_EVAL_DEPTH {
            self.emit_error(
                "elab_max_depth",
                expr.span(),
                format!("Maximum elaboration statement depth ({MAX_EVAL_DEPTH}) exceeded."),
            );
            return;
        }
        self.eval_depth += 1;
        self.lower_logic_stmt_expr_inner(
            expr,
            scope,
            mode,
            ret,
            branch_depth,
            builder,
            out_stmts,
            seq_comb,
        );
        self.eval_depth -= 1;
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_logic_stmt_expr_inner(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<(&AssignTarget, &ElabType)>,
        branch_depth: usize,
        builder: &mut ModuleBuilder,
        out_stmts: &mut Vec<Stmt>,
        mut seq_comb: Option<&mut Vec<Stmt>>,
    ) {
        match expr {
            AstExpr::Error(_) => {}

            AstExpr::Paren { expr, .. } => self.lower_logic_stmt_expr(
                expr,
                scope,
                mode,
                ret,
                branch_depth,
                builder,
                out_stmts,
                seq_comb,
            ),

            AstExpr::Assign { lhs, rhs, .. } => {
                let Some(lhs_hw) = self.eval_hw(lhs, scope, None, Some(builder)) else {
                    return;
                };
                let Some(target) = lhs_hw.lvalue else {
                    self.emit_error(
                        "elab_unassignable_lhs",
                        lhs.span(),
                        "Left-hand side of assignment cannot be lowered to a hardware target.",
                    );
                    return;
                };
                // Q9: if we are in `seq` and writing a `seq`-local wire, route into the parallel
                // combinational statement stream so enclosing `if`/`case`/`match` guards are kept!
                if mode == LogicMode::Seq
                    && target.signal_ids().iter().all(|id| builder.is_seq_local(*id))
                {
                    if let Some(comb_out) = seq_comb {
                        self.lower_logic_stmt_expr(
                            rhs,
                            scope,
                            LogicMode::Comb,
                            Some((&target, &lhs_hw.ty)),
                            0,
                            builder,
                            comb_out,
                            None,
                        );
                    }
                    return;
                }
                self.lower_logic_stmt_expr(
                    rhs,
                    scope,
                    mode,
                    Some((&target, &lhs_hw.ty)),
                    branch_depth,
                    builder,
                    out_stmts,
                    seq_comb,
                );
            }

            AstExpr::Block(block) => {
                let mut child = scope.child();
                for stmt in &block.stmts {
                    match stmt {
                        AstStmt::Let { name, expr, .. } => {
                            let v = self.eval_expr(expr, &child, None, Some(builder));
                            if mode == LogicMode::Comb {
                                builder.drain_inline_comb(out_stmts);
                            }
                            child.insert(name.name.clone(), v);
                        }
                        AstStmt::LogicDecl {
                            name,
                            timing,
                            ty,
                            init,
                            ..
                        } => {
                            let Some(lty) =
                                self.eval_logic_type_opt(ty.as_ref(), &child, Some(builder))
                            else {
                                continue;
                            };
                            let sig_id =
                                builder.add_signal(&name.name, SignalKind::Wire, lty.to_hw_type());
                            if let Some(c) = self.eval_timing_clock(timing, &child, Some(builder)) {
                                builder.set_signal_clock(sig_id, &c.port);
                            }
                            if mode == LogicMode::Seq {
                                builder.mark_seq_local(sig_id);
                            }
                            let target = AssignTarget::whole(sig_id);
                            let sig_hw = HwExpr::assignable(
                                Expr::Signal {
                                    id: sig_id,
                                    width: lty.width(),
                                },
                                lty.clone(),
                                target.clone(),
                            );
                            child.insert(name.name.clone(), Val::HwExpr(sig_hw));

                            if mode == LogicMode::Comb
                                && branch_depth > 0
                                && builder.has_inline_comb()
                            {
                                // Pre-initialize branch-local wires to zero in the enclosing
                                // `comb` block preamble so conditional branches stay in-place
                                // without inferring latches or separate `always_comb` blocks.
                                builder.add_inline_comb_default_zero(sig_id, lty.width());
                            }

                            if let Some(init_expr) = init {
                                if mode == LogicMode::Seq {
                                    // Emit into the parallel combinational block so later
                                    // conditional writes to `sig_id` share a single driver.
                                    if let Some(comb_out) = seq_comb.as_deref_mut() {
                                        self.lower_logic_stmt_expr(
                                            init_expr,
                                            &child,
                                            LogicMode::Comb,
                                            Some((&target, &lty)),
                                            0,
                                            builder,
                                            comb_out,
                                            None,
                                        );
                                    }
                                } else if branch_depth > 0 && !builder.has_inline_comb() {
                                    // Fallback when outside an inline comb context.
                                    let mut init_stmts = Vec::new();
                                    self.lower_logic_stmt_expr(
                                        init_expr,
                                        &child,
                                        LogicMode::Comb,
                                        Some((&target, &lty)),
                                        0,
                                        builder,
                                        &mut init_stmts,
                                        None,
                                    );
                                    if init_stmts.len() == 1
                                        && let Stmt::Assign { lhs, rhs } = &init_stmts[0]
                                        && lhs.signal() == sig_id
                                    {
                                        builder.push_assign(lhs.clone(), rhs.clone());
                                    } else {
                                        builder.push_comb_block(None, init_stmts);
                                    }
                                } else {
                                    self.lower_logic_stmt_expr(
                                        init_expr,
                                        &child,
                                        LogicMode::Comb,
                                        Some((&target, &lty)),
                                        branch_depth,
                                        builder,
                                        out_stmts,
                                        None,
                                    );
                                }
                            }
                        }
                        AstStmt::ExprStmt { expr, .. } => {
                            self.lower_logic_stmt_expr(
                                expr,
                                &child,
                                mode,
                                None,
                                branch_depth,
                                builder,
                                out_stmts,
                                seq_comb.as_deref_mut(),
                            );
                        }
                        _ => {}
                    }
                }
                if let Some(ref tail) = block.tail {
                    self.lower_logic_stmt_expr(
                        tail,
                        &child,
                        mode,
                        ret,
                        branch_depth,
                        builder,
                        out_stmts,
                        seq_comb,
                    );
                }
            }

            AstExpr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                let one_bit = ElabType::Bits(1);
                let cond_val = self.eval_expr(cond, scope, Some(&one_bit), Some(builder));
                if mode == LogicMode::Comb {
                    builder.drain_inline_comb(out_stmts);
                }
                match cond_val {
                    Val::Bool(true) => {
                        self.lower_logic_stmt_expr(
                            then_branch,
                            scope,
                            mode,
                            ret,
                            branch_depth,
                            builder,
                            out_stmts,
                            seq_comb,
                        );
                    }
                    Val::Bool(false) => {
                        if let Some(eb) = else_branch {
                            self.lower_logic_stmt_expr(
                                eb,
                                scope,
                                mode,
                                ret,
                                branch_depth,
                                builder,
                                out_stmts,
                                seq_comb,
                            );
                        }
                    }
                    Val::HwExpr(cond_hw) => {
                        let track_comb = seq_comb.is_some();
                        let mut then_stmts = Vec::new();
                        let mut then_comb = Vec::new();
                        self.lower_logic_stmt_expr(
                            then_branch,
                            scope,
                            mode,
                            ret,
                            branch_depth + 1,
                            builder,
                            &mut then_stmts,
                            track_comb.then_some(&mut then_comb),
                        );
                        let mut else_stmts = Vec::new();
                        let mut else_comb = Vec::new();
                        if let Some(eb) = else_branch {
                            self.lower_logic_stmt_expr(
                                eb,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut else_stmts,
                                track_comb.then_some(&mut else_comb),
                            );
                        }
                        if !then_stmts.is_empty() || !else_stmts.is_empty() {
                            out_stmts.push(Stmt::If {
                                cond: cond_hw.expr.clone(),
                                then_stmts,
                                else_stmts,
                            });
                        }
                        if let Some(comb_out) = seq_comb
                            && (!then_comb.is_empty() || !else_comb.is_empty())
                        {
                            comb_out.push(Stmt::If {
                                cond: cond_hw.expr,
                                then_stmts: then_comb,
                                else_stmts: else_comb,
                            });
                        }
                    }
                    _ => {}
                }
            }

            AstExpr::Case {
                scrutinee,
                arms,
                ..
            } => {
                let Some(scr_hw) = self.eval_hw(scrutinee, scope, None, Some(builder)) else {
                    return;
                };
                if mode == LogicMode::Comb {
                    builder.drain_inline_comb(out_stmts);
                }
                let scr_w = scr_hw.ty.width();
                if scr_w == 0 {
                    // Never emit a 0-width Stmt::Case; lower first arm directly.
                    if let Some(first) = arms.first() {
                        self.lower_logic_stmt_expr(
                            &first.body,
                            scope,
                            mode,
                            ret,
                            branch_depth,
                            builder,
                            out_stmts,
                            seq_comb,
                        );
                    }
                    return;
                }

                let track_comb = seq_comb.is_some();
                let mut items = Vec::new();
                let mut default = Vec::new();
                let mut comb_items = Vec::new();
                let mut comb_default = Vec::new();
                for arm in arms {
                    match &arm.pattern {
                        CasePattern::Wildcard(_) => {
                            self.lower_logic_stmt_expr(
                                &arm.body,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut default,
                                track_comb.then_some(&mut comb_default),
                            );
                            // Arms after a wildcard are shadowed and must not take priority over `default`.
                            break;
                        }
                        CasePattern::Expr(pat_expr) => {
                            let Some(pat_hw) =
                                self.eval_hw(pat_expr, scope, Some(&scr_hw.ty), Some(builder))
                            else {
                                continue;
                            };
                            let Some(pat_bits) = eval_const_bits(&pat_hw.expr) else {
                                self.emit_error(
                                    "elab_non_const_pattern",
                                    pat_expr.span(),
                                    "`case` pattern must evaluate to a compile-time bit constant.",
                                );
                                continue;
                            };
                            let mut arm_stmts = Vec::new();
                            let mut arm_comb_stmts = Vec::new();
                            self.lower_logic_stmt_expr(
                                &arm.body,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut arm_stmts,
                                track_comb.then_some(&mut arm_comb_stmts),
                            );
                            items.push(CaseItem {
                                patterns: vec![pat_bits.clone()],
                                stmts: arm_stmts,
                            });
                            if track_comb {
                                comb_items.push(CaseItem {
                                    patterns: vec![pat_bits],
                                    stmts: arm_comb_stmts,
                                });
                            }
                        }
                    }
                }
                let has_main = !default.is_empty() || items.iter().any(|it| !it.stmts.is_empty());
                if has_main {
                    out_stmts.push(Stmt::Case {
                        scrutinee: scr_hw.expr.clone(),
                        unique: false,
                        items,
                        default,
                    });
                }
                if let Some(comb_out) = seq_comb {
                    let has_comb = !comb_default.is_empty()
                        || comb_items.iter().any(|it| !it.stmts.is_empty());
                    if has_comb {
                        comb_out.push(Stmt::Case {
                            scrutinee: scr_hw.expr,
                            unique: false,
                            items: comb_items,
                            default: comb_default,
                        });
                    }
                }
            }

            AstExpr::Match {
                scrutinee,
                arms,
                ..
            } => {
                let Some(scr_hw) = self.eval_hw(scrutinee, scope, None, Some(builder)) else {
                    return;
                };
                if mode == LogicMode::Comb {
                    builder.drain_inline_comb(out_stmts);
                }
                let ElabType::Union {
                    tag_width,
                    ref variants,
                    ..
                } = scr_hw.ty
                else {
                    return;
                };

                if tag_width == 0 {
                    // 1-variant union: emit the single matching arm directly without 0-width `case`!
                    let chosen = variants
                        .first()
                        .and_then(|(vname, _, _)| {
                            arms.iter().find(|a| {
                                matches!(&a.pattern, MatchPattern::Variant { name, .. } if &name.name == vname)
                            })
                        })
                        .or_else(|| {
                            arms.iter()
                                .find(|a| matches!(&a.pattern, MatchPattern::Wildcard(_)))
                        })
                        .or_else(|| arms.first());
                    if let Some(arm) = chosen {
                        let arm_scope = self.bind_match_arm_scope(&arm.pattern, &scr_hw, scope);
                        self.lower_logic_stmt_expr(
                            &arm.body,
                            &arm_scope,
                            mode,
                            ret,
                            branch_depth,
                            builder,
                            out_stmts,
                            seq_comb,
                        );
                    }
                    return;
                }

                let track_comb = seq_comb.is_some();
                let tag_expr = make_slice(scr_hw.expr.clone(), tag_width - 1, 0);
                let mut items = Vec::new();
                let mut default = Vec::new();
                let mut comb_items = Vec::new();
                let mut comb_default = Vec::new();
                for arm in arms {
                    match &arm.pattern {
                        MatchPattern::Wildcard(_) => {
                            self.lower_logic_stmt_expr(
                                &arm.body,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut default,
                                track_comb.then_some(&mut comb_default),
                            );
                            // Arms after a wildcard are shadowed and must not take priority over `default`.
                            break;
                        }
                        MatchPattern::Variant { name, .. } => {
                            let Some((_, tag, _)) =
                                variants.iter().find(|(n, _, _)| n == &name.name)
                            else {
                                continue;
                            };
                            let arm_scope =
                                self.bind_match_arm_scope(&arm.pattern, &scr_hw, scope);
                            let mut arm_stmts = Vec::new();
                            let mut arm_comb_stmts = Vec::new();
                            self.lower_logic_stmt_expr(
                                &arm.body,
                                &arm_scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut arm_stmts,
                                track_comb.then_some(&mut arm_comb_stmts),
                            );
                            let tag_pat = BitConst::from_u64(*tag, tag_width);
                            items.push(CaseItem {
                                patterns: vec![tag_pat.clone()],
                                stmts: arm_stmts,
                            });
                            if track_comb {
                                comb_items.push(CaseItem {
                                    patterns: vec![tag_pat],
                                    stmts: arm_comb_stmts,
                                });
                            }
                        }
                    }
                }
                let has_main = !default.is_empty() || items.iter().any(|it| !it.stmts.is_empty());
                if has_main {
                    out_stmts.push(Stmt::Case {
                        scrutinee: tag_expr.clone(),
                        unique: false,
                        items,
                        default,
                    });
                }
                if let Some(comb_out) = seq_comb {
                    let has_comb = !comb_default.is_empty()
                        || comb_items.iter().any(|it| !it.stmts.is_empty());
                    if has_comb {
                        comb_out.push(Stmt::Case {
                            scrutinee: tag_expr,
                            unique: false,
                            items: comb_items,
                            default: comb_default,
                        });
                    }
                }
            }

            AstExpr::LogicCall { callee, args, .. } => {
                let Val::LogicFn(lfn) = self.eval_expr(callee, scope, None, Some(builder)) else {
                    return;
                };
                let mut call_scope = lfn.captured_scope.child();
                for (arg_expr, (pname, pty)) in args.iter().zip(lfn.inputs.iter()) {
                    let Some(arg_hw) = self.eval_hw(arg_expr, scope, Some(pty), Some(builder))
                    else {
                        return;
                    };
                    call_scope.insert(
                        pname.clone(),
                        Val::HwExpr(HwExpr::rvalue(arg_hw.expr, pty.clone())),
                    );
                }
                if mode == LogicMode::Comb {
                    builder.drain_inline_comb(out_stmts);
                }
                self.lower_logic_stmt_expr(
                    &lfn.body,
                    &call_scope,
                    mode,
                    ret,
                    branch_depth,
                    builder,
                    out_stmts,
                    seq_comb,
                );
            }

            _ => {
                let Some((target, expected_ty)) = ret else {
                    return;
                };
                if let Some(rhs_hw) = self.eval_hw(expr, scope, Some(expected_ty), Some(builder)) {
                    if mode == LogicMode::Comb {
                        builder.drain_inline_comb(out_stmts);
                    }
                    emit_assign_target_to_stmts(builder, target, rhs_hw.expr, out_stmts);
                }
            }
        }
    }
}
