use std::collections::HashMap;

use neo_diag::{FileId, Span};
use neo_ir::{
    BitConst, CaseItem, ClockEdge, Expr, HwType, InterfaceFieldPort, InterfacePortMeta, IrAssign,
    IrResetKind, IrTiming, IrTimingBinding, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt,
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
    AssignTarget, Builtin, CallArg, ConcreteArg, ElabClock, ElabTiming, ElabType, HwExpr,
    InterfaceFieldVal, InterfaceInstVal, ModuleInstVal, ModulePortInfo, Scope, Val,
};
use crate::{
    ClockMode, ClockOutputKind, ElaboratedClockOutput, ElaboratedIfaceMeta, ElaboratedModMeta,
    Elaborator, MAX_ELAB_DEPTH, MAX_EVAL_DEPTH,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogicMode {
    Comb,
    Seq,
}

/// A module whose elaboration `Elaborator::begin_module` has started: it is on
/// `active_modules` and `eval_depth` is reset, until `elaborate_module` finishes it.
struct ModuleStart<'a> {
    decl: &'a neo_syntax::ModuleDecl,
    mod_id: ModuleId,
    scope: Scope,
    builder: Box<ModuleBuilder>,
    saved_eval_depth: usize,
}

impl<'a> Elaborator<'a> {
    pub(crate) fn span_to_loc(&self, span: Span) -> Option<neo_ir::IrLoc> {
        let unit = self.program.files.get(&span.file)?;
        let (line, col) = unit.line_col(span.start);
        Some(neo_ir::IrLoc {
            file: unit.display_name.clone(),
            line,
            col,
        })
    }

    /// Elaborates (or returns cached) concrete `IrModule` for `(file_id, item_idx, args)`.
    ///
    /// This frame is on the stack once per level of module nesting (it recurses through
    /// `lower_module_stmt`), so everything but the body walk lives in `#[inline(never)]` helpers.
    pub(crate) fn elaborate_module(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        args: &[CallArg],
        is_top: bool,
        span: Span,
    ) -> Option<ModuleId> {
        let ModuleStart {
            decl,
            mod_id,
            mut scope,
            mut builder,
            saved_eval_depth,
        } = match self.begin_module(file_id, item_idx, args, is_top, span) {
            Ok(start) => start,
            Err(done) => return done,
        };

        // 2. Elaborate module body statements.
        if let Some((kind, args)) = decl.implementation() {
            self.lower_implementation(kind, args, &scope, &mut builder);
        } else {
            for stmt in &decl.body.stmts {
                self.lower_module_stmt(stmt, &mut scope, &mut builder);
            }
        }

        self.eval_depth = saved_eval_depth;
        self.active_modules.pop();

        self.finish_module(mod_id, builder);
        Some(mod_id)
    }

    /// Everything in `elaborate_module` before the body: the specialization key, cache and
    /// recursion checks, naming, and binding the parameters and IO. `Err` is a final result
    /// (cached, or an error); `Ok` means the module is now active and its body is to be lowered.
    #[inline(never)]
    fn begin_module(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        args: &[CallArg],
        is_top: bool,
        span: Span,
    ) -> Result<ModuleStart<'a>, Option<ModuleId>> {
        let TopLevelItem::Module(decl) = self.get_item(file_id, item_idx) else {
            self.emit_error("elab_not_a_module", span, "Expected a module declaration.");
            return Err(None);
        };
        let non_timing_args: Vec<ConcreteArg> = args.iter().filter_map(CallArg::to_concrete).collect();
        let may_depend_on_reset = if let Some(&cached) = self.reset_dep_cache.get(&(file_id, item_idx)) {
            cached
        } else {
            let v = module_may_depend_on_reset(decl);
            self.reset_dep_cache.insert((file_id, item_idx), v);
            v
        };
        let (arg_resets, reset_kinds) = if is_top || may_depend_on_reset {
            arg_resets(args, is_top)
        } else {
            (vec![None; args.len()], vec![None; args.len()])
        };
        let arg_gated: Vec<bool> = args.iter().map(arg_is_gated).collect();
        let cache_key = (
            file_id,
            item_idx,
            non_timing_args.clone(),
            arg_resets.clone(),
            arg_gated.clone(),
        );

        if self.active_modules.contains(&cache_key) {
            let name = decl.name.name.as_str();
            self.emit_error(
                "elab_recursive_module",
                span,
                format!("Recursive module instantiation cycle detected involving `{name}`."),
            );
            return Err(None);
        }

        if let Some(&existing_id) = self.spec_cache.get(&cache_key) {
            if is_top && !self.top_modules.contains(&existing_id) {
                self.top_modules.push(existing_id);
                if let Some(m) = self.modules.iter_mut().find(|m| m.id == existing_id) {
                    m.is_top = true;
                }
            }
            return Err(Some(existing_id));
        }

        if self.active_modules.len() >= MAX_ELAB_DEPTH {
            let name = decl.name.name.as_str();
            self.emit_error(
                "elab_max_depth",
                span,
                format!(
                    "Maximum module elaboration depth ({MAX_ELAB_DEPTH}) exceeded while elaborating `{name}`."
                ),
            );
            return Err(None);
        }

        let source_name = decl.name.name.clone();
        let mangled_name = if let Some(reserved) = self.reserved_top_names.remove(&cache_key) {
            reserved
        } else if is_top {
            self.alloc_module_name(&source_name, true)
        } else {
            let raw = spec_name(
                &source_name,
                decl,
                &non_timing_args,
                &reset_kinds,
                &arg_gated,
            );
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
        let spec_parts: Vec<String> = decl
            .params
            .params
            .iter()
            .zip(args.iter())
            .filter_map(|(param, arg)| {
                let formatted = match arg {
                    CallArg::UInt(n) => Some(n.to_string()),
                    CallArg::Bool(b) => Some(b.to_string()),
                    CallArg::LogicType(ty) => Some(ty.to_hw_type().short_name()),
                    CallArg::Timing(_) | CallArg::Clock(_) => None,
                }?;
                Some(format!("{}={formatted}", param.name.name))
            })
            .collect();
        if !spec_parts.is_empty() {
            builder.set_spec_summary(spec_parts.join(", "));
        }
        let mut mod_scope = self.file_scopes[&file_id].child();
        mod_scope.insert("connect", Val::builtin(Builtin::Connect));

        self.bind_module_params(
            file_id,
            item_idx,
            decl,
            args,
            &arg_resets,
            &arg_gated,
            span,
            &mut mod_scope,
            &mut builder,
        );

        // 1. Elaborate module IO (scalar ports, clock outputs & flattened interfaces).
        let is_external = matches!(decl.implementation(), Some(("external", _)));
        let mod_meta =
            self.elaborate_module_io(&decl.io, is_top, is_external, &mut mod_scope, &mut builder);

        // Record metadata early so sibling lookups see port signatures.
        self.module_meta.insert(mod_id, mod_meta);

        Ok(ModuleStart {
            decl,
            mod_id,
            scope: mod_scope,
            builder,
            saved_eval_depth,
        })
    }

    #[inline(never)]
    pub(crate) fn finish_module(&mut self, mod_id: ModuleId, builder: Box<ModuleBuilder>) {
        let finalized = builder.finalize();
        if let Some(meta) = self.module_meta.get_mut(&mod_id) {
            meta.clock_ports = finalized.clock_ports;
            meta.reset_ports = finalized.reset_ports;
            meta.enable_ports = finalized.enable_ports;
            meta.param_triggers = finalized.param_triggers;
        }
        self.module_timing.insert(mod_id, finalized.timing);
        let dbg = finalized.debug;
        if dbg.spec_summary.is_some()
            || !dbg.synthetic_signals.is_empty()
            || !dbg.signal_locs.is_empty()
            || !dbg.signal_notes.is_empty()
            || !dbg.instance_locs.is_empty()
            || !dbg.assign_locs.is_empty()
            || !dbg.comb_locs.is_empty()
            || !dbg.seq_locs.is_empty()
            || !dbg.masked_case_patterns.is_empty()
        {
            self.module_debug.insert(mod_id, dbg);
        }
        self.modules.push(finalized.module);
    }

    #[inline(never)]
    fn elaborate_module_io(
        &mut self,
        ios: &[ModuleIo],
        is_top: bool,
        is_external: bool,
        mod_scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) -> ElaboratedModMeta {
        let mut meta_ports: Vec<(String, bool, ElabType, Option<String>)> = Vec::new();
        let mut meta_ifaces: Vec<ElaboratedIfaceMeta> = Vec::new();
        let mut meta_clock_outputs: Vec<ElaboratedClockOutput> = Vec::new();

        for io in ios {
            match io {
                ModuleIo::Let { name, expr, .. } => {
                    let val = self.eval_expr(expr, mod_scope, None, Some(builder));
                    mod_scope.insert(name.name.clone(), val);
                }
                ModuleIo::ClockOutput {
                    name,
                    ty_args,
                    expr,
                    span,
                } => {
                    if is_external {
                        let out_sig =
                            builder.add_port(&name.name, PortDir::Output, HwType::Clock);
                        if let Some(loc) = self.span_to_loc(*span) {
                            builder.set_signal_loc(out_sig, loc);
                        }
                        let mut fam_clk: Option<ElabClock> = None;
                        let mut div_k: u64 = 1;
                        for arg in ty_args {
                            if let AstExpr::NamedArg {
                                name: arg_name,
                                value,
                                ..
                            } = arg
                            {
                                match arg_name.name.as_str() {
                                    "family" => {
                                        if let Val::Clock(c) =
                                            self.eval_expr(value, mod_scope, None, Some(builder))
                                        {
                                            fam_clk = Some(c);
                                        }
                                    }
                                    "divide" => {
                                        if let Some(k) =
                                            self.eval_uint(value, mod_scope, Some(builder))
                                            && let Ok(ku) = u64::try_from(k)
                                        {
                                            div_k = ku.max(1);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let scale = if fam_clk.is_some() { div_k } else { 1 };
                        builder.register_local_clock(&name.name, out_sig, scale);
                        mod_scope.insert(
                            name.name.clone(),
                            Val::Clock(ElabClock {
                                port: name.name.clone(),
                                param: name.name.clone(),
                                reset: fam_clk.as_ref().and_then(|c| c.reset),
                                gated: false,
                                gate: None,
                                divide: (1, 0),
                                cycle_scale: scale,
                                reset_signal: None,
                            }),
                        );
                        let family_source = fam_clk.map(|c| {
                            let src_param = builder
                                .param_for_clock_port(&c.port)
                                .unwrap_or(&c.param)
                                .to_string();
                            (src_param, scale)
                        });
                        meta_clock_outputs.push(ElaboratedClockOutput {
                            name: name.name.clone(),
                            kind: ClockOutputKind::ClockPort {
                                port_name: name.name.clone(),
                                rst_port: None,
                                family_source,
                                stretch_sync_reset: true,
                                reset: None,
                                scale,
                            },
                        });
                        continue;
                    }

                    let Some(def_expr) = expr else {
                        self.emit_error(
                            "elab_invalid_clock",
                            *span,
                            format!("Clock output `{}` requires a `= <clock>` definition.", name.name),
                        );
                        continue;
                    };
                    let raw_clk = match self.eval_expr(def_expr, mod_scope, None, Some(builder)) {
                        Val::Clock(c) => c,
                        Val::Invalid => continue,
                        _ => {
                            self.emit_error(
                                "elab_invalid_clock",
                                def_expr.span(),
                                format!("Clock output `{}` did not evaluate to a `Clock`.", name.name),
                            );
                            continue;
                        }
                    };

                    if self.options.clock_mode == ClockMode::Enable
                        && !is_top
                        && !builder.is_local_clock(&raw_clk.port)
                    {
                        let en_sig = builder.clock_enable(&raw_clk);
                        let en_port = en_sig.map(|en| {
                            let en_name = builder.alloc_unique_name(&format!("{}_en", name.name));
                            let en_out = builder.add_port(
                                &en_name,
                                PortDir::Output,
                                HwType::Bits { width: 1 },
                            );
                            if let Some(loc) = self.span_to_loc(*span) {
                                builder.set_signal_loc(en_out, loc);
                            }
                            builder.set_signal_timing(
                                en_out,
                                IrTiming::Dynamic {
                                    clock: raw_clk.port.clone(),
                                },
                            );
                            builder.push_assign_raw(IrAssign {
                                lhs: LValue::Whole { signal: en_out },
                                rhs: Expr::Signal { id: en, width: 1 },
                            });
                            en_name
                        });
                        let rst_port = raw_clk.reset_signal.map(|rst_sig| {
                            let rst_name = builder.alloc_unique_name(&format!("{}_rst", name.name));
                            let rst_out = builder.add_port(
                                &rst_name,
                                PortDir::Output,
                                HwType::Bits { width: 1 },
                            );
                            if let Some(loc) = self.span_to_loc(*span) {
                                builder.set_signal_loc(rst_out, loc);
                            }
                            builder.push_assign_raw(IrAssign {
                                lhs: LValue::Whole { signal: rst_out },
                                rhs: Expr::Signal {
                                    id: rst_sig,
                                    width: 1,
                                },
                            });
                            rst_name
                        });
                        let src_param = builder
                            .param_for_clock_port(&raw_clk.port)
                            .unwrap_or(&raw_clk.param)
                            .to_string();
                        mod_scope.insert(
                            name.name.clone(),
                            Val::Clock(ElabClock {
                                port: raw_clk.port.clone(),
                                param: name.name.clone(),
                                reset: raw_clk.reset,
                                gated: en_sig.is_some(),
                                gate: en_sig,
                                divide: (1, 0),
                                cycle_scale: raw_clk.cycle_scale,
                                reset_signal: raw_clk.reset_signal,
                            }),
                        );
                        meta_clock_outputs.push(ElaboratedClockOutput {
                            name: name.name.clone(),
                            kind: ClockOutputKind::EnablePassThrough {
                                src_param,
                                en_port,
                                rst_port,
                                scale: raw_clk.cycle_scale,
                                reset: raw_clk.reset,
                            },
                        });
                    } else {
                        let out_sig =
                            builder.add_port(&name.name, PortDir::Output, HwType::Clock);
                        if let Some(loc) = self.span_to_loc(*span) {
                            builder.set_signal_loc(out_sig, loc);
                        }
                        let clock_wire = self.materialize_clock_force(&raw_clk, builder);
                        let src_sig = builder.ensure_clock_port(&clock_wire.port);
                        builder.push_assign_raw(IrAssign {
                            lhs: LValue::Whole { signal: out_sig },
                            rhs: Expr::Signal {
                                id: src_sig,
                                width: 1,
                            },
                        });
                        let family_source = if let Some(root_p) =
                            builder.param_for_clock_port(&raw_clk.port)
                        {
                            Some((root_p.to_string(), raw_clk.cycle_scale))
                        } else {
                            meta_clock_outputs.iter().find_map(|co| {
                                if co.name == raw_clk.param
                                    && let ClockOutputKind::ClockPort {
                                        family_source: Some((root_p, _)),
                                        ..
                                    } = &co.kind
                                {
                                    Some((root_p.clone(), raw_clk.cycle_scale))
                                } else {
                                    None
                                }
                            })
                        };
                        let rst_port = if !is_top {
                            let export_rst = raw_clk.reset_signal.or_else(|| {
                                if family_source.is_none() {
                                    builder.clock_reset(&raw_clk).map(|(s, _)| s)
                                } else {
                                    None
                                }
                            });
                            export_rst.map(|rst_sig| {
                                let rst_name =
                                    builder.alloc_unique_name(&format!("{}_rst", name.name));
                                let rst_out = builder.add_port(
                                    &rst_name,
                                    PortDir::Output,
                                    HwType::Bits { width: 1 },
                                );
                                if let Some(loc) = self.span_to_loc(*span) {
                                    builder.set_signal_loc(rst_out, loc);
                                }
                                builder.push_assign_raw(IrAssign {
                                    lhs: LValue::Whole { signal: rst_out },
                                    rhs: Expr::Signal {
                                        id: rst_sig,
                                        width: 1,
                                    },
                                });
                                rst_name
                            })
                        } else {
                            None
                        };
                        mod_scope.insert(
                            name.name.clone(),
                            Val::Clock(ElabClock {
                                param: name.name.clone(),
                                ..clock_wire
                            }),
                        );
                        meta_clock_outputs.push(ElaboratedClockOutput {
                            name: name.name.clone(),
                            kind: ClockOutputKind::ClockPort {
                                port_name: name.name.clone(),
                                rst_port,
                                family_source,
                                stretch_sync_reset: false,
                                reset: raw_clk.reset,
                                scale: raw_clk.cycle_scale,
                            },
                        });
                    }
                }
                ModuleIo::Port {
                    is_output,
                    name,
                    ty,
                    timing,
                    reg,
                    span: port_span,
                } => {
                    let Some(lty) =
                        self.eval_logic_type_opt(ty.as_ref(), mod_scope, Some(builder))
                    else {
                        continue;
                    };
                    let sig_timing = self.eval_timing(timing, mod_scope, Some(builder));
                    let clock = sig_timing.clock().cloned();
                    let dir = if *is_output {
                        PortDir::Output
                    } else {
                        PortDir::Input
                    };
                    let sig_id = builder.add_port(&name.name, dir, lty.to_hw_type());
                    if let Some(loc) = self.span_to_loc(*port_span) {
                        builder.set_signal_loc(sig_id, loc);
                    }
                    builder.set_signal_timing(sig_id, sig_timing.to_ir());
                    builder.set_signal_gate(sig_id, sig_timing.clock());
                    builder.set_signal_reset(sig_id, sig_timing.clock());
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
                    if let Some(reset) = reg {
                        self.plan_reg_reset(sig_id, &lty, timing, reset, *port_span, mod_scope, builder);
                    }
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
                        if let Some(loc) = self.span_to_loc(ty.span()) {
                            builder.set_signal_loc(sig_id, loc);
                        }
                        builder.set_signal_timing(sig_id, f.timing.to_ir());
                        builder.set_signal_gate(sig_id, f.timing.clock());
                        builder.set_signal_reset(sig_id, f.timing.clock());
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
                            f.timing.clock().map(|c| c.param.clone()),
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
            clock_outputs: meta_clock_outputs,
            clock_ports: Vec::new(),
            reset_ports: Vec::new(),
            enable_ports: Vec::new(),
            param_triggers: Vec::new(),
        }
    }

    /// Lowers one module body statement. A module instantiation recurses into
    /// `elaborate_module`, so it bypasses the large frame of `lower_module_stmt_inner`, which
    /// would otherwise be on the stack once per level of module nesting.
    fn lower_module_stmt(
        &mut self,
        stmt: &AstStmt,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        match stmt {
            AstStmt::ModInst { name, expr, .. } => self.lower_mod_inst(name, expr, scope, builder),
            _ => self.lower_module_stmt_inner(stmt, scope, builder),
        }
    }

    #[inline(never)]
    fn lower_mod_inst(
        &mut self,
        name: &neo_syntax::Ident,
        expr: &AstExpr,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        if let Val::ModuleSpec(child_id, child_clocks, child_timings) =
            self.eval_expr(expr, scope, None, Some(builder))
        {
            let inst_val = self.instantiate_child_module(
                &name.name,
                child_id,
                &child_clocks,
                &child_timings,
                expr.span(),
                builder,
            );
            scope.insert(name.name.clone(), Val::ModuleInst(Box::new(inst_val)));
        }
    }

    #[inline(never)]
    fn lower_module_stmt_inner(
        &mut self,
        stmt: &AstStmt,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        match stmt {
            AstStmt::RegDecl {
                name,
                timing,
                ty,
                reset,
                span,
            } => self.lower_reg_decl(name, timing, ty.as_ref(), reset, *span, scope, builder),
            AstStmt::LogicDecl {
                name,
                timing,
                ty,
                init,
                ..
            } => self.lower_assign_logic_decl(
                name,
                timing,
                ty.as_ref(),
                init.as_ref(),
                scope,
                builder,
            ),

            AstStmt::Assign { body, .. } => match body {
                AssignBody::Expr(expr) => self.lower_assign_expr(expr, scope, builder),
                AssignBody::Block(block) => self.lower_assign_block(block, scope, builder),
            },

            AstStmt::Comb { body, span } => {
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
                    let idx = builder.comb_block_count();
                    builder.push_comb_block(Some("comb".into()), all);
                    if let Some(loc) = self.span_to_loc(*span) {
                        builder.set_comb_loc(idx, loc);
                    }
                }
            }

            AstStmt::Seq { clock, body, span } => {
                let raw_seq_clock = match self.eval_expr(clock, scope, None, Some(builder)) {
                    Val::Clock(c) => c,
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
                let seq_clock = self.materialize_clock(&raw_seq_clock, builder);
                let _ = span;
                let clk_port = seq_clock.port.clone();
                let enable = builder.clock_enable(&seq_clock);
                builder.property_clock = Some(seq_clock.clone());
                let first_property = builder.properties.len();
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
                // Inactive paths satisfy assert/assume and never count for cover.
                let defaults = builder.properties[first_property..]
                    .iter()
                    .map(|p| Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: p.predicate,
                        },
                        rhs: Expr::Const(BitConst::from_u64(
                            u64::from(p.kind != neo_ir::PropertyKind::Cover),
                            1,
                        )),
                    });
                comb_stmts.splice(..0, defaults);
                // On a gated clock, properties are only checked on enabled edges: each property
                // checks a wire combining its predicate with the enable.
                if let Some(en) = enable {
                    for i in first_property..builder.properties.len() {
                        let (kind, raw) =
                            (builder.properties[i].kind, builder.properties[i].predicate);
                        let pred = Expr::Signal { id: raw, width: 1 };
                        let en = Expr::Signal { id: en, width: 1 };
                        let rhs = if kind == neo_ir::PropertyKind::Cover {
                            Expr::Binary {
                                op: neo_ir::BinaryOp::BitAnd,
                                lhs: Box::new(pred),
                                rhs: Box::new(en),
                                width: 1,
                            }
                        } else {
                            Expr::Binary {
                                op: neo_ir::BinaryOp::BitOr,
                                lhs: Box::new(pred),
                                rhs: Box::new(Expr::Unary {
                                    op: neo_ir::UnaryOp::BitNot,
                                    operand: Box::new(en),
                                    width: 1,
                                }),
                                width: 1,
                            }
                        };
                        let (prop_kind, prop_msg) = (
                            builder.properties[i].kind,
                            builder.properties[i].message.clone(),
                        );
                        let kind_prefix = match prop_kind {
                            neo_ir::PropertyKind::Assert => "assert",
                            neo_ir::PropertyKind::Assume => "assume",
                            neo_ir::PropertyKind::Cover => "cover",
                        };
                        let slug = property_slug(&prop_msg);
                        let gated = if slug.is_empty() {
                            builder.add_temp_wire(
                                &format!("_{kind_prefix}_gated_"),
                                neo_ir::HwType::Bits { width: 1 },
                            )
                        } else {
                            let base = builder.loop_suffixed_name(&format!("_{kind_prefix}_{slug}_gated"));
                            builder.add_synthetic_signal(
                                &base,
                                SignalKind::Wire,
                                neo_ir::HwType::Bits { width: 1 },
                            )
                        };
                        builder.set_signal_note(gated, format!("{kind_prefix}: {prop_msg}"));
                        if let Some(loc) = builder.debug.signal_locs.get(&raw).cloned() {
                            builder.set_signal_loc(gated, loc);
                        }
                        builder.push_assign(LValue::Whole { signal: gated }, rhs);
                        builder.properties[i].predicate = gated;
                    }
                }
                let seq_loc = self.span_to_loc(*span);
                let comb_idx = builder.comb_block_count();
                builder.push_comb_block(Some("seq_comb".into()), comb_stmts);
                if builder.comb_block_count() > comb_idx
                    && let Some(ref loc) = seq_loc
                {
                    builder.set_comb_loc(comb_idx, loc.clone());
                }
                builder.push_seq_block(&clk_port, ClockEdge::Posedge, enable, seq_stmts);
                if let Some(loc) = seq_loc {
                    builder.set_seq_loc(&clk_port, ClockEdge::Posedge, loc);
                }
            }

            AstStmt::ModInst { name, expr, .. } => self.lower_mod_inst(name, expr, scope, builder),

            AstStmt::Let { name, expr, .. } => {
                let val = self.eval_expr(expr, scope, None, Some(builder));
                scope.insert(name.name.clone(), val);
            }

            AstStmt::For {
                var, iter, body, ..
            } => {
                if let Some(values) = self.eval_for_range_values(iter, scope, Some(builder)) {
                    for val in values {
                        let mut child = scope.child();
                        child.insert(var.name.clone(), Val::UInt(val));
                        builder.push_loop_index(val as i128);
                        self.lower_module_block(body, &mut child, builder);
                        builder.pop_loop_index();
                    }
                }
            }

            AstStmt::ExprStmt { expr, .. } => match expr {
                AstExpr::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.lower_module_if(
                        cond,
                        then_branch,
                        else_branch.as_deref(),
                        scope,
                        builder,
                    );
                }
                _ => {
                    self.eval_expr(expr, scope, None, Some(builder));
                }
            },
        }
    }

    fn lower_module_block(
        &mut self,
        block: &BlockExpr,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        for stmt in &block.stmts {
            self.lower_module_stmt(stmt, scope, builder);
        }
        if let Some(ref tail) = block.tail
            && let AstExpr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } = tail.as_ref()
        {
            self.lower_module_if(cond, then_branch, else_branch.as_deref(), scope, builder);
        }
    }

    fn lower_module_branch_expr(
        &mut self,
        branch: &AstExpr,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        let mut child = scope.child();
        match branch {
            AstExpr::Block(block) => self.lower_module_block(block, &mut child, builder),
            AstExpr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.lower_module_if(
                    cond,
                    then_branch,
                    else_branch.as_deref(),
                    &mut child,
                    builder,
                );
            }
            _ => {}
        }
    }

    fn lower_module_if(
        &mut self,
        cond: &AstExpr,
        then_branch: &AstExpr,
        else_branch: Option<&AstExpr>,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        match self.eval_expr(cond, scope, None, Some(builder)) {
            Val::Bool(true) => self.lower_module_branch_expr(then_branch, scope, builder),
            Val::Bool(false) => {
                if let Some(eb) = else_branch {
                    self.lower_module_branch_expr(eb, scope, builder);
                }
            }
            _ => {}
        }
    }

    /// Binds a module's parameters. Clock and timing parameters refer to this module's own
    /// generated clock ports, never to the caller's signals (the caller connects them at
    /// instantiation).
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn bind_module_params(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        decl: &neo_syntax::ModuleDecl,
        args: &[CallArg],
        arg_resets: &[Option<(neo_ir::IrResetKind, bool)>],
        arg_gated: &[bool],
        span: Span,
        mod_scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        let hir_clocks = self.checked.hir.module_clocks.get(&(file_id, item_idx));
        let param_resets: HashMap<&str, Option<(neo_ir::IrResetKind, bool)>> = decl
            .params
            .params
            .iter()
            .zip(arg_resets.iter())
            .map(|(p, r)| (p.name.name.as_str(), *r))
            .collect();
        for (((param, arg), reset), &gated) in decl
            .params
            .params
            .iter()
            .zip(args.iter())
            .zip(arg_resets)
            .zip(arg_gated)
        {
            self.validate_param_arg(&param.name.name, &param.ty.name, arg, span);
            let name = &param.name.name;
            let own_clock = |is_timing: bool| -> ElabClock {
                match hir_clocks.and_then(|cs| cs.iter().find(|c| &c.param == name)) {
                    Some(c) => {
                        let canon_reset = param_resets
                            .get(c.canonical_param.as_str())
                            .copied()
                            .flatten()
                            .or(*reset);
                        ElabClock {
                            port: c.port.clone(),
                            param: c.canonical_param.clone(),
                            reset: canon_reset,
                            gated,
                            gate: None,
                            divide: (1, 0),
                            cycle_scale: 1,
                            reset_signal: None,
                        }
                    }
                    None => ElabClock {
                        port: if is_timing { format!("{name}_clk") } else { name.clone() },
                        param: name.clone(),
                        reset: *reset,
                        gated,
                        gate: None,
                        divide: (1, 0),
                        cycle_scale: 1,
                        reset_signal: None,
                    },
                }
            };
            let val = match param.ty.name.as_str() {
                "Clock" => {
                    let c = own_clock(false);
                    if gated {
                        builder.mark_gated_port(&c.port);
                    }
                    builder.declare_clock_port(&c.port, &c.param, c.reset);
                    builder.bind_param_clock(name, &c.port);
                    Val::Clock(c)
                }
                "Timing" => {
                    let c = own_clock(true);
                    if gated {
                        builder.mark_gated_port(&c.port);
                    }
                    builder.declare_clock_port(&c.port, &c.param, c.reset);
                    builder.bind_param_clock(name, &c.port);
                    let trigger = builder.alloc_trigger();
                    builder.bind_param_trigger(name, trigger);
                    Val::Timing(ElabTiming::SingleCycle {
                        trigger,
                        offset: 0,
                        clock: c,
                    })
                }
                _ => arg.to_val(),
            };
            mod_scope.insert(name.clone(), val);
        }
    }

    fn declare_logic_signal(
        &mut self,
        name: &neo_syntax::Ident,
        timing: &neo_syntax::TimingExpr,
        ty: Option<&AstExpr>,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) -> Option<(SignalId, ElabType, AssignTarget)> {
        let lty = self.eval_logic_type_opt(ty, scope, Some(builder))?;
        // Evaluate timing before allocating `sig_id` so inline `c.withResetFrom(...)` emits
        // its reset synchronizer registers before `sig_id` (required by FIRRTL).
        let sig_timing = self.eval_timing(timing, scope, Some(builder));
        let sig_base = builder.loop_suffixed_name(&name.name);
        let sig_id = builder.add_signal(&sig_base, SignalKind::Wire, lty.to_hw_type());
        if let Some(loc) = self.span_to_loc(name.span) {
            builder.set_signal_loc(sig_id, loc);
        }
        builder.set_signal_timing(sig_id, sig_timing.to_ir());
        builder.set_signal_gate(sig_id, sig_timing.clock());
        builder.set_signal_reset(sig_id, sig_timing.clock());
        let target = AssignTarget::whole(sig_id);
        let sig_hw = HwExpr::assignable(
            Expr::Signal {
                id: sig_id,
                width: lty.width(),
            },
            lty.clone(),
            target.clone(),
        );
        scope.insert(name.name.clone(), Val::HwExpr(sig_hw));
        Some((sig_id, lty, target))
    }

    fn lower_assign_logic_decl(
        &mut self,
        name: &neo_syntax::Ident,
        timing: &neo_syntax::TimingExpr,
        ty: Option<&AstExpr>,
        init: Option<&AstExpr>,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        let Some((sig_id, lty, _)) = self.declare_logic_signal(name, timing, ty, scope, builder)
        else {
            return;
        };
        if let Some(init_expr) = init
            && let Some(rhs_hw) = self.eval_hw(init_expr, scope, Some(&lty), Some(builder))
        {
            if let Some(loc) = self.span_to_loc(init_expr.span()) {
                builder.set_assign_loc(sig_id, loc);
            }
            builder.push_assign(LValue::Whole { signal: sig_id }, rhs_hw.expr);
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn lower_reg_decl(
        &mut self,
        name: &neo_syntax::Ident,
        timing: &neo_syntax::TimingExpr,
        ty: Option<&AstExpr>,
        reset: &neo_syntax::RegReset,
        span: Span,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        let Some((sig_id, lty, _)) = self.declare_logic_signal(name, timing, ty, scope, builder)
        else {
            return;
        };
        self.plan_reg_reset(sig_id, &lty, timing, reset, span, scope, builder);
    }

    /// Evaluates a timing annotation into its concrete [`ElabTiming`].
    pub(crate) fn eval_timing(
        &mut self,
        timing: &neo_syntax::TimingExpr,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> ElabTiming {
        let neo_syntax::TimingExpr::SingleCycle { expr, .. } = timing else {
            return ElabTiming::Constant;
        };
        match self.eval_expr(expr, scope, None, builder) {
            Val::Timing(t) => t,
            _ => ElabTiming::Constant,
        }
    }

    /// Evaluates a timing annotation and returns the clock it runs on, if any.
    pub(crate) fn eval_timing_clock(
        &mut self,
        timing: &neo_syntax::TimingExpr,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<ElabClock> {
        self.eval_timing(timing, scope, builder).clock().cloned()
    }

    /// Records the reset of a register declared with `timing` (§6.2–§6.3).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_reg_reset(
        &mut self,
        sig: SignalId,
        ty: &ElabType,
        timing: &neo_syntax::TimingExpr,
        reset: &neo_syntax::RegReset,
        span: Span,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        let Some(clock) = self.eval_timing_clock(timing, scope, Some(builder)) else {
            return;
        };
        let stmts = self.reg_reset_stmts(sig, ty, &clock, reset, span, scope, builder);
        builder.set_reg_reset(sig, &clock, stmts);
    }

    fn instantiate_child_module(
        &mut self,
        inst_name: &str,
        child_id: ModuleId,
        child_clocks: &HashMap<String, ElabClock>,
        child_timings: &HashMap<String, ElabTiming>,
        span: Span,
        builder: &mut ModuleBuilder,
    ) -> ModuleInstVal {
        let inst_base = builder.loop_suffixed_name(inst_name);
        let inst_name = builder.alloc_unique_name(&inst_base);
        let inst_name = inst_name.as_str();
        let mut connections: Vec<(String, SignalId)> = Vec::new();
        let mut ports = HashMap::new();
        let mut interfaces = HashMap::new();

        // Record caller-side timing bindings for each of the child's local Timing triggers.
        let bindings: Vec<IrTimingBinding> = self.module_meta[&child_id]
            .param_triggers
            .iter()
            .filter_map(|(param_name, child_trigger)| {
                child_timings.get(param_name).map(|t| IrTimingBinding {
                    child_trigger: *child_trigger,
                    caller_timing: t.to_ir(),
                })
            })
            .collect();
        builder.add_instance_bindings(inst_name, bindings);

        // Connect each clock port the child uses to the caller's clock for that parameter, and
        // each reset port to that clock's (active-high) reset.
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
        let child_enable_ports = self.module_meta[&child_id].enable_ports.clone();
        for (port, param) in &child_enable_ports {
            match child_clocks
                .get(param)
                .and_then(|clk| builder.clock_enable(clk))
            {
                Some(sig) => connections.push((port.clone(), sig)),
                None => self.emit_error(
                    "elab_invalid_clock",
                    span,
                    format!(
                        "No gated clock is bound to parameter `{param}` of instance `{inst_name}`."
                    ),
                ),
            }
        }
        let child_reset_ports = self.module_meta[&child_id].reset_ports.clone();
        for (port, param) in &child_reset_ports {
            match child_clocks.get(param).and_then(|clk| builder.clock_reset(clk)) {
                Some((sig, _)) => connections.push((port.clone(), sig)),
                None => self.emit_error(
                    "elab_invalid_clock",
                    span,
                    format!("No reset is bound to parameter `{param}` of instance `{inst_name}`."),
                ),
            }
        }
        let child_clock_outputs = self.module_meta[&child_id].clock_outputs.clone();
        let mut clock_outputs: HashMap<String, ElabClock> = HashMap::new();
        let mut port_clocks: HashMap<String, ElabClock> = child_clocks.clone();
        for out in child_clock_outputs {
            let resolved = match out.kind {
                ClockOutputKind::EnablePassThrough {
                    src_param,
                    en_port,
                    rst_port,
                    scale,
                    reset,
                } => {
                    let Some(src_clk) = port_clocks.get(&src_param).cloned() else {
                        self.emit_error(
                            "elab_invalid_clock",
                            span,
                            format!(
                                "No source clock is bound to `{src_param}` for `{inst_name}.{}`.",
                                out.name
                            ),
                        );
                        continue;
                    };
                    let en_wire = en_port.map(|ep| {
                        let wname = format!("{inst_name}_{ep}");
                        let wid = builder.add_signal(&wname, SignalKind::Wire, HwType::Bits { width: 1 });
                        connections.push((ep, wid));
                        wid
                    });
                    let rst_wire = rst_port.map(|rp| {
                        let wname = format!("{inst_name}_{rp}");
                        let wid = builder.add_signal(&wname, SignalKind::Wire, HwType::Bits { width: 1 });
                        connections.push((rp, wid));
                        wid
                    });
                    let out_reset = if rst_wire.is_some() {
                        Some((reset.map(|(k, _)| k).unwrap_or(IrResetKind::Async), false))
                    } else {
                        src_clk.reset
                    };
                    ElabClock {
                        port: src_clk.port.clone(),
                        param: out.name.clone(),
                        reset: out_reset,
                        gated: en_wire.is_some() || src_clk.gated,
                        gate: en_wire.or(src_clk.gate),
                        divide: if en_wire.is_some() { (1, 0) } else { src_clk.divide },
                        cycle_scale: src_clk.cycle_scale.saturating_mul(scale),
                        reset_signal: rst_wire.or(src_clk.reset_signal),
                    }
                }
                ClockOutputKind::ClockPort {
                    port_name,
                    rst_port,
                    family_source,
                    stretch_sync_reset,
                    reset,
                    scale,
                } => {
                    let wire_base = format!("{inst_name}_{port_name}");
                    let wire_id = builder.add_signal(&wire_base, SignalKind::Wire, HwType::Clock);
                    let wire_name = builder
                        .signal_name(wire_id)
                        .expect("just allocated clock wire")
                        .to_string();
                    connections.push((port_name, wire_id));
                    let cycle_scale = match &family_source {
                        Some((sp, k)) => port_clocks
                            .get(sp)
                            .map_or(scale, |c| c.cycle_scale.saturating_mul(*k)),
                        None => scale,
                    };
                    builder.register_local_clock(&wire_name, wire_id, cycle_scale);
                    let out_reset = if let Some(rp) = rst_port {
                        let rst_wname = format!("{inst_name}_{rp}");
                        let rst_wire = builder.add_signal(
                            &rst_wname,
                            SignalKind::Wire,
                            HwType::Bits { width: 1 },
                        );
                        connections.push((rp, rst_wire));
                        let kind = reset.map(|(k, _)| k).unwrap_or(IrResetKind::Async);
                        builder.register_local_clock_reset(&wire_name, rst_wire, kind);
                        Some((kind, false))
                    } else if let Some((ref sp, k)) = family_source {
                        if let Some(fam_clk) = port_clocks.get(sp).cloned()
                            && let Some((src_rst, kind)) = builder.clock_reset(&fam_clk)
                        {
                            let eff_rst = if stretch_sync_reset
                                && kind == IrResetKind::Sync
                                && k > 1
                            {
                                builder.ensure_sync_reset_stretcher(&fam_clk.port, src_rst, k)
                            } else {
                                src_rst
                            };
                            builder.register_local_clock_reset(&wire_name, eff_rst, kind);
                            Some((kind, false))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    ElabClock {
                        port: wire_name,
                        param: out.name.clone(),
                        reset: out_reset,
                        gated: false,
                        gate: None,
                        divide: (1, 0),
                        cycle_scale,
                        reset_signal: None,
                    }
                }
            };
            port_clocks.insert(out.name.clone(), resolved.clone());
            clock_outputs.insert(out.name, resolved);
        }
        let meta = &self.module_meta[&child_id];

        for (pname, is_output, ty, clk_param) in &meta.ports {
            let wire_name = format!("{inst_name}_{pname}");
            let wire_id = builder.add_signal(&wire_name, SignalKind::Wire, ty.to_hw_type());
            if let Some(param) = clk_param
                && let Some(clk) = port_clocks.get(param)
            {
                builder.set_signal_clock(wire_id, &clk.port);
                builder.set_signal_gate(wire_id, Some(clk));
                builder.set_signal_reset(wire_id, Some(clk));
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
                    && let Some(clk) = port_clocks.get(param)
                {
                    builder.set_signal_clock(wire_id, &clk.port);
                    builder.set_signal_gate(wire_id, Some(clk));
                    builder.set_signal_reset(wire_id, Some(clk));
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
        if let Some(loc) = self.span_to_loc(span) {
            builder.set_instance_loc(inst_name, loc);
        }
        ModuleInstVal {
            inst_name: inst_name.to_string(),
            ports,
            interfaces,
            clock_outputs,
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
        if let Some(loc) = self.span_to_loc(expr.span()) {
            for sid in target.signal_ids() {
                builder.set_assign_loc(sid, loc.clone());
            }
        }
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
                AstStmt::ExprStmt { expr, .. } => match expr {
                    AstExpr::If {
                        cond,
                        then_branch,
                        else_branch,
                        ..
                    } => {
                        self.lower_assign_if(
                            cond,
                            then_branch,
                            else_branch.as_deref(),
                            &child,
                            builder,
                        );
                    }
                    _ => self.lower_assign_expr(expr, &child, builder),
                },
                AstStmt::For {
                    var, iter, body, ..
                } => {
                    if let Some(values) = self.eval_for_range_values(iter, &child, Some(builder)) {
                        for val in values {
                            let mut iter_scope = child.child();
                            iter_scope.insert(var.name.clone(), Val::UInt(val));
                            builder.push_loop_index(val as i128);
                            self.lower_assign_block(body, &iter_scope, builder);
                            builder.pop_loop_index();
                        }
                    }
                }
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
                } => self.lower_assign_logic_decl(
                    name,
                    timing,
                    ty.as_ref(),
                    init.as_ref(),
                    &mut child,
                    builder,
                ),
                _ => {}
            }
        }
        if let Some(ref tail) = block.tail {
            match tail.as_ref() {
                AstExpr::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.lower_assign_if(
                        cond,
                        then_branch,
                        else_branch.as_deref(),
                        &child,
                        builder,
                    );
                }
                _ => self.lower_assign_expr(tail, &child, builder),
            }
        }
    }

    fn lower_assign_branch_expr(
        &mut self,
        branch: &AstExpr,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        match branch {
            AstExpr::Block(block) => self.lower_assign_block(block, scope, builder),
            AstExpr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => self.lower_assign_if(cond, then_branch, else_branch.as_deref(), scope, builder),
            other => self.lower_assign_expr(other, scope, builder),
        }
    }

    fn lower_assign_if(
        &mut self,
        cond: &AstExpr,
        then_branch: &AstExpr,
        else_branch: Option<&AstExpr>,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        match self.eval_expr(cond, scope, None, Some(builder)) {
            Val::Bool(true) => self.lower_assign_branch_expr(then_branch, scope, builder),
            Val::Bool(false) => {
                if let Some(eb) = else_branch {
                    self.lower_assign_branch_expr(eb, scope, builder);
                }
            }
            _ => {}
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
        if let Some((kind, [condition, AstExpr::BitString { value, .. }], span)) =
            expr.property_call()
        {
            let Some(hw) = self.eval_hw(condition, scope, Some(&ElabType::Bits(1)), Some(builder))
            else {
                return;
            };
            let kind = match kind {
                "assert" => neo_ir::PropertyKind::Assert,
                "assume" => neo_ir::PropertyKind::Assume,
                _ => neo_ir::PropertyKind::Cover,
            };
            let unit = &self.program.files[&span.file];
            let (line, col) = unit.line_col(span.start);
            let loc = neo_ir::IrLoc {
                file: unit.display_name.clone(),
                line,
                col,
            };
            let kind_prefix = match kind {
                neo_ir::PropertyKind::Assert => "assert",
                neo_ir::PropertyKind::Assume => "assume",
                neo_ir::PropertyKind::Cover => "cover",
            };
            let slug = property_slug(value);
            let predicate = if slug.is_empty() {
                builder.add_temp_wire(&format!("_{kind_prefix}_"), neo_ir::HwType::Bits { width: 1 })
            } else {
                let base = builder.loop_suffixed_name(&format!("_{kind_prefix}_{slug}"));
                builder.add_synthetic_signal(
                    &base,
                    SignalKind::Wire,
                    neo_ir::HwType::Bits { width: 1 },
                )
            };
            builder.set_signal_loc(predicate, loc.clone());
            builder.set_signal_note(predicate, format!("{kind_prefix}: {value}"));
            let Some(prop_clk) = builder.property_clock.clone() else {
                return;
            };
            let clock = builder.ensure_clock_port(&prop_clk.port);
            let reset = builder.clock_reset(&prop_clk).map(|(id, _)| id);
            builder.properties.push(neo_ir::IrProperty {
                kind,
                predicate,
                clock,
                reset,
                message: value.clone(),
                loc,
            });
            if let Some(comb) = seq_comb {
                comb.push(Stmt::Assign {
                    lhs: LValue::Whole { signal: predicate },
                    rhs: hw.expr,
                });
            }
            return;
        }
        if let Some((base, [index, value], span)) = expr.array_write() {
            let Some(array) = self.eval_hw(base, scope, None, Some(builder)) else {
                return;
            };
            let (ElabType::Array { element, length }, Some(target)) = (&array.ty, &array.lvalue)
            else {
                self.emit_error("elab_invalid_write", span, "Expected a writable array.");
                return;
            };
            let addr_w = crate::eval::clog2_u128(*length as u128) as u32;
            let Some(addr) =
                self.eval_hw(index, scope, Some(&ElabType::Bits(addr_w)), Some(builder))
            else {
                return;
            };
            let Some(data) = self.eval_hw(value, scope, Some(element), Some(builder)) else {
                return;
            };
            let w = element.width();
            if w == 0 {
                return;
            }
            for i in 0..*length {
                let Some(row) = target.project_slice(i * w, w, array.ty.width()) else {
                    self.emit_error(
                        "elab_invalid_write",
                        span,
                        "Could not project register row.",
                    );
                    return;
                };
                let mut writes = Vec::new();
                emit_assign_target_to_stmts(builder, &row, data.expr.clone(), &mut writes);
                if *length == 1 {
                    out_stmts.extend(writes);
                } else {
                    out_stmts.push(Stmt::If {
                        cond: Expr::Binary {
                            op: neo_ir::BinaryOp::Eq,
                            lhs: Box::new(addr.expr.clone()),
                            rhs: Box::new(Expr::Const(BitConst::from_u64(i.into(), addr_w))),
                            width: 1,
                        },
                        then_stmts: writes,
                        else_stmts: Vec::new(),
                    });
                }
            }
            return;
        }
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

            AstExpr::Block(block) => self.lower_logic_block(
                block,
                scope,
                mode,
                ret,
                branch_depth,
                builder,
                out_stmts,
                seq_comb,
            ),

            AstExpr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                let mut cur_cond = cond.as_ref();
                let mut cur_then = then_branch.as_ref();
                let mut cur_else = else_branch.as_deref();
                let mut hw_arms: Vec<(Vec<Stmt>, Expr, Vec<Stmt>, Vec<Stmt>)> = Vec::new();
                let mut pending_pre: Vec<Stmt> = Vec::new();
                let mut tail_stmts = Vec::new();
                let mut tail_comb = Vec::new();
                let track_comb = seq_comb.is_some();

                let direct_return = loop {
                    let one_bit = ElabType::Bits(1);
                    let cond_val =
                        self.eval_expr(cur_cond, scope, Some(&one_bit), Some(builder));
                    if mode == LogicMode::Comb {
                        builder.drain_inline_comb(&mut pending_pre);
                    }
                    match cond_val {
                        Val::Bool(true) => {
                            if hw_arms.is_empty() {
                                out_stmts.extend(pending_pre);
                                self.lower_logic_stmt_expr(
                                    cur_then,
                                    scope,
                                    mode,
                                    ret,
                                    branch_depth,
                                    builder,
                                    out_stmts,
                                    seq_comb.as_deref_mut(),
                                );
                                break true;
                            }
                            tail_stmts.extend(pending_pre);
                            self.lower_logic_stmt_expr(
                                cur_then,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut tail_stmts,
                                track_comb.then_some(&mut tail_comb),
                            );
                            break false;
                        }
                        Val::Bool(false) => {
                            if let Some(eb) = cur_else {
                                if let AstExpr::If {
                                    cond: next_c,
                                    then_branch: next_t,
                                    else_branch: next_e,
                                    ..
                                } = eb
                                {
                                    cur_cond = next_c;
                                    cur_then = next_t;
                                    cur_else = next_e.as_deref();
                                    continue;
                                }
                                if hw_arms.is_empty() {
                                    out_stmts.extend(pending_pre);
                                    self.lower_logic_stmt_expr(
                                        eb,
                                        scope,
                                        mode,
                                        ret,
                                        branch_depth,
                                        builder,
                                        out_stmts,
                                        seq_comb.as_deref_mut(),
                                    );
                                    break true;
                                }
                                tail_stmts.extend(pending_pre);
                                self.lower_logic_stmt_expr(
                                    eb,
                                    scope,
                                    mode,
                                    ret,
                                    branch_depth + 1,
                                    builder,
                                    &mut tail_stmts,
                                    track_comb.then_some(&mut tail_comb),
                                );
                                break false;
                            } else if hw_arms.is_empty() {
                                out_stmts.extend(pending_pre);
                                break true;
                            } else {
                                tail_stmts.extend(pending_pre);
                                break false;
                            }
                        }
                        Val::HwExpr(cond_hw) => {
                            let pre = std::mem::take(&mut pending_pre);
                            let mut then_stmts = Vec::new();
                            let mut then_comb = Vec::new();
                            self.lower_logic_stmt_expr(
                                cur_then,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut then_stmts,
                                track_comb.then_some(&mut then_comb),
                            );
                            hw_arms.push((pre, cond_hw.expr, then_stmts, then_comb));
                            if let Some(eb) = cur_else {
                                if let AstExpr::If {
                                    cond: next_c,
                                    then_branch: next_t,
                                    else_branch: next_e,
                                    ..
                                } = eb
                                {
                                    cur_cond = next_c;
                                    cur_then = next_t;
                                    cur_else = next_e.as_deref();
                                    continue;
                                }
                                self.lower_logic_stmt_expr(
                                    eb,
                                    scope,
                                    mode,
                                    ret,
                                    branch_depth + 1,
                                    builder,
                                    &mut tail_stmts,
                                    track_comb.then_some(&mut tail_comb),
                                );
                            }
                            break false;
                        }
                        _ => {
                            if hw_arms.is_empty() {
                                out_stmts.extend(pending_pre);
                                break true;
                            }
                            tail_stmts.extend(pending_pre);
                            break false;
                        }
                    }
                };
                if direct_return {
                    return;
                }
                let mut acc_stmts = tail_stmts;
                let mut acc_comb = tail_comb;
                while let Some((mut pre_stmts, cond_expr, then_stmts, then_comb)) = hw_arms.pop() {
                    if !then_stmts.is_empty() || !acc_stmts.is_empty() {
                        pre_stmts.push(Stmt::If {
                            cond: cond_expr.clone(),
                            then_stmts,
                            else_stmts: acc_stmts,
                        });
                    }
                    acc_stmts = pre_stmts;
                    if track_comb && (!then_comb.is_empty() || !acc_comb.is_empty()) {
                        acc_comb = vec![Stmt::If {
                            cond: cond_expr,
                            then_stmts: then_comb,
                            else_stmts: acc_comb,
                        }];
                    }
                }
                out_stmts.extend(acc_stmts);
                if let Some(comb_out) = seq_comb {
                    comb_out.extend(acc_comb);
                }
            }

            AstExpr::Case {
                scrutinee,
                arms,
                ..
            } => {
                let Some(mut scr_hw) = self.eval_hw(scrutinee, scope, None, Some(builder)) else {
                    return;
                };
                if mode == LogicMode::Comb {
                    builder.drain_inline_comb(out_stmts);
                }
                let decoded = self.masked_decode(&mut scr_hw, arms, scope, builder);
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
                for (arm_index, arm) in arms.iter().enumerate() {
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
                            let pat_bits = if let Some((codes, _)) = &decoded {
                                codes[arm_index].clone()
                            } else {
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
                                pat_bits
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
                if let Some((_, raw_patterns)) = decoded {
                    let mut written_sigs = Vec::new();
                    collect_written_stmt_signals_in_items(&items, &mut written_sigs);
                    if let Some((target, _)) = ret {
                        for ts in target.signal_ids() {
                            if !written_sigs.contains(&ts) {
                                written_sigs.push(ts);
                            }
                        }
                    }
                    for sig in written_sigs {
                        builder.set_masked_case_patterns(sig, raw_patterns.clone());
                    }
                }
                emit_case_stmts(
                    scr_hw.expr,
                    items,
                    default,
                    comb_items,
                    comb_default,
                    out_stmts,
                    seq_comb,
                );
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
                emit_case_stmts(
                    tag_expr,
                    items,
                    default,
                    comb_items,
                    comb_default,
                    out_stmts,
                    seq_comb,
                );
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

    #[allow(clippy::too_many_arguments)]
    fn lower_logic_block(
        &mut self,
        block: &BlockExpr,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<(&AssignTarget, &ElabType)>,
        branch_depth: usize,
        builder: &mut ModuleBuilder,
        out_stmts: &mut Vec<Stmt>,
        mut seq_comb: Option<&mut Vec<Stmt>>,
    ) {
        if self.eval_depth >= MAX_EVAL_DEPTH {
            self.emit_error(
                "elab_max_depth",
                block.span,
                format!("Maximum elaboration statement depth ({MAX_EVAL_DEPTH}) exceeded."),
            );
            return;
        }
        self.eval_depth += 1;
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
                    let Some((sig_id, lty, target)) = self.declare_logic_signal(
                        name,
                        timing,
                        ty.as_ref(),
                        &mut child,
                        builder,
                    ) else {
                        continue;
                    };
                    if mode == LogicMode::Seq {
                        builder.mark_seq_local(sig_id);
                    }

                    if mode == LogicMode::Comb && branch_depth > 0 && builder.has_inline_comb() {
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
                                let comb_idx = builder.comb_block_count();
                                builder.push_comb_block(Some(name.name.clone()), init_stmts);
                                if builder.comb_block_count() > comb_idx
                                    && let Some(loc) = self.span_to_loc(init_expr.span())
                                {
                                    builder.set_comb_loc(comb_idx, loc);
                                }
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
                AstStmt::For {
                    var, iter, body, ..
                } => {
                    if let Some(values) = self.eval_for_range_values(iter, &child, Some(builder)) {
                        for val in values {
                            let mut iter_scope = child.child();
                            iter_scope.insert(var.name.clone(), Val::UInt(val));
                            builder.push_loop_index(val as i128);
                            self.lower_logic_block(
                                body,
                                &iter_scope,
                                mode,
                                None,
                                branch_depth,
                                builder,
                                out_stmts,
                                seq_comb.as_deref_mut(),
                            );
                            builder.pop_loop_index();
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
        self.eval_depth -= 1;
    }
}

fn emit_case_stmts(
    scrutinee: Expr,
    items: Vec<CaseItem>,
    default: Vec<Stmt>,
    comb_items: Vec<CaseItem>,
    comb_default: Vec<Stmt>,
    out_stmts: &mut Vec<Stmt>,
    seq_comb: Option<&mut Vec<Stmt>>,
) {
    let has_main = !default.is_empty() || items.iter().any(|it| !it.stmts.is_empty());
    if has_main {
        out_stmts.push(Stmt::Case {
            scrutinee: scrutinee.clone(),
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
                scrutinee,
                unique: false,
                items: comb_items,
                default: comb_default,
            });
        }
    }
}

fn timing_may_depend_on_reset(timing: &neo_syntax::TimingExpr) -> bool {
    matches!(
        timing,
        neo_syntax::TimingExpr::SingleCycle { expr, .. } if expr_may_depend_on_reset(expr)
    )
}

/// Conservatively reports whether `decl` may depend on a clock parameter's reset (so purely
/// combinational modules aren't duplicated per reset kind).
fn collect_written_stmt_signals_in_items(items: &[CaseItem], out: &mut Vec<SignalId>) {
    for item in items {
        collect_written_stmt_signals(&item.stmts, out);
    }
}

fn collect_written_stmt_signals(stmts: &[Stmt], out: &mut Vec<SignalId>) {
    let mut seen: std::collections::HashSet<SignalId> = out.iter().copied().collect();
    let mut stack = vec![stmts];
    while let Some(slice) = stack.pop() {
        for stmt in slice {
            match stmt {
                Stmt::Assign { lhs, .. } => {
                    let s = lhs.signal();
                    if seen.insert(s) {
                        out.push(s);
                    }
                }
                Stmt::If {
                    then_stmts,
                    else_stmts,
                    ..
                } => {
                    stack.push(else_stmts.as_slice());
                    stack.push(then_stmts.as_slice());
                }
                Stmt::Case { items, default, .. } => {
                    stack.push(default.as_slice());
                    for item in items.iter().rev() {
                        stack.push(item.stmts.as_slice());
                    }
                }
            }
        }
    }
}

fn property_slug(msg: &str) -> String {
    let mut out = String::new();
    let mut last_underscore = false;
    for ch in msg.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_underscore = false;
        } else if !out.is_empty() && !last_underscore {
            out.push('_');
            last_underscore = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    out.trim_end_matches('_').to_string()
}

fn module_may_depend_on_reset(decl: &neo_syntax::ModuleDecl) -> bool {
    if decl.implementation().is_some() {
        return false;
    }
    if decl.io.iter().any(|io| match io {
        ModuleIo::Port {
            reg, ty, timing, ..
        } => {
            reg.is_some()
                || ty.as_ref().is_some_and(expr_may_depend_on_reset)
                || timing_may_depend_on_reset(timing)
        }
        ModuleIo::Interface { ty, .. } => expr_may_depend_on_reset(ty),
        ModuleIo::Let { expr, .. } => expr_may_depend_on_reset(expr),
        ModuleIo::ClockOutput { .. } => true,
    }) {
        return true;
    }
    decl.body.stmts.iter().any(stmt_may_depend_on_reset)
}

fn stmt_may_depend_on_reset(stmt: &AstStmt) -> bool {
    match stmt {
        AstStmt::RegDecl { .. } | AstStmt::Seq { .. } | AstStmt::ModInst { .. } => true,
        AstStmt::LogicDecl {
            timing, ty, init, ..
        } => {
            timing_may_depend_on_reset(timing)
                || ty.as_ref().is_some_and(expr_may_depend_on_reset)
                || init.as_ref().is_some_and(expr_may_depend_on_reset)
        }
        AstStmt::Assign { body, .. } => match body {
            AssignBody::Expr(e) => expr_may_depend_on_reset(e),
            AssignBody::Block(b) => block_may_depend_on_reset(b),
        },
        AstStmt::Comb { body, .. }
        | AstStmt::Let { expr: body, .. }
        | AstStmt::ExprStmt { expr: body, .. } => expr_may_depend_on_reset(body),
        AstStmt::For { iter, body, .. } => {
            expr_may_depend_on_reset(iter) || block_may_depend_on_reset(body)
        }
    }
}

fn block_may_depend_on_reset(block: &neo_syntax::BlockExpr) -> bool {
    block.stmts.iter().any(stmt_may_depend_on_reset)
        || block.tail.as_deref().is_some_and(expr_may_depend_on_reset)
}

fn expr_may_depend_on_reset(expr: &AstExpr) -> bool {
    match expr {
        AstExpr::Ident(id) => id.name == "Reg",
        AstExpr::FieldAccess { base, field, .. } => {
            matches!(field, neo_syntax::FieldName::Named(id) if id.name == "hasReset")
                || base.as_deref().is_some_and(expr_may_depend_on_reset)
        }
        AstExpr::Call { callee, args, .. } => {
            let is_pure_builtin = match callee.as_ref() {
                AstExpr::Ident(id) => matches!(
                    id.name.as_str(),
                    "Bits"
                        | "Int"
                        | "Array"
                        | "Tuple"
                        | "Option"
                        | "Decoupled"
                        | "Timing"
                        | "Dynamic"
                        | "Synchronize"
                        | "UnsafeCross"
                        | "GraySync"
                        | "clog2"
                        | "connect"
                ),
                AstExpr::FieldAccess { base, field, .. } => {
                    base.is_none()
                        || matches!(
                            field,
                            neo_syntax::FieldName::Named(id)
                                if matches!(
                                    id.name.as_str(),
                                    "toBits"
                                        | "toInt"
                                        | "asInt"
                                        | "castTo"
                                        | "repeat"
                                        | "zextend"
                                        | "sextend"
                                        | "slt"
                                        | "slte"
                                        | "sgt"
                                        | "sgte"
                                        | "select"
                                        | "map"
                                        | "mapIndexed"
                                        | "reduce"
                                        | "fold"
                                        | "zip"
                                        | "selectOneHot"
                                        | "popCount"
                                        | "firstOne"
                                        | "priorityEncode"
                                        | "oneHot"
                                        | "truncate"
                                        | "selectBit"
                                        | "selectSlice"
                                        | "wideAdd"
                                        | "fullMul"
                                        | "sdiv"
                                        | "srem"
                                        | "write"
                                        | "Valid"
                                        | "Invalid"
                                        | "fill"
                                )
                        )
                }
                _ => false,
            };
            !is_pure_builtin
                || expr_may_depend_on_reset(callee)
                || args.iter().any(expr_may_depend_on_reset)
        }
        AstExpr::LogicCall { callee, args, .. } => {
            expr_may_depend_on_reset(callee) || args.iter().any(expr_may_depend_on_reset)
        }
        AstExpr::Paren { expr, .. }
        | AstExpr::Unary { operand: expr, .. }
        | AstExpr::NamedArg { value: expr, .. } => expr_may_depend_on_reset(expr),
        AstExpr::Binary { lhs, rhs, .. } | AstExpr::Assign { lhs, rhs, .. } => {
            expr_may_depend_on_reset(lhs) || expr_may_depend_on_reset(rhs)
        }
        AstExpr::Range { start, end, .. } => {
            expr_may_depend_on_reset(start) || expr_may_depend_on_reset(end)
        }
        AstExpr::Ternary {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            expr_may_depend_on_reset(cond)
                || expr_may_depend_on_reset(then_expr)
                || expr_may_depend_on_reset(else_expr)
        }
        AstExpr::Index { base, index, .. } => {
            expr_may_depend_on_reset(base) || expr_may_depend_on_reset(index)
        }
        AstExpr::BitSelect { base, ranges, .. } => {
            expr_may_depend_on_reset(base)
                || ranges.iter().any(|r| {
                    expr_may_depend_on_reset(&r.msb)
                        || r.lsb.as_ref().is_some_and(expr_may_depend_on_reset)
                })
        }
        AstExpr::Tuple { elements, .. } => elements.iter().any(expr_may_depend_on_reset),
        AstExpr::StructLit { target, fields, .. } => {
            target.as_deref().is_some_and(expr_may_depend_on_reset)
                || fields
                    .iter()
                    .any(|f| f.value.as_ref().is_some_and(expr_may_depend_on_reset))
        }
        AstExpr::Block(b) => block_may_depend_on_reset(b),
        AstExpr::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            let mut cur_cond = cond.as_ref();
            let mut cur_then = then_branch.as_ref();
            let mut cur_else = else_branch.as_deref();
            loop {
                if expr_may_depend_on_reset(cur_cond) || expr_may_depend_on_reset(cur_then) {
                    return true;
                }
                let Some(eb) = cur_else else {
                    return false;
                };
                if let AstExpr::If {
                    cond: next_c,
                    then_branch: next_t,
                    else_branch: next_e,
                    ..
                } = eb
                {
                    cur_cond = next_c;
                    cur_then = next_t;
                    cur_else = next_e.as_deref();
                } else {
                    return expr_may_depend_on_reset(eb);
                }
            }
        }
        AstExpr::Case {
            scrutinee, arms, ..
        } => {
            expr_may_depend_on_reset(scrutinee)
                || arms.iter().any(|a| expr_may_depend_on_reset(&a.body))
        }
        AstExpr::Match {
            scrutinee, arms, ..
        } => {
            expr_may_depend_on_reset(scrutinee)
                || arms.iter().any(|a| expr_may_depend_on_reset(&a.body))
        }
        AstExpr::Lambda { body, .. } | AstExpr::LogicFn { body, .. } => {
            expr_may_depend_on_reset(body)
        }
        AstExpr::Number { .. } | AstExpr::BitString { .. } | AstExpr::Error(_) => false,
    }
}

/// Whether a clock or timing argument is on a gated clock (part of the specialization key).
fn arg_is_gated(arg: &CallArg) -> bool {
    match arg {
        CallArg::Clock(c) => c.gated,
        CallArg::Timing(t) => t.clock().is_some_and(|c| c.gated),
        _ => false,
    }
}

/// The reset of each clock argument, and just their kinds (part of the specialization key).
/// Below `@top`, resets are active high.
#[inline(never)]
#[allow(clippy::type_complexity)]
fn arg_resets(
    args: &[CallArg],
    is_top: bool,
) -> (Vec<Option<(neo_ir::IrResetKind, bool)>>, Vec<Option<neo_ir::IrResetKind>>) {
    let resets: Vec<Option<(neo_ir::IrResetKind, bool)>> = args
        .iter()
        .map(|a| match a {
            CallArg::Clock(c) => c.reset.map(|(kind, low)| (kind, low && is_top)),
            CallArg::Timing(t) => t
                .clock()
                .and_then(|c| c.reset)
                .map(|(kind, low)| (kind, low && is_top)),
            _ => None,
        })
        .collect();
    let kinds = resets.iter().map(|r| r.map(|(k, _)| k)).collect();
    (resets, kinds)
}

/// Name of a module specialization: concrete arguments, then the reset kind of each clock
/// parameter if any clock has a reset.
#[inline(never)]
fn spec_name(
    source_name: &str,
    decl: &neo_syntax::ModuleDecl,
    non_timing_args: &[ConcreteArg],
    reset_kinds: &[Option<neo_ir::IrResetKind>],
    arg_gated: &[bool],
) -> String {
    let mut suffix: Vec<String> = non_timing_args.iter().map(ConcreteArg::mangle).collect();
    // Gated clock parameters: `gated_<param>` for each (§4.6 of the clocks spec, enable mode).
    suffix.extend(
        decl.params
            .params
            .iter()
            .zip(arg_gated)
            .filter(|(_, g)| **g)
            .map(|(p, _)| format!("gated_{}", p.name.name)),
    );
    if reset_kinds.iter().any(Option::is_some) {
        suffix.extend(decl.params.params.iter().zip(reset_kinds).filter_map(|(p, r)| {
            match p.ty.name.as_str() {
                "Clock" | "Timing" => Some(
                    match r {
                        Some(neo_ir::IrResetKind::Sync) => "sync",
                        Some(neo_ir::IrResetKind::Async) => "async",
                        None => "noreset",
                    }
                    .to_string(),
                ),
                _ => None,
            }
        }));
    }
    if suffix.is_empty() {
        source_name.to_string()
    } else {
        format!("{source_name}_{}", suffix.join("_"))
    }
}
