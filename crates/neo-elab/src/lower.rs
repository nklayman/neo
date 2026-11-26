use std::collections::HashMap;

use neo_diag::{FileId, Span};
use neo_ir::{
    BitConst, CaseItem, ClockEdge, Expr, InterfaceFieldPort, InterfacePortMeta, LValue, ModuleId,
    PortDir, SignalId, SignalKind, Stmt,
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
    AssignTarget, Builtin, CallArg, ConcreteArg, ElabType, HwExpr, InterfaceFieldVal,
    InterfaceInstVal, ModuleInstVal, ModulePortInfo, Scope, Val,
};
use crate::{ElaboratedIfaceMeta, ElaboratedModMeta, Elaborator};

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
    ) -> ModuleId {
        let non_timing_args: Vec<ConcreteArg> = args.iter().filter_map(CallArg::to_concrete).collect();
        let cache_key = (file_id, item_idx, non_timing_args.clone());

        if let Some(&existing_id) = self.spec_cache.get(&cache_key) {
            if is_top && !self.top_modules.contains(&existing_id) {
                self.top_modules.push(existing_id);
                if let Some(m) = self.modules.iter_mut().find(|m| m.id == existing_id) {
                    m.is_top = true;
                }
            }
            return existing_id;
        }

        let TopLevelItem::Module(decl) = self.get_item(file_id, item_idx) else {
            self.emit_error("elab_not_a_module", span, "Expected a module declaration.");
            return ModuleId(0);
        };

        let source_name = decl.name.name.clone();
        let mangled_name = if is_top {
            self.alloc_module_name(&source_name, true)
        } else if non_timing_args.is_empty() {
            self.alloc_module_name(&source_name, false)
        } else {
            let suffix: Vec<String> = non_timing_args.iter().map(ConcreteArg::mangle).collect();
            let raw = format!("{source_name}_{}", suffix.join("_"));
            self.alloc_module_name(&raw, false)
        };

        let mod_id = self.alloc_module_id();
        self.spec_cache.insert(cache_key, mod_id);
        if is_top {
            self.top_modules.push(mod_id);
        }

        let mut builder = ModuleBuilder::new(mod_id, mangled_name, source_name, is_top);
        let mut mod_scope = self.file_scopes[&file_id].child();
        mod_scope.insert("connect", Val::Builtin(Builtin::Connect));

        for (param, arg) in decl.params.params.iter().zip(args.iter()) {
            self.validate_param_arg(&param.name.name, &param.ty.name, arg, span);
            mod_scope.insert(param.name.name.clone(), arg.to_val());
        }

        let mut meta_ports: Vec<(String, bool, ElabType)> = Vec::new();
        let mut meta_ifaces: Vec<ElaboratedIfaceMeta> = Vec::new();

        // 1. Elaborate module IO (scalar ports & flattened interfaces).
        for io in &decl.io {
            match io {
                ModuleIo::Port {
                    is_output,
                    name,
                    ty,
                    ..
                } => {
                    let Some(lty) =
                        self.eval_logic_type_opt(ty.as_ref(), &mod_scope, Some(&mut builder))
                    else {
                        continue;
                    };
                    let dir = if *is_output {
                        PortDir::Output
                    } else {
                        PortDir::Input
                    };
                    let sig_id = builder.add_port(&name.name, dir, lty.to_hw_type());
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
                    meta_ports.push((name.name.clone(), *is_output, lty));
                }
                ModuleIo::Interface {
                    is_consumer,
                    name,
                    ty,
                    ..
                } => {
                    let Val::InterfaceRef(iref) =
                        self.eval_expr(ty, &mod_scope, None, Some(&mut builder))
                    else {
                        continue;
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
                        meta_fields.push((f.name.clone(), f.is_output, f.ty.clone(), flat_name));
                    }

                    builder.add_interface_meta(InterfacePortMeta {
                        name: name.name.clone(),
                        interface_type: iref.iface_type.clone(),
                        fields: ir_fields,
                    });
                    mod_scope.insert(
                        name.name.clone(),
                        Val::InterfaceInst(InterfaceInstVal {
                            name: name.name.clone(),
                            is_consumer: *is_consumer,
                            is_submodule: false,
                            fields: inst_fields,
                        }),
                    );
                    meta_ifaces.push(ElaboratedIfaceMeta {
                        name: name.name.clone(),
                        is_consumer: *is_consumer,
                        fields: meta_fields,
                    });
                }
            }
        }

        // Record metadata early so even recursive/sibling lookups see port signatures.
        self.module_meta.insert(
            mod_id,
            ElaboratedModMeta {
                ports: meta_ports,
                interfaces: meta_ifaces,
            },
        );

        // 2. Elaborate module body statements.
        for stmt in &decl.body.stmts {
            self.lower_module_stmt(stmt, &mut mod_scope, &mut builder);
        }

        let ir_mod = builder.finalize();
        self.modules.push(ir_mod);
        mod_id
    }

    fn lower_module_stmt(
        &mut self,
        stmt: &AstStmt,
        scope: &mut Scope,
        builder: &mut ModuleBuilder,
    ) {
        match stmt {
            AstStmt::LogicDecl {
                name, ty, init, ..
            } => {
                let Some(lty) = self.eval_logic_type_opt(ty.as_ref(), scope, Some(builder)) else {
                    return;
                };
                let sig_id = builder.add_signal(&name.name, SignalKind::Wire, lty.to_hw_type());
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
                self.lower_logic_stmt_expr(body, scope, LogicMode::Comb, None, 0, builder, &mut stmts);
                builder.push_comb_block(None, stmts);
            }

            AstStmt::Seq { clock, body, span } => {
                let clk_sig = match clock {
                    None => builder.ensure_default_clock(),
                    Some(clk_ident) => match scope.lookup(&clk_ident.name) {
                        Some(Val::HwExpr(HwExpr {
                            expr: Expr::Signal { id, .. },
                            ..
                        })) => *id,
                        _ => {
                            self.emit_error(
                                "elab_invalid_clock",
                                clk_ident.span,
                                format!("Clock `{}` does not resolve to a clock signal.", clk_ident.name),
                            );
                            return;
                        }
                    },
                };
                let _ = span;
                let mut stmts = Vec::new();
                self.lower_logic_stmt_expr(body, scope, LogicMode::Seq, None, 0, builder, &mut stmts);
                builder.push_seq_block(None, clk_sig, ClockEdge::Posedge, stmts);
            }

            AstStmt::ModInst { name, expr, .. } => {
                if let Val::ModuleSpec(child_id) =
                    self.eval_expr(expr, scope, None, Some(builder))
                {
                    let inst_val = self.instantiate_child_module(&name.name, child_id, builder);
                    scope.insert(name.name.clone(), Val::ModuleInst(inst_val));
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

    fn instantiate_child_module(
        &self,
        inst_name: &str,
        child_id: ModuleId,
        builder: &mut ModuleBuilder,
    ) -> ModuleInstVal {
        let meta = &self.module_meta[&child_id];
        let mut connections: Vec<(String, SignalId)> = Vec::new();
        let mut ports = HashMap::new();
        let mut interfaces = HashMap::new();

        // Auto-connect `__defaultClock` only if the elaborated child module requires one.
        let child_has_default_clock = self
            .modules
            .iter()
            .find(|m| m.id == child_id)
            .is_some_and(|m| m.ports.iter().any(|p| p.is_default_clock));
        if child_has_default_clock {
            let parent_clk = builder.ensure_default_clock();
            connections.push(("__defaultClock".to_string(), parent_clk));
        }

        for (pname, is_output, ty) in &meta.ports {
            let wire_name = format!("{inst_name}_{pname}");
            let wire_id = builder.add_signal(&wire_name, SignalKind::Wire, ty.to_hw_type());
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
            for (fname, f_is_output, fty, flat_port_name) in &iface.fields {
                let wire_name = format!("{inst_name}_{flat_port_name}");
                let wire_id = builder.add_signal(&wire_name, SignalKind::Wire, fty.to_hw_type());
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
                    name, ty, init, ..
                } => {
                    if let Some(lty) = self.eval_logic_type_opt(ty.as_ref(), &child, Some(builder))
                    {
                        let sig_id =
                            builder.add_signal(&name.name, SignalKind::Wire, lty.to_hw_type());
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
    ) {
        match expr {
            AstExpr::Error(_) => {}

            AstExpr::Paren { expr, .. } => {
                self.lower_logic_stmt_expr(expr, scope, mode, ret, branch_depth, builder, out_stmts)
            }

            AstExpr::Assign { lhs, rhs, .. } => {
                let Some(lhs_hw) = self.eval_hw(lhs, scope, None, Some(builder)) else {
                    return;
                };
                let Some(target) = lhs_hw.lvalue else {
                    return;
                };
                // Q9: if we are in `seq` and writing a `seq`-local wire, route combinational!
                if mode == LogicMode::Seq
                    && target.signal_ids().iter().all(|id| builder.is_seq_local(*id))
                {
                    let mut comb_stmts = Vec::new();
                    self.lower_logic_stmt_expr(
                        rhs,
                        scope,
                        LogicMode::Comb,
                        Some((&target, &lhs_hw.ty)),
                        0,
                        builder,
                        &mut comb_stmts,
                    );
                    if comb_stmts.len() == 1
                        && let Stmt::Assign { lhs, rhs } = &comb_stmts[0]
                    {
                        builder.push_assign(lhs.clone(), rhs.clone());
                    } else {
                        builder.push_comb_block(None, comb_stmts);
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
                );
            }

            AstExpr::Block(block) => {
                let mut child = scope.child();
                for stmt in &block.stmts {
                    match stmt {
                        AstStmt::Let { name, expr, .. } => {
                            let v = self.eval_expr(expr, &child, None, Some(builder));
                            child.insert(name.name.clone(), v);
                        }
                        AstStmt::LogicDecl {
                            name, ty, init, ..
                        } => {
                            let Some(lty) =
                                self.eval_logic_type_opt(ty.as_ref(), &child, Some(builder))
                            else {
                                continue;
                            };
                            let sig_id =
                                builder.add_signal(&name.name, SignalKind::Wire, lty.to_hw_type());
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

                            if let Some(init_expr) = init {
                                if mode == LogicMode::Seq || branch_depth > 0 {
                                    // Emit unconditionally as a combinational wire (Q9 for seq,
                                    // latch-free for nested comb branches).
                                    let mut init_stmts = Vec::new();
                                    self.lower_logic_stmt_expr(
                                        init_expr,
                                        &child,
                                        LogicMode::Comb,
                                        Some((&target, &lty)),
                                        0,
                                        builder,
                                        &mut init_stmts,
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
                            );
                        }
                    }
                    Val::HwExpr(cond_hw) => {
                        let mut then_stmts = Vec::new();
                        self.lower_logic_stmt_expr(
                            then_branch,
                            scope,
                            mode,
                            ret,
                            branch_depth + 1,
                            builder,
                            &mut then_stmts,
                        );
                        let mut else_stmts = Vec::new();
                        if let Some(eb) = else_branch {
                            self.lower_logic_stmt_expr(
                                eb,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut else_stmts,
                            );
                        }
                        if !then_stmts.is_empty() || !else_stmts.is_empty() {
                            out_stmts.push(Stmt::If {
                                cond: cond_hw.expr,
                                then_stmts,
                                else_stmts,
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
                        );
                    }
                    return;
                }

                let mut items = Vec::new();
                let mut default = Vec::new();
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
                            );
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
                            self.lower_logic_stmt_expr(
                                &arm.body,
                                scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut arm_stmts,
                            );
                            items.push(CaseItem {
                                patterns: vec![pat_bits],
                                stmts: arm_stmts,
                            });
                        }
                    }
                }
                if !items.is_empty() || !default.is_empty() {
                    out_stmts.push(Stmt::Case {
                        scrutinee: scr_hw.expr,
                        unique: false,
                        items,
                        default,
                    });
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
                        );
                    }
                    return;
                }

                let tag_expr = make_slice(scr_hw.expr.clone(), tag_width - 1, 0);
                let mut items = Vec::new();
                let mut default = Vec::new();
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
                            );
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
                            self.lower_logic_stmt_expr(
                                &arm.body,
                                &arm_scope,
                                mode,
                                ret,
                                branch_depth + 1,
                                builder,
                                &mut arm_stmts,
                            );
                            items.push(CaseItem {
                                patterns: vec![BitConst::from_u64(*tag, tag_width)],
                                stmts: arm_stmts,
                            });
                        }
                    }
                }
                if !items.is_empty() || !default.is_empty() {
                    out_stmts.push(Stmt::Case {
                        scrutinee: tag_expr,
                        unique: false,
                        items,
                        default,
                    });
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
                self.lower_logic_stmt_expr(
                    &lfn.body,
                    &call_scope,
                    mode,
                    ret,
                    branch_depth,
                    builder,
                    out_stmts,
                );
            }

            _ => {
                let Some((target, expected_ty)) = ret else {
                    return;
                };
                if let Some(rhs_hw) = self.eval_hw(expr, scope, Some(expected_ty), Some(builder)) {
                    emit_assign_target_to_stmts(builder, target, rhs_hw.expr, out_stmts);
                }
            }
        }
    }
}
