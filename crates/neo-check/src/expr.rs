use std::collections::{HashMap, HashSet};

use neo_diag::{Diagnostic, Span};
use neo_syntax::{
    BlockExpr, CasePattern, Expr, FieldName, MatchPattern, ModuleIo, Operator, Stmt,
};
use neo_z3::{BoolExpr, IntExpr, Validity};

use crate::assign::AssignTracker;
use crate::checker::Checker;
use crate::module::LogicMode;
use crate::scope::Scope;
use crate::timing::{ClockDomain, TimingAssign, TimingVal};
use crate::types::{
    AssignPath, AssignRoot, AssignStep, BoolMethodKind, BuiltinKind, DeclKind, LambdaInfo,
    LogicFnInfo, LogicFnParam, LogicTy, LogicValInfo, MetaVal, ModuleOrigin, TagPaths,
    UIntMethodKind, ValueMethodKind, failing_cond_assignable_to, failing_cond_join_logic_ty,
    is_assignable_to, join_logic_ty,
};

pub(crate) const MAX_EXPR_DEPTH: usize = 256;

#[derive(Debug, Default)]
pub(crate) struct CaseCheckState {
    pub has_wildcard: bool,
    pub wildcard_span: Option<Span>,
    pub seen_consts: HashMap<u128, Span>,
    pub masks: Vec<(u128, u128, Span)>,
    pub nonliteral: Option<Span>,
    pub nontrailing: bool,
    pub duplicate: Option<Span>,
}

pub(crate) struct MatchVariantInfo {
    pub name: String,
    pub payload: Option<LogicTy>,
    pub def_span: Option<Span>,
}

/// Unified result of checking an `if` condition across expression and statement contexts.
pub(crate) enum ResolvedIfCond {
    ConstBool(bool),
    SymbolicBool(BoolExpr),
    Logic {
        val: Box<LogicValInfo>,
        reads: Vec<AssignPath>,
    },
    Invalid,
}

impl Checker<'_> {
    /// Evaluates an expression in value/compile-time position with an optional expected logic type.
    pub(crate) fn eval_expr(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            self.emit_error(
                "max_expression_depth_exceeded",
                expr.span(),
                format!(
                    "Expression nesting depth exceeded maximum limit of {MAX_EXPR_DEPTH}."
                ),
            );
            return MetaVal::Invalid;
        }
        self.expr_depth += 1;
        // Bypass `eval_expr_inner`'s large match frame on calls so deep recursion hits
        // `MAX_EXPR_DEPTH` cleanly in debug builds.
        let val = match expr {
            Expr::Call { callee, args, span } => {
                self.eval_call_expr(callee, args, *span, scope, expected_ty)
            }
            _ => self.eval_expr_inner(expr, scope, expected_ty),
        };
        self.expr_depth -= 1;
        if !self.logic_ctx.in_assign_lhs
            && !self.logic_ctx.in_projection_base
            && let MetaVal::LogicVal(ref lv) = val
        {
            self.record_hardware_read(lv, expr.span());
        }
        self.record_dot_target(expr.span(), &val);
        val
    }

    #[inline(never)]
    fn eval_expr_inner(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        match expr {
            Expr::Error(_) => MetaVal::Invalid,

            Expr::NamedArg { span, .. } => {
                self.emit_error(
                    "unexpected_named_argument",
                    *span,
                    "Named arguments are only allowed in `Reg(...)`, CDC builtins (`Synchronize`, `UnsafeCross`, `GraySync`, `HandshakeSync`, `AsyncFifo`), `c.divide(...)`, and `@top` clock parameters.",
                );
                MetaVal::Invalid
            }

            Expr::Paren { expr, .. } => self.eval_expr(expr, scope, expected_ty),

            Expr::Ident(ident) => self.eval_ident(ident, scope),

            Expr::Number { value, width, span } => {
                self.eval_number(*value, width.as_deref(), *span, scope, expected_ty)
            }

            Expr::BitString { value, span } => self.eval_bit_string(value, *span),

            Expr::Tuple { elements, span } => {
                self.eval_tuple(elements, *span, scope, expected_ty)
            }

            Expr::Lambda { params, body, span } => {
                self.eval_lambda(params, body, *span, scope)
            }

            Expr::LogicFn {
                assigns,
                inputs,
                output,
                body,
                span,
            } => self.eval_logic_fn(assigns, inputs, output.as_deref(), body, *span, scope),

            Expr::StructLit {
                target,
                fields,
                span,
            } => self.eval_struct_lit(target.as_deref(), fields, *span, scope, expected_ty),

            Expr::FieldAccess { base, field, span } => {
                self.eval_field_access(base.as_deref(), field, *span, scope, expected_ty)
            }

            Expr::Index { base, index, span } => self.eval_index(base, index, *span, scope),

            Expr::BitSelect { base, ranges, span } => {
                self.eval_bit_select(base, ranges, *span, scope)
            }

            Expr::Call { callee, args, span } => {
                self.eval_call_expr(callee, args, *span, scope, expected_ty)
            }

            Expr::LogicCall { callee, args, span } => {
                self.eval_logic_call_expr(callee, args, *span, scope)
            }

            Expr::Unary { op, operand, span } => self.eval_unary(*op, operand, *span, scope),

            Expr::Binary { .. } => self.eval_binary_chain(expr, scope),

            Expr::Ternary {
                cond,
                then_expr,
                else_expr,
                span,
            } => self.eval_ternary(cond, then_expr, else_expr, *span, scope, expected_ty),

            Expr::Block(block) => self.eval_block_expr(block, scope, expected_ty),

            Expr::If {
                cond,
                then_branch,
                else_branch,
                span,
                ..
            } => self.eval_if_expr(
                cond,
                then_branch,
                else_branch.as_deref(),
                *span,
                scope,
                expected_ty,
            ),

            Expr::Case {
                scrutinee,
                arms,
                span,
            } => self.eval_case_expr(scrutinee, arms, *span, scope, expected_ty),

            Expr::Match {
                scrutinee,
                arms,
                span,
            } => self.eval_match_expr(scrutinee, arms, *span, scope, expected_ty),

            Expr::Assign { span, .. } => {
                self.emit_error(
                    "unexpected_assignment",
                    *span,
                    "Assignment expression is only allowed inside `assign`, `comb`, or `seq`.",
                );
                MetaVal::Invalid
            }

            Expr::Range {
                start,
                end,
                inclusive,
                ..
            } => self.eval_range_expr(start, end, *inclusive, scope),
        }
    }

    fn eval_range_expr(
        &mut self,
        start: &Expr,
        end: &Expr,
        inclusive: bool,
        scope: &Scope,
    ) -> MetaVal {
        let start_val = match self.eval_expr(start, scope, None) {
            MetaVal::UInt(n) => Some(n),
            MetaVal::Invalid => None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    start.span(),
                    format!("Range start must be `UInt`, got `{}`.", other.kind_name()),
                );
                None
            }
        };
        let end_val = match self.eval_expr(end, scope, None) {
            MetaVal::UInt(n) => Some(n),
            MetaVal::Invalid => None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    end.span(),
                    format!("Range end must be `UInt`, got `{}`.", other.kind_name()),
                );
                None
            }
        };
        match (start_val, end_val) {
            (Some(s), Some(e)) => MetaVal::Range(crate::types::RangeInfo {
                start: s,
                end: e,
                inclusive,
            }),
            _ => MetaVal::Invalid,
        }
    }

    #[inline(never)]
    fn eval_ident(&mut self, ident: &neo_syntax::Ident, scope: &Scope) -> MetaVal {
        let Some(binding) = scope.lookup(&ident.name) else {
            self.emit_error(
                "unknown_identifier",
                ident.span,
                format!("Could not find identifier `{}`.", ident.name),
            );
            return MetaVal::Invalid;
        };
        if let Some(def_span) = binding.def_span {
            self.record_ref(ident.span, def_span);
        }
        let mut val = binding.val.clone();
        // Reading a `match` payload binding reads the matched value's payload.
        if !self.logic_ctx.in_assign_lhs
            && let MetaVal::LogicVal(lv) = &val
            && let Some(reads) = lv.payload_reads.clone()
        {
            for r in reads.iter() {
                self.record_ctrl_read(r.clone());
            }
        }
        // Record resolved top-level declaration reference in HIR unconditionally.
        let resolved_decl_id = match &val {
            MetaVal::DeclRef(id) => Some(*id),
            MetaVal::LogicType(
                LogicTy::Enum(id) | LogicTy::Struct { decl: id, .. } | LogicTy::Union { decl: id, .. },
            ) => Some(*id),
            _ => None,
        };
        if let Some(decl_id) = resolved_decl_id
            && let Some(origin) = self.hir.decls.get(&decl_id).cloned()
        {
            self.hir
                .record_resolution(ident.span, crate::hir::HirResolution::DeclRef(origin));
        }
        // Resolve 0-param interfaces lazily on lookup so forward references work cleanly.
        if let MetaVal::DeclRef(decl_id) = val
            && self.decls.get(decl_id).kind == DeclKind::Interface
            && self.get_interface_decl(decl_id).params.params.is_empty()
        {
            let resolved = self.instantiate_interface_ref(decl_id, &[], ident.span);
            if let MetaVal::InterfaceRef(ref iref) = resolved {
                self.record_interface_ref_hover(ident.span, iref);
            }
            return resolved;
        }
        if !self.logic_ctx.in_assign_lhs
            && let MetaVal::LogicVal(ref mut lv) = val
        {
            self.check_seq_read_clock(lv, ident.span);
        }
        self.record_meta_val_hover(ident.span, &ident.name, &val);
        val
    }

    #[inline(never)]
    fn eval_bit_string(&mut self, value: &str, span: Span) -> MetaVal {
        if !value.chars().all(|c| matches!(c, '0' | '1')) {
            self.emit_error(
                "invalid_bit_string",
                span,
                format!(
                    "Bit string `\"{value}\"` may only contain characters `0` and `1` (strict 2-state logic)."
                ),
            );
            return MetaVal::Invalid;
        }
        let const_val = if value.is_empty() {
            Some(0u128)
        } else if value.len() <= 128 {
            u128::from_str_radix(value, 2).ok()
        } else {
            None
        };
        let mut info = LogicValInfo::rvalue(
            LogicTy::Bits(self.ctx.int_val(value.len() as i64)),
            TimingVal::Constant,
        );
        info.const_val = const_val;
        MetaVal::LogicVal(info)
    }

    #[inline(never)]
    fn eval_tuple(
        &mut self,
        elements: &[Expr],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let expected_elems = match expected_ty {
            Some(LogicTy::Tuple(v)) if v.len() == elements.len() => Some(v.as_slice()),
            _ => None,
        };
        let mut elem_tys = Vec::with_capacity(elements.len());
        let mut tag_only = TagPaths::default();
        let mut timing = TimingVal::Constant;
        let mut ok = true;
        for (i, el) in elements.iter().enumerate() {
            let hint = expected_elems.map(|v| &v[i]);
            match self.eval_expr(el, scope, hint) {
                MetaVal::LogicVal(v) => {
                    timing = self.join_timings(&timing, &v.timing, span);
                    elem_tys.push(v.ty);
                    tag_only.add_field(&i.to_string(), &v.tag_only);
                }
                MetaVal::Invalid => ok = false,
                other => {
                    self.emit_error(
                        "type_mismatch",
                        el.span(),
                        format!(
                            "Tuple elements must be logic values, got `{}`.",
                            other.kind_name()
                        ),
                    );
                    ok = false;
                }
            }
        }
        if !ok {
            return MetaVal::Invalid;
        }
        MetaVal::LogicVal(LogicValInfo::rvalue(LogicTy::Tuple(elem_tys), timing).with_tags(tag_only))
    }

    #[inline(never)]
    fn eval_lambda(
        &self,
        params: &[neo_syntax::Ident],
        body: &Expr,
        span: Span,
        scope: &Scope,
    ) -> MetaVal {
        MetaVal::Lambda(LambdaInfo {
            params: params.to_vec(),
            body: Box::new(body.clone()),
            captured_scope: scope.clone(),
            def_span: span,
        })
    }

    #[inline(never)]
    fn eval_call_expr(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        // Forward `expected_ty` when calling a leading-dot variant constructor like `.B(42#32)`.
        let callee_hint = matches!(callee, Expr::FieldAccess { base: None, .. })
            .then_some(expected_ty)
            .flatten();
        let callee_val = self.eval_expr(callee, scope, callee_hint);
        self.eval_call(callee_val, args, span, scope)
    }

    fn eval_number(
        &mut self,
        value: u128,
        width: Option<&Expr>,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let Some(w_expr) = width else {
            // Q4: Bare `0`/`1` under expected logic type hint infers `Bits(1)` (or `Int(1)`).
            if (value == 0 || value == 1)
                && let Some(exp) = expected_ty
                && !matches!(exp, LogicTy::Invalid)
            {
                let one = self.ctx.int_val(1);
                let ty = match exp {
                    LogicTy::Int(w)
                        if self.solver.check_int_eq(w, &one) == Validity::Valid =>
                    {
                        LogicTy::Int(one)
                    }
                    _ => LogicTy::Bits(one),
                };
                return MetaVal::LogicVal(LogicValInfo::rvalue_const(ty, value));
            }
            return MetaVal::UInt(self.ctx.int_val_u128(value));
        };

        let w = match self.eval_expr(w_expr, scope, None) {
            MetaVal::UInt(w) => w,
            MetaVal::Invalid => return MetaVal::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    w_expr.span(),
                    format!(
                        "Constant width must be `UInt`, but got `{}`.",
                        other.kind_name()
                    ),
                );
                return MetaVal::Invalid;
            }
        };

        let concrete_w = w.as_i64();
        if !concrete_w.is_some_and(|cw| cw >= 0) {
            let zero = self.ctx.int_val(0);
            if !self.require_valid(
                &w.ge(&zero),
                w_expr.span(),
                "argument_invariant_error",
                || format!("Constant width `{w}` must be non-negative (>= 0)."),
            ) {
                return MetaVal::Invalid;
            }
        }

        let req_bits = if value == 0 {
            0
        } else {
            (128 - value.leading_zeros()) as i64
        };
        if req_bits > 0 && !concrete_w.is_some_and(|cw| cw >= req_bits) {
            self.warn_if_truncated(value, req_bits, &w, span);
        }

        let masked = match concrete_w {
            Some(0) => 0,
            Some(cw) if cw > 0 && cw < 128 => value & ((1u128 << cw) - 1),
            _ => value,
        };
        MetaVal::LogicVal(LogicValInfo::rvalue_const(LogicTy::Int(w), masked))
    }

    #[inline(never)]
    fn eval_call(
        &mut self,
        callee: MetaVal,
        args: &[Expr],
        span: Span,
        scope: &Scope,
    ) -> MetaVal {
        match callee {
            MetaVal::Invalid => MetaVal::Invalid,
            MetaVal::BuiltinFn(kind) => self.eval_builtin_call(kind, args, span, scope),
            MetaVal::DeclRef(decl_id) => self.instantiate_decl_call(decl_id, args, span, scope),
            MetaVal::Lambda(lambda) => self.eval_lambda_call(lambda, args, span, scope),
            MetaVal::LogicVal(mut info) if info.is_zero_payload_variant_ctor => {
                if !args.is_empty() {
                    self.emit_error(
                        "argument_count_mismatch",
                        span,
                        format!(
                            "Payload-less union variant expects 0 arguments, but got {}.",
                            args.len()
                        ),
                    );
                    return MetaVal::Invalid;
                }
                info.is_zero_payload_variant_ctor = false;
                MetaVal::LogicVal(info)
            }
            other => {
                self.emit_error(
                    "not_callable",
                    span,
                    format!("Value of kind `{}` is not callable.", other.kind_name()),
                );
                MetaVal::Invalid
            }
        }
    }

    #[inline(never)]
    fn eval_lambda_call(
        &mut self,
        lambda: LambdaInfo,
        args: &[Expr],
        span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if args.len() != lambda.params.len() {
            self.emit_error(
                "argument_count_mismatch",
                span,
                format!(
                    "Lambda expects {} argument(s), but got {}.",
                    lambda.params.len(),
                    args.len()
                ),
            );
            return MetaVal::Invalid;
        }
        let mut call_scope = lambda.captured_scope.child();
        for (param, arg_expr) in lambda.params.iter().zip(args.iter()) {
            let arg_val = self.eval_expr(arg_expr, scope, None);
            call_scope.insert(param.name.clone(), arg_val, Some(param.span));
        }
        self.eval_expr(&lambda.body, &call_scope, None)
    }

    fn eval_struct_lit(
        &mut self,
        target: Option<&Expr>,
        fields: &[neo_syntax::StructLitField],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let struct_ty = if let Some(target_expr) = target {
            match self.eval_expr(target_expr, scope, None) {
                MetaVal::LogicType(ty @ LogicTy::Struct { .. }) => ty,
                MetaVal::Invalid => return MetaVal::Invalid,
                other => {
                    self.emit_error(
                        "type_mismatch",
                        target_expr.span(),
                        format!(
                            "Struct literal target must be a `struct` type, got `{}`.",
                            other.kind_name()
                        ),
                    );
                    return MetaVal::Invalid;
                }
            }
        } else {
            match expected_ty {
                Some(ty @ LogicTy::Struct { .. }) => ty.clone(),
                Some(LogicTy::Invalid) => return MetaVal::Invalid,
                _ => {
                    self.emit_error(
                        "cannot_infer",
                        span,
                        "Cannot infer struct type for `.{ ... }` literal; specify the struct type explicitly.",
                    );
                    return MetaVal::Invalid;
                }
            }
        };

        let LogicTy::Struct { decl, ref args } = struct_ty else {
            unreachable!();
        };
        let Some(decl_fields) = self.instantiate_struct_fields(decl, args) else {
            return MetaVal::Invalid;
        };

        let mut seen: HashSet<&str> = HashSet::with_capacity(fields.len());
        let mut timing = TimingVal::Constant;

        let mut tag_only = TagPaths::default();
        for lit_field in fields {
            let fname = lit_field.name.name.as_str();
            if !seen.insert(fname) {
                self.emit_error(
                    "duplicate_field",
                    lit_field.name.span,
                    format!("Duplicate field `{fname}` in struct literal."),
                );
                continue;
            }
            let Some((_, expected_field_ty, def_span)) =
                decl_fields.iter().find(|(n, _, _)| n == fname)
            else {
                let sname = &self.decls.get(decl).name;
                self.emit_error(
                    "unknown_field",
                    lit_field.name.span,
                    format!("Struct `{sname}` has no field named `{fname}`."),
                );
                continue;
            };
            self.record_ref(lit_field.name.span, *def_span);
            self.record_hover_with(lit_field.name.span, |this| {
                let fty_str = this.format_ty(expected_field_ty);
                let width_suffix = this
                    .compute_bit_width_silent(expected_field_ty)
                    .map(|w| format!(", width: {w}"))
                    .unwrap_or_default();
                let sname = &this.decls.get(decl).name;
                (
                    format!("{fname}: {fty_str}"),
                    format!("field of struct {sname}{width_suffix}"),
                )
            });

            let val = if let Some(ref val_expr) = lit_field.value {
                self.eval_expr(val_expr, scope, Some(expected_field_ty))
            } else {
                // Shorthand `.{ a, b }` looks up identifier `a` in scope.
                self.eval_expr(&Expr::Ident(lit_field.name.clone()), scope, Some(expected_field_ty))
            };

            match val {
                MetaVal::LogicVal(v) => {
                    let v_span = lit_field
                        .value
                        .as_ref()
                        .map_or(lit_field.name.span, Expr::span);
                    self.check_logic_assignable(&v.ty, expected_field_ty, v_span);
                    tag_only.add_field(fname, &v.tag_only);
                    timing = self.join_timings(&timing, &v.timing, span);
                }
                MetaVal::Invalid => {}
                other => {
                    self.emit_error(
                        "type_mismatch",
                        lit_field.span,
                        format!(
                            "Field `{fname}` expects a logic value, got `{}`.",
                            other.kind_name()
                        ),
                    );
                }
            }
        }

        let missing: Vec<&str> = decl_fields
            .iter()
            .filter(|(n, _, _)| !seen.contains(n.as_str()))
            .map(|(n, _, _)| n.as_str())
            .collect();
        if !missing.is_empty() {
            let sname = &self.decls.get(decl).name;
            self.emit_error(
                "missing_struct_fields",
                span,
                format!(
                    "Missing field(s) in `{sname}` literal: {}.",
                    missing.join(", ")
                ),
            );
        }

        MetaVal::LogicVal(LogicValInfo::rvalue(struct_ty, timing).with_tags(tag_only))
    }

    fn eval_field_access(
        &mut self,
        base: Option<&Expr>,
        field: &FieldName,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        // Leading-dot shorthand: `.Variant`
        let Some(base_expr) = base else {
            let FieldName::Named(ident) = field else {
                self.emit_error(
                    "cannot_infer",
                    span,
                    "Leading-dot access requires a variant identifier.",
                );
                return MetaVal::Invalid;
            };
            let Some(exp) = expected_ty else {
                self.emit_error(
                    "cannot_infer",
                    span,
                    format!(
                        "Cannot infer type for `.{}`; provide the type name explicitly.",
                        ident.name
                    ),
                );
                return MetaVal::Invalid;
            };
            return self.resolve_type_variant(exp, ident);
        };

        let eval_base = |this: &mut Self| {
            this.with_projection_base(true, |this| this.eval_expr(base_expr, scope, None))
        };
        let decode = matches!(field, FieldName::Named(id) if id.name == "oneHot");
        let (base_val, mut reads) = if decode {
            self.collect_ctrl_reads(eval_base)
        } else {
            (eval_base(self), Vec::new())
        };
        if decode
            && let MetaVal::LogicVal(v) = &base_val
            && matches!(v.ty, LogicTy::Bits(_) | LogicTy::Int(_))
        {
            if let Some(p) = v.effective_path() {
                reads.push((
                    crate::types::CtrlRead {
                        fields: p.fields(),
                        root: p.root.clone(),
                        guarded: false,
                        is_union: false,
                    },
                    false,
                ));
            }
            self.record_decision(
                &reads,
                crate::context::DecisionKind::Address,
                base_expr.span(),
            );
        }
        match base_val {
            MetaVal::Invalid => MetaVal::Invalid,

            MetaVal::LogicType(ty) => {
                let FieldName::Named(ident) = field else {
                    self.emit_error(
                        "unknown_field",
                        field.span(),
                        "Numeric field access is not valid on a `LogicType`.",
                    );
                    return MetaVal::Invalid;
                };
                if ident.name == "width" {
                    return match self.compute_bit_width(&ty) {
                        Some(w) => {
                            self.record_hover_with(ident.span, |_| {
                                ("width: UInt", format!("bit width = {w}"))
                            });
                            MetaVal::UInt(w)
                        }
                        None => MetaVal::Invalid,
                    };
                }
                self.resolve_type_variant(&ty, ident)
            }

            MetaVal::UInt(n) => {
                let FieldName::Named(ident) = field else {
                    self.emit_error(
                        "unknown_field",
                        field.span(),
                        "Numeric field access is not valid on `UInt`.",
                    );
                    return MetaVal::Invalid;
                };
                match ident.name.as_str() {
                    "toBits" => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::UIntMethod {
                            value: n,
                            method: UIntMethodKind::ToBits,
                        });
                        self.record_meta_val_hover(ident.span, &ident.name, &m);
                        m
                    }
                    "toInt" => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::UIntMethod {
                            value: n,
                            method: UIntMethodKind::ToInt,
                        });
                        self.record_meta_val_hover(ident.span, &ident.name, &m);
                        m
                    }
                    other => {
                        self.emit_error(
                            "unknown_field",
                            ident.span,
                            format!("`UInt` has no method or property named `{other}`."),
                        );
                        MetaVal::Invalid
                    }
                }
            }

            MetaVal::Bool(b) => {
                let FieldName::Named(ident) = field else {
                    self.emit_error(
                        "unknown_field",
                        field.span(),
                        "Numeric field access is not valid on `Bool`.",
                    );
                    return MetaVal::Invalid;
                };
                match ident.name.as_str() {
                    "toBits" => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::BoolMethod {
                            value: b,
                            method: BoolMethodKind::ToBits,
                        });
                        self.record_meta_val_hover(ident.span, &ident.name, &m);
                        m
                    }
                    other => {
                        self.emit_error(
                            "unknown_field",
                            ident.span,
                            format!("`Bool` has no method or property named `{other}`."),
                        );
                        MetaVal::Invalid
                    }
                }
            }

            MetaVal::Timing(t) => {
                let FieldName::Named(ident) = field else {
                    self.emit_error(
                        "unknown_field",
                        field.span(),
                        "Numeric field access is not valid on `Timing`.",
                    );
                    return MetaVal::Invalid;
                };
                match ident.name.as_str() {
                    "clock" => match t.clock_domain() {
                        Some(clock) => {
                            let m = MetaVal::Clock(clock.clone());
                            self.record_meta_val_hover(ident.span, &ident.name, &m);
                            m
                        }
                        None => MetaVal::Invalid,
                    },
                    "on" => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::TimingOn { timing: t });
                        self.record_meta_val_hover(ident.span, &ident.name, &m);
                        m
                    }
                    other => {
                        self.emit_error(
                            "unknown_field",
                            ident.span,
                            format!(
                                "`Timing` has no property or method named `{other}`. Did you mean `clock` or `on`?"
                            ),
                        );
                        MetaVal::Invalid
                    }
                }
            }

            MetaVal::Clock(clock) => {
                let name = match field {
                    FieldName::Named(ident) => ident.name.clone(),
                    FieldName::Index(i, _) => i.to_string(),
                };
                match (&clock, name.as_str()) {
                    (ClockDomain::Clock { has_reset, .. }, "hasReset") => {
                        let m = MetaVal::Bool(has_reset.clone());
                        if let FieldName::Named(ident) = field {
                            self.record_meta_val_hover(ident.span, &ident.name, &m);
                        }
                        m
                    }
                    (ClockDomain::Any, "hasReset") => MetaVal::Invalid,
                    (_, "divide") => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::ClockDivide { clock });
                        if let FieldName::Named(ident) = field {
                            self.record_meta_val_hover(ident.span, &ident.name, &m);
                        }
                        m
                    }
                    (_, "gate") => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::ClockGate { clock });
                        if let FieldName::Named(ident) = field {
                            self.record_meta_val_hover(ident.span, &ident.name, &m);
                        }
                        m
                    }
                    (_, "withResetFrom") => {
                        let m = MetaVal::BuiltinFn(BuiltinKind::ClockWithResetFrom { clock });
                        if let FieldName::Named(ident) = field {
                            self.record_meta_val_hover(ident.span, &ident.name, &m);
                        }
                        m
                    }
                    _ => {
                        self.emit_error(
                            "unknown_field",
                            field.span(),
                            format!("`Clock` has no property or method named `{name}`. Did you mean `hasReset`, `divide`, `gate`, or `withResetFrom`?"),
                        );
                        MetaVal::Invalid
                    }
                }
            }

            MetaVal::ModuleInst(inst) => {
                let FieldName::Named(ident) = field else {
                    self.emit_error(
                        "unknown_field",
                        field.span(),
                        "Module instances do not support numeric field access.",
                    );
                    return MetaVal::Invalid;
                };
                if let Some(port) = inst.ports.get(&ident.name) {
                    self.record_ref(ident.span, port.def_span);
                    // On a submodule instance, inputs are assignable and outputs are read-only.
                    return self.finish_member_access(
                        port.ty.clone(),
                        port.timing.clone(),
                        AssignPath::submodule_port(
                            inst.inst_id,
                            inst.inst_name.clone(),
                            port.name.clone(),
                        ),
                        !port.is_output,
                        port.is_output,
                        ident.span,
                    );
                }
                if let Some((clk, def_span)) = inst.clock_outputs.get(&ident.name) {
                    self.record_ref(ident.span, *def_span);
                    let res = MetaVal::Clock(clk.clone());
                    self.record_meta_val_hover(ident.span, &ident.name, &res);
                    self.record_dot_target(ident.span, &res);
                    return res;
                }
                if let Some(intf) = inst.interfaces.get(&ident.name) {
                    self.record_ref(ident.span, intf.def_span);
                    let res = MetaVal::InterfaceInst(intf.clone());
                    self.record_meta_val_hover(ident.span, &ident.name, &res);
                    return res;
                }
                let mname = match &inst.origin {
                    ModuleOrigin::Decl(d) => self.decls.get(*d).name.as_str(),
                    ModuleOrigin::Builtin(name) => *name,
                };
                self.emit_error(
                    "unknown_field",
                    ident.span,
                    format!("Module `{mname}` has no port or interface named `{}`.", ident.name),
                );
                MetaVal::Invalid
            }

            MetaVal::InterfaceInst(intf) => {
                let FieldName::Named(ident) = field else {
                    self.emit_error(
                        "unknown_field",
                        field.span(),
                        "Interfaces do not support numeric field access.",
                    );
                    return MetaVal::Invalid;
                };
                let Some(finfo) = intf.fields.get(&ident.name) else {
                    self.emit_error(
                        "unknown_field",
                        ident.span,
                        format!(
                            "Interface `{}` has no field named `{}`.",
                            intf.inst_name, ident.name
                        ),
                    );
                    return MetaVal::Invalid;
                };
                self.record_ref(ident.span, finfo.span);
                let assignable = intf.field_is_assignable(finfo);
                self.finish_member_access(
                    finfo.ty.clone(),
                    finfo.timing.clone(),
                    AssignPath::interface_field(
                        intf.inst_id,
                        intf.inst_name.clone(),
                        finfo.name.clone(),
                    ),
                    assignable,
                    finfo.is_output,
                    ident.span,
                )
            }

            MetaVal::LogicVal(val) => {
                let base_path = val.effective_path().cloned();
                let base_is_assignable = val.assign_path.is_some();
                let base_timing = val.timing.clone();
                let res = self.eval_logic_val_field_access(val, field, span);
                if !self.logic_ctx.in_assign_lhs
                    && !matches!(&res, MetaVal::LogicVal(rv) if rv.effective_path().is_some())
                    && let Some(ref p) = base_path
                {
                    let is_union = matches!(
                        &res,
                        MetaVal::BuiltinFn(BuiltinKind::LogicValMethod {
                            receiver,
                            method: ValueMethodKind::Select,
                        }) if matches!(
                            &receiver.ty,
                            LogicTy::Array { elem, .. } if crate::regs::ty_can_carry_tag(elem)
                        )
                    );
                    self.record_ctrl_read(crate::types::CtrlRead {
                        fields: p.fields(),
                        root: p.root.clone(),
                        guarded: false,
                        is_union,
                    });
                    self.record_hardware_read_parts(p, base_is_assignable, &base_timing, span);
                }
                res
            }

            other => {
                self.emit_error(
                    "unknown_field",
                    field.span(),
                    format!("Cannot access field on value of kind `{}`.", other.kind_name()),
                );
                MetaVal::Invalid
            }
        }
    }

    fn finish_member_access(
        &mut self,
        ty: LogicTy,
        timing: TimingVal,
        path: AssignPath,
        assignable: bool,
        is_output: bool,
        span: Span,
    ) -> MetaVal {
        let mut info = if assignable {
            LogicValInfo::assignable(ty, timing, path)
        } else {
            LogicValInfo::rvalue_with_path(ty, timing, path)
        };
        if !self.logic_ctx.in_assign_lhs {
            self.check_seq_read_clock(&mut info, span);
        }
        self.record_hover_with(span, |this| {
            let dir = if is_output { "output" } else { "input" };
            let name = info
                .effective_path()
                .map_or_else(String::new, AssignPath::display_name);
            let ty_str = this.format_ty(&info.ty);
            let detail = this.format_logic_val_detail(&info.ty, &info.timing);
            (format!("{dir} {name}: {ty_str}"), detail)
        });
        MetaVal::LogicVal(info)
    }

    fn resolve_type_variant(&mut self, ty: &LogicTy, ident: &neo_syntax::Ident) -> MetaVal {
        match ty {
            LogicTy::Invalid => MetaVal::Invalid,
            LogicTy::Enum(decl_id) => {
                let enum_decl = self.get_enum_decl(*decl_id);
                if let Some(v) = enum_decl.variants.iter().find(|v| v.name.name == ident.name) {
                    self.record_ref(ident.span, v.name.span);
                    if let Some(origin) = self.hir.decls.get(decl_id).cloned() {
                        self.hir.record_resolution(
                            ident.span,
                            crate::hir::HirResolution::EnumVariant {
                                decl: origin,
                                variant_name: v.name.name.clone(),
                                value: v.value as u64,
                            },
                        );
                    }
                    self.record_hover_with(ident.span, |_| {
                        (
                            format!(
                                "{}.{}: {}",
                                enum_decl.name.name, v.name.name, enum_decl.name.name
                            ),
                            format!("enum variant = {}, timing: Constant", v.value),
                        )
                    });
                    MetaVal::LogicVal(LogicValInfo::rvalue_const(LogicTy::Enum(*decl_id), v.value))
                } else {
                    self.emit_error(
                        "unknown_variant",
                        ident.span,
                        format!(
                            "Enum `{}` has no variant named `{}`.",
                            enum_decl.name.name, ident.name
                        ),
                    );
                    MetaVal::Invalid
                }
            }
            LogicTy::Union { decl, args } => {
                let Some(variants) = self.instantiate_union_variants(*decl, args) else {
                    return MetaVal::Invalid;
                };
                let Some((tag_idx, (_, payload, def_span))) = variants
                    .into_iter()
                    .enumerate()
                    .find(|(_, (n, _, _))| n == &ident.name)
                else {
                    let uname = &self.decls.get(*decl).name;
                    self.emit_error(
                        "unknown_variant",
                        ident.span,
                        format!("Union `{uname}` has no variant named `{}`.", ident.name),
                    );
                    return MetaVal::Invalid;
                };
                self.record_ref(ident.span, def_span);
                if let Some(origin) = self.hir.decls.get(decl).cloned() {
                    self.hir.record_resolution(
                        ident.span,
                        crate::hir::HirResolution::UnionVariant {
                            decl: origin,
                            variant_name: ident.name.clone(),
                            tag: tag_idx as u32,
                            has_payload: payload.is_some(),
                        },
                    );
                }
                match payload {
                    Some(payload_ty) => {
                        self.record_hover_with(ident.span, |this| {
                            let union_str = this.format_ty(ty);
                            let pty_str = this.format_ty(&payload_ty);
                            (
                                format!("{union_str}.{}({pty_str})", ident.name),
                                "union variant constructor",
                            )
                        });
                        MetaVal::BuiltinFn(BuiltinKind::UnionVariantCtor {
                            union_ty: ty.clone(),
                            variant_name: ident.name.clone(),
                            payload_ty,
                        })
                    }
                    None => {
                        self.record_hover_with(ident.span, |this| {
                            let union_str = this.format_ty(ty);
                            (
                                format!("{union_str}.{}", ident.name),
                                "unit union variant, timing: Constant",
                            )
                        });
                        MetaVal::LogicVal(LogicValInfo::zero_payload_variant(ty.clone()))
                    }
                }
            }
            LogicTy::Option(inner) => match ident.name.as_str() {
                "Valid" => {
                    self.record_hover_with(ident.span, |this| {
                        let inner_str = this.format_ty(inner);
                        (
                            format!("Option.Valid({inner_str})"),
                            "Option variant constructor",
                        )
                    });
                    MetaVal::BuiltinFn(BuiltinKind::UnionVariantCtor {
                        union_ty: ty.clone(),
                        variant_name: "Valid".to_string(),
                        payload_ty: (**inner).clone(),
                    })
                }
                "Invalid" => {
                    self.record_hover_with(ident.span, |this| {
                        let opt_str = this.format_ty(ty);
                        (
                            format!("{opt_str}.Invalid"),
                            "Option unit variant, timing: Constant",
                        )
                    });
                    MetaVal::LogicVal(LogicValInfo::zero_payload_variant(ty.clone()))
                }
                other => {
                    self.emit_error(
                        "unknown_variant",
                        ident.span,
                        format!("`Option` has no variant named `{other}` (expected `Valid` or `Invalid`)."),
                    );
                    MetaVal::Invalid
                }
            },
            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "unknown_field",
                    ident.span,
                    format!("Type `{tname}` has no property or variant named `{}`.", ident.name),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_logic_val_field_access(
        &mut self,
        val: LogicValInfo,
        field: &FieldName,
        _span: Span,
    ) -> MetaVal {
        // Tuple index access: `.0`, `.1`, ...
        if let FieldName::Index(idx, idx_span) = field {
            return match val.ty {
                LogicTy::Tuple(ref elems) => {
                    let Some(elem_ty) = elems.get(*idx as usize) else {
                        self.emit_error(
                            "index_out_of_bounds",
                            *idx_span,
                            format!(
                                "Tuple index `.{idx}` is out of bounds for tuple of length {}.",
                                elems.len()
                            ),
                        );
                        return MetaVal::Invalid;
                    };
                    let mut info = LogicValInfo::rvalue(elem_ty.clone(), val.timing.clone());
                    info.tag_only = val.tag_only.field(&idx.to_string());
                    info.assign_path = val.assign_path.map(|p| p.push(AssignStep::TupleIndex(*idx)));
                    info.read_path = val.read_path.map(|p| p.push(AssignStep::TupleIndex(*idx)));
                    info.is_seq_local = val.is_seq_local;
                    self.record_hover_with(*idx_span, |this| {
                        let elem_str = this.format_ty(&info.ty);
                        let detail = this.format_logic_val_detail(&info.ty, &info.timing);
                        (format!(".{idx}: {elem_str}"), detail)
                    });
                    MetaVal::LogicVal(info)
                }
                LogicTy::Invalid => MetaVal::Invalid,
                other => {
                    let tname = self.format_ty(&other);
                    self.emit_error(
                        "unknown_field",
                        *idx_span,
                        format!("Numeric tuple index `.{idx}` is not valid on `{tname}`."),
                    );
                    MetaVal::Invalid
                }
            };
        }

        let FieldName::Named(ident) = field else {
            unreachable!();
        };

        let method = if let Some(op) = val
            .ty
            .receiver()
            .and_then(|ty| neo_syntax::operations::Operation::lookup(&ident.name, ty))
        {
            Some(ValueMethodKind::Operation(op))
        } else if ident.name == "castTo" {
            Some(ValueMethodKind::CastTo)
        } else {
            match (&val.ty, ident.name.as_str()) {
                (LogicTy::Bits(_) | LogicTy::Int(_), "repeat") => Some(ValueMethodKind::Repeat),
                (LogicTy::Bits(_) | LogicTy::Int(_), "zextend") => Some(ValueMethodKind::ZExtend),
                (LogicTy::Bits(_) | LogicTy::Int(_), "asInt") => Some(ValueMethodKind::AsInt),
                (LogicTy::Int(_), "sextend") => Some(ValueMethodKind::SExtend),
                (LogicTy::Int(_), "slt") => Some(ValueMethodKind::Slt),
                (LogicTy::Int(_), "slte") => Some(ValueMethodKind::Slte),
                (LogicTy::Int(_), "sgt") => Some(ValueMethodKind::Sgt),
                (LogicTy::Int(_), "sgte") => Some(ValueMethodKind::Sgte),
                (LogicTy::Array { .. }, "select") => Some(ValueMethodKind::Select),
                (LogicTy::Array { .. }, "map") => Some(ValueMethodKind::Map),
                _ => None,
            }
        };
        if let Some(method) = method {
            let m = MetaVal::BuiltinFn(BuiltinKind::LogicValMethod {
                receiver: Box::new(val),
                method,
            });
            self.record_meta_val_hover(ident.span, &ident.name, &m);
            return m;
        }

        match &val.ty {
            LogicTy::Invalid => MetaVal::Invalid,

            LogicTy::Bits(_) | LogicTy::Int(_) | LogicTy::Array { .. } => {
                let tname = self.format_ty(&val.ty);
                self.emit_error(
                    "unknown_field",
                    ident.span,
                    format!("Type `{tname}` has no method named `{}`.", ident.name),
                );
                MetaVal::Invalid
            }

            LogicTy::Struct { decl, args } => {
                let decl = *decl;
                let args = args.clone();
                if let Some(fields) = self.instantiate_struct_fields(decl, &args)
                    && let Some((field_idx, (_, fty, def_span))) = fields
                        .into_iter()
                        .enumerate()
                        .find(|(_, (n, _, _))| n == &ident.name)
                {
                    self.record_ref(ident.span, def_span);
                    if let Some(origin) = self.hir.decls.get(&decl).cloned() {
                        self.hir.record_resolution(
                            ident.span,
                            crate::hir::HirResolution::StructField {
                                decl: origin,
                                field_name: ident.name.clone(),
                                field_index: field_idx,
                            },
                        );
                    }
                    let mut info = LogicValInfo::rvalue(fty, val.timing.clone());
                    info.tag_only = val.tag_only.field(&ident.name);
                    info.assign_path = val
                        .assign_path
                        .map(|p| p.push(AssignStep::Field(ident.name.clone())));
                    info.read_path = val
                        .read_path
                        .map(|p| p.push(AssignStep::Field(ident.name.clone())));
                    info.is_seq_local = val.is_seq_local;
                    self.record_hover_with(ident.span, |this| {
                        let fty_str = this.format_ty(&info.ty);
                        let detail = this.format_logic_val_detail(&info.ty, &info.timing);
                        (format!("{}: {fty_str}", ident.name), detail)
                    });
                    return MetaVal::LogicVal(info);
                }

                // Check struct getters (read-only: `assign_path = None`).
                if let Some((gty, def_span)) =
                    self.instantiate_struct_getter(decl, &args, &ident.name)
                {
                    self.record_ref(ident.span, def_span);
                    if self.active_getters.contains(&(decl, ident.name.clone())) {
                        self.emit_error(
                            "recursive_getter",
                            ident.span,
                            format!(
                                "Recursive getter access detected for `{}.{}`.",
                                self.decls.get(decl).name,
                                ident.name
                            ),
                        );
                        return MetaVal::Invalid;
                    }
                    let info = LogicValInfo::rvalue(gty, val.timing);
                    self.record_hover_with(ident.span, |this| {
                        let gty_str = this.format_ty(&info.ty);
                        let detail = this.format_logic_val_detail(&info.ty, &info.timing);
                        (format!("get {}: {gty_str}", ident.name), detail)
                    });
                    return MetaVal::LogicVal(info);
                }

                let sname = &self.decls.get(decl).name;
                self.emit_error(
                    "unknown_field",
                    ident.span,
                    format!("Struct `{sname}` has no field or getter named `{}`.", ident.name),
                );
                MetaVal::Invalid
            }

            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "unknown_field",
                    ident.span,
                    format!("Type `{tname}` has no field or method named `{}`.", ident.name),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_index(&mut self, base: &Expr, index: &Expr, span: Span, scope: &Scope) -> MetaVal {
        let base_res = self.with_projection_base(true, |this| this.eval_expr(base, scope, None));

        let base_val = match base_res {
            MetaVal::LogicVal(v) => v,
            MetaVal::Invalid => return MetaVal::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    base.span(),
                    format!("Cannot index into value of kind `{}`.", other.kind_name()),
                );
                return MetaVal::Invalid;
            }
        };
        let idx_res = self.with_projection_base(false, |this| {
            this.with_assign_lhs(false, |this| this.eval_expr(index, scope, None))
        });
        let idx = match idx_res {
            MetaVal::UInt(n) => n,
            MetaVal::Invalid => return MetaVal::Invalid,
            other => {
                let hint = if self.logic_ctx.in_assign_lhs {
                    "Use `array.write(address, value)` in `seq` for a decoded register write."
                } else {
                    "Use `array.select(address)` for a hardware multiplexer."
                };
                self.emit_error(
                    "type_mismatch",
                    index.span(),
                    format!(
                        "Array brackets require a compile-time `UInt`, got `{}`. {hint}",
                        other.kind_name()
                    ),
                );
                return MetaVal::Invalid;
            }
        };
        match base_val.ty {
            LogicTy::Array { elem, len } => {
                let zero = self.ctx.int_val(0);
                let in_bounds = idx.ge(&zero).and(&idx.lt(&len));
                self.require_valid(&in_bounds, span, "index_out_of_bounds", || {
                    format!("Array index `{idx}` is out of bounds for length `{len}`.")
                });
                let mut info = LogicValInfo::rvalue(*elem, base_val.timing);
                info.assign_path = base_val
                    .assign_path
                    .map(|p| p.push(AssignStep::ArrayIndex(idx.clone())));
                info.read_path = base_val
                    .read_path
                    .map(|p| p.push(AssignStep::ArrayIndex(idx)));
                info.is_seq_local = base_val.is_seq_local;
                MetaVal::LogicVal(info)
            }
            LogicTy::Invalid => MetaVal::Invalid,
            other => {
                let tname = self.format_ty(&other);
                self.emit_error(
                    "type_mismatch",
                    base.span(),
                    format!("Cannot index into non-array type `{tname}`."),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_bit_select(
        &mut self,
        base: &Expr,
        ranges: &[neo_syntax::BitRange],
        span: Span,
        scope: &Scope,
    ) -> MetaVal {
        let base_res = self.with_projection_base(true, |this| this.eval_expr(base, scope, None));

        let base_val = match base_res {
            MetaVal::LogicVal(v) => v,
            MetaVal::Invalid => return MetaVal::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    base.span(),
                    format!(
                        "Bit-select requires a `Bits` or `Int` value, got `{}`.",
                        other.kind_name()
                    ),
                );
                return MetaVal::Invalid;
            }
        };
        let (base_w, base_is_int) = match &base_val.ty {
            LogicTy::Bits(w) => (w.clone(), false),
            LogicTy::Int(w) => (w.clone(), true),
            LogicTy::Invalid => return MetaVal::Invalid,
            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "type_mismatch",
                    base.span(),
                    format!("Bit-select requires `Bits` or `Int`, got `{tname}`."),
                );
                return MetaVal::Invalid;
            }
        };
        if ranges.is_empty() {
            self.emit_error(
                "select_no_selections",
                span,
                "Bit-select expression must have at least one bit range.",
            );
            return MetaVal::Invalid;
        }

        let zero = self.ctx.int_val(0);
        let one = self.ctx.int_val(1);
        let mut total_w = self.ctx.int_val(0);
        let mut order = Vec::new();
        let mut resolved_ranges: Vec<(IntExpr, IntExpr)> = Vec::with_capacity(ranges.len());

        for range in ranges {
            let start_res = self.with_projection_base(false, |this| {
                this.with_assign_lhs(false, |this| this.eval_expr(&range.msb, scope, None))
            });
            let start = match start_res {
                MetaVal::UInt(n) => n,
                MetaVal::Invalid => return MetaVal::Invalid,
                other => {
                    self.emit_error(
                        "type_mismatch",
                        range.msb.span(),
                        format!(
                            "Bit-select index must be `UInt`, got `{}`.",
                            other.kind_name()
                        ),
                    );
                    return MetaVal::Invalid;
                }
            };
            let start_ok = start.ge(&zero).and(&start.lt(&base_w));
            self.require_valid(&start_ok, range.msb.span(), "select_out_of_bounds", || {
                format!("Bit index `{start}` is out of bounds for width `{base_w}`.")
            });

            if let Some(ref end_expr) = range.lsb {
                let end_res = self.with_projection_base(false, |this| {
                    this.with_assign_lhs(false, |this| this.eval_expr(end_expr, scope, None))
                });
                let end = match end_res {
                    MetaVal::UInt(n) => n,
                    MetaVal::Invalid => return MetaVal::Invalid,
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            end_expr.span(),
                            format!(
                                "Bit-select index must be `UInt`, got `{}`.",
                                other.kind_name()
                            ),
                        );
                        return MetaVal::Invalid;
                    }
                };
                let end_ok = end.ge(&zero).and(&end.lt(&base_w));
                self.require_valid(&end_ok, end_expr.span(), "select_out_of_bounds", || {
                    format!("Bit index `{end}` is out of bounds for width `{base_w}`.")
                });
                let start_ge_end = start.ge(&end);
                let slice_w = start_ge_end
                    .ite_int(&start.sub(&end).add(&one), &end.sub(&start).add(&one))
                    .simplify();
                total_w = total_w.add(&slice_w).simplify();
                let hi = start_ge_end.ite_int(&start, &end).simplify();
                let lo = start_ge_end.ite_int(&end, &start).simplify();
                order.push((start.clone(), end.clone()));
                resolved_ranges.push((hi, lo));
            } else {
                total_w = total_w.add(&one).simplify();
                order.push((start.clone(), start.clone()));
                resolved_ranges.push((start.clone(), start));
            }
        }

        // When used on the LHS of an assignment, ranges within a single bit-select must
        // be pairwise disjoint (e.g., reject `assign x{3:0, 1:0} = ...`).
        if self.logic_ctx.in_assign_lhs && resolved_ranges.len() > 1 {
            'overlap: for i in 0..resolved_ranges.len() {
                for j in (i + 1)..resolved_ranges.len() {
                    let (hi1, lo1) = &resolved_ranges[i];
                    let (hi2, lo2) = &resolved_ranges[j];
                    let disjoint = lo1.gt(hi2).or(&lo2.gt(hi1));
                    match self.solver.check_validity(&disjoint) {
                        Validity::Valid => {}
                        Validity::Invalid => {
                            self.emit_error_with_counterexample(
                                "multi_assignment",
                                span,
                                "Bit-select assignment target contains overlapping bit ranges.",
                                &disjoint,
                            );
                            break 'overlap;
                        }
                        Validity::Unknown => {
                            self.emit_error(
                                "solver_unknown",
                                span,
                                "Z3 could not prove that bit-select assignment ranges are disjoint.",
                            );
                            break 'overlap;
                        }
                    }
                }
            }
        }

        // Result is `Int(res_w)` iff `x` is `Int` and `res_w > 1`, else `Bits(res_w)`.
        let res_ty = if base_is_int && self.solver.check_validity(&total_w.gt(&one)) == Validity::Valid
        {
            LogicTy::Int(total_w)
        } else {
            LogicTy::Bits(total_w)
        };

        let mut info = LogicValInfo::rvalue(res_ty, base_val.timing.clone());
        let chained = base_val
            .effective_path()
            .is_some_and(|p| matches!(p.steps.last(), Some(AssignStep::BitSelect(_))));
        let projection = if !chained {
            Some(order)
        } else if let Some(base) = &base_val.bit_order {
            if let [(a, b)] = base.as_slice() {
                // In a reversed slice, projected positions count down from b.
                let map = |pos: &IntExpr| a.ge(b).ite_int(&b.add(pos), &b.sub(pos)).simplify();
                Some(order.iter().map(|(x, y)| (map(x), map(y))).collect())
            } else {
                let concrete = |parts: &[(IntExpr, IntExpr)]| {
                    parts
                        .iter()
                        .map(|(x, y)| x.as_i64().zip(y.as_i64()))
                        .collect::<Option<Vec<_>>>()
                };
                concrete(base).zip(concrete(&order)).map(|(base, sel)| {
                    compose_slices(&base, &sel)
                        .into_iter()
                        .map(|(a, b)| (self.ctx.int_val(a), self.ctx.int_val(b)))
                        .collect()
                })
            }
        } else {
            None
        };
        if chained && let Some(parts) = &projection {
            resolved_ranges = parts
                .iter()
                .map(|(a, b)| {
                    let descending = a.ge(b);
                    (
                        descending.ite_int(a, b).simplify(),
                        descending.ite_int(b, a).simplify(),
                    )
                })
                .collect();
        }
        let project = |mut path: AssignPath| {
            if chained && projection.is_some() {
                path.steps.pop();
            }
            path.push(AssignStep::BitSelect(resolved_ranges.clone()))
        };
        info.assign_path = base_val.assign_path.map(project);
        info.read_path = base_val.read_path.map(project);
        info.bit_order = projection.map(std::rc::Rc::new);
        info.is_seq_local = base_val.is_seq_local;
        MetaVal::LogicVal(info)
    }

    fn eval_unary(&mut self, op: Operator, operand: &Expr, span: Span, scope: &Scope) -> MetaVal {
        let val = self.eval_expr(operand, scope, None);
        match val {
            MetaVal::Invalid => MetaVal::Invalid,
            MetaVal::Bool(b) => {
                if op == Operator::Not {
                    MetaVal::Bool(b.not().simplify())
                } else {
                    self.emit_error(
                        "unsupported_operator",
                        span,
                        format!("Unary operator `{op}` is not supported for `Bool`."),
                    );
                    MetaVal::Invalid
                }
            }
            MetaVal::LogicVal(lv) => match &lv.ty {
                LogicTy::Bits(_) | LogicTy::Int(_) => match op {
                    Operator::BitNot => MetaVal::LogicVal(LogicValInfo::rvalue(lv.ty, lv.timing)),
                    Operator::Not | Operator::BitAnd | Operator::BitOr | Operator::BitXor => {
                        MetaVal::LogicVal(LogicValInfo::rvalue(
                            LogicTy::Bits(self.ctx.int_val(1)),
                            lv.timing,
                        ))
                    }
                    _ => {
                        let tname = self.format_ty(&lv.ty);
                        self.emit_error(
                            "unsupported_operator",
                            span,
                            format!("Unary operator `{op}` is not supported for `{tname}`."),
                        );
                        MetaVal::Invalid
                    }
                },
                LogicTy::Invalid => MetaVal::Invalid,
                other => {
                    let tname = self.format_ty(other);
                    self.emit_error(
                        "unsupported_operator",
                        span,
                        format!("Unary operator `{op}` is not supported for `{tname}`."),
                    );
                    MetaVal::Invalid
                }
            },
            other => {
                self.emit_error(
                    "unsupported_operator",
                    span,
                    format!(
                        "Unary operator `{op}` is not supported for `{}`.",
                        other.kind_name()
                    ),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_binary_chain(&mut self, root: &Expr, scope: &Scope) -> MetaVal {
        // Unroll left-associative `Expr::Binary` chains iteratively so flat expressions
        // like 1,200-term `a + a + ... + a` or `x | x | ... | x` use O(1) Rust stack depth.
        let mut steps: Vec<(Operator, &Expr, Span, Span)> = Vec::new();
        let mut cur = root;
        while let Expr::Binary { op, lhs, rhs, span } = cur {
            steps.push((*op, rhs.as_ref(), lhs.span(), *span));
            cur = lhs.as_ref();
        }

        let has_logical = steps
            .iter()
            .any(|(op, _, _, _)| matches!(op, Operator::And | Operator::Or));
        let one_bit_hint = has_logical.then(|| LogicTy::Bits(self.ctx.int_val(1)));
        let first_lhs_hint = steps
            .last()
            .and_then(|(op, _, _, _)| matches!(op, Operator::And | Operator::Or).then_some(()))
            .and(one_bit_hint.as_ref());
        let mut acc = self.eval_expr(cur, scope, first_lhs_hint);

        let total_steps = steps.len();
        for (idx, (op, rhs_expr, lhs_span, bin_span)) in steps.into_iter().rev().enumerate() {
            let rhs_hint: Option<&LogicTy> = match &acc {
                MetaVal::LogicVal(lv)
                    if matches!(
                        op,
                        Operator::Eq
                            | Operator::Ne
                            | Operator::BitAnd
                            | Operator::BitOr
                            | Operator::BitXor
                            | Operator::Plus
                            | Operator::Minus
                            | Operator::Mul
                            | Operator::Div
                            | Operator::Mod
                            | Operator::Lt
                            | Operator::Le
                            | Operator::Gt
                            | Operator::Ge
                    ) =>
                {
                    Some(&lv.ty)
                }
                MetaVal::LogicVal(_) if matches!(op, Operator::And | Operator::Or) => {
                    one_bit_hint.as_ref()
                }
                _ => None,
            };
            let rhs = self.eval_expr(rhs_expr, scope, rhs_hint);
            acc = self.apply_binary_op(op, acc, rhs, lhs_span, rhs_expr.span(), bin_span);
            if idx + 1 < total_steps {
                self.record_dot_target(bin_span, &acc);
            }
        }
        acc
    }

    fn apply_binary_op(
        &mut self,
        op: Operator,
        lhs: MetaVal,
        rhs: MetaVal,
        lhs_span: Span,
        rhs_span: Span,
        span: Span,
    ) -> MetaVal {
        match (lhs, rhs) {
            (MetaVal::Invalid, _) | (_, MetaVal::Invalid) => MetaVal::Invalid,

            // UInt binary ops (Q1: checked subtraction/div/mod; Q10: comparisons return Bool)
            (MetaVal::UInt(a), MetaVal::UInt(b)) => match op {
                Operator::Plus => MetaVal::UInt(a.add(&b).simplify()),
                Operator::Minus => {
                    if !self.require_valid(
                        &a.ge(&b),
                        span,
                        "uint_underflow",
                        || format!("`UInt` subtraction `{a} - {b}` may underflow below 0."),
                    ) {
                        return MetaVal::Invalid;
                    }
                    MetaVal::UInt(a.sub(&b).simplify())
                }
                Operator::Mul => MetaVal::UInt(a.mul(&b).simplify()),
                Operator::Div => {
                    let one = self.ctx.int_val(1);
                    if !self.require_valid(
                        &b.ge(&one),
                        rhs_span,
                        "division_by_zero",
                        || format!("Divisor `{b}` cannot be proven >= 1 (non-zero)."),
                    ) {
                        return MetaVal::Invalid;
                    }
                    MetaVal::UInt(a.div(&b).simplify())
                }
                Operator::Mod => {
                    let one = self.ctx.int_val(1);
                    if !self.require_valid(
                        &b.ge(&one),
                        rhs_span,
                        "division_by_zero",
                        || format!("Modulus divisor `{b}` cannot be proven >= 1 (non-zero)."),
                    ) {
                        return MetaVal::Invalid;
                    }
                    MetaVal::UInt(a.modulo(&b).simplify())
                }
                Operator::Lt => MetaVal::Bool(a.lt(&b).simplify()),
                Operator::Le => MetaVal::Bool(a.le(&b).simplify()),
                Operator::Gt => MetaVal::Bool(a.gt(&b).simplify()),
                Operator::Ge => MetaVal::Bool(a.ge(&b).simplify()),
                Operator::Eq => MetaVal::Bool(a.eq(&b).simplify()),
                Operator::Ne => MetaVal::Bool(a.neq(&b).simplify()),
                _ => {
                    self.emit_error(
                        "unsupported_operator",
                        span,
                        format!("Operator `{op}` is not supported between `UInt` and `UInt`."),
                    );
                    MetaVal::Invalid
                }
            },

            // Bool binary ops
            (MetaVal::Bool(a), MetaVal::Bool(b)) => match op {
                Operator::And => MetaVal::Bool(a.and(&b).simplify()),
                Operator::Or => MetaVal::Bool(a.or(&b).simplify()),
                Operator::BitXor => MetaVal::Bool(a.xor(&b).simplify()),
                Operator::Eq => MetaVal::Bool(a.eq(&b).simplify()),
                Operator::Ne => MetaVal::Bool(a.neq(&b).simplify()),
                _ => {
                    self.emit_error(
                        "unsupported_operator",
                        span,
                        format!("Operator `{op}` is not supported between `Bool` and `Bool`."),
                    );
                    MetaVal::Invalid
                }
            },

            // Timing + UInt
            (MetaVal::Timing(t), MetaVal::UInt(n)) if op == Operator::Plus => {
                MetaVal::Timing(t.add_cycles(&n, &self.ctx))
            }

            // Clock == Clock, Clock != Clock (compile-time `Bool`, e.g. in `where` clauses)
            (MetaVal::Clock(a), MetaVal::Clock(b)) if matches!(op, Operator::Eq | Operator::Ne) => {
                let eq = match (&a, &b) {
                    (
                        ClockDomain::Clock {
                            expr: ea,
                            reset_source: rs1,
                            ..
                        },
                        ClockDomain::Clock {
                            expr: eb,
                            reset_source: rs2,
                            ..
                        },
                    ) => {
                        if let (
                            ClockDomain::Clock { id: ra, .. },
                            ClockDomain::Clock { id: rb, .. },
                        ) = (a.family_root(), b.family_root())
                            && ra == rb
                            && rs1 == rs2
                            && let (Some((ka, pa)), Some((kb, pb))) = (
                                a.aligned_schedule(&self.ctx),
                                b.aligned_schedule(&self.ctx),
                            )
                        {
                            ka.eq(&kb).and(&pa.eq(&pb))
                        } else if ClockDomain::same_clock_and_reset(&a, &b) {
                            self.ctx.bool_val(true)
                        } else {
                            ea.eq(eb)
                        }
                    }
                    _ => self.ctx.bool_val(true),
                };
                if op == Operator::Eq {
                    MetaVal::Bool(eq.simplify())
                } else {
                    MetaVal::Bool(eq.not().simplify())
                }
            }

            // Hardware LogicVal binary ops
            (MetaVal::LogicVal(a), MetaVal::LogicVal(b)) => {
                self.eval_logic_binary(op, a, b, lhs_span, rhs_span, span)
            }

            (a, b) => {
                self.emit_error(
                    "unsupported_operator",
                    span,
                    format!(
                        "Operator `{op}` is not supported between `{}` and `{}`.",
                        a.kind_name(),
                        b.kind_name()
                    ),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_logic_binary(
        &mut self,
        op: Operator,
        a: LogicValInfo,
        b: LogicValInfo,
        lhs_span: Span,
        rhs_span: Span,
        span: Span,
    ) -> MetaVal {
        if matches!(a.ty, LogicTy::Invalid) || matches!(b.ty, LogicTy::Invalid) {
            return MetaVal::Invalid;
        }
        let timing = self.join_timings(&a.timing, &b.timing, span);

        match (&a.ty, &b.ty) {
            (LogicTy::Enum(d1), LogicTy::Enum(d2)) if matches!(op, Operator::Eq | Operator::Ne) => {
                if d1 != d2 {
                    let n1 = &self.decls.get(*d1).name;
                    let n2 = &self.decls.get(*d2).name;
                    self.emit_error(
                        "type_mismatch",
                        span,
                        format!("Cannot compare values of different enums `{n1}` and `{n2}`."),
                    );
                    return MetaVal::Invalid;
                }
                MetaVal::LogicVal(LogicValInfo::rvalue(
                    LogicTy::Bits(self.ctx.int_val(1)),
                    timing,
                ))
            }

            (
                LogicTy::Bits(w1) | LogicTy::Int(w1),
                LogicTy::Bits(w2) | LogicTy::Int(w2),
            ) => {
                let both_int = matches!((&a.ty, &b.ty), (LogicTy::Int(_), LogicTy::Int(_)));
                match op {
                    Operator::BitAnd | Operator::BitOr | Operator::BitXor => {
                        if self.solver.check_int_eq(w1, w2) != Validity::Valid {
                            self.require_valid(&w1.eq(w2), span, "type_mismatch", || {
                                format!(
                                    "Bitwise `{op}` requires matching widths, got `{w1}` and `{w2}`."
                                )
                            });
                        }
                        let res_ty = if both_int {
                            LogicTy::Int(w1.clone())
                        } else {
                            LogicTy::Bits(w1.clone())
                        };
                        MetaVal::LogicVal(LogicValInfo::rvalue(res_ty, timing))
                    }

                    Operator::And | Operator::Or => {
                        let one = self.ctx.int_val(1);
                        if self.solver.check_int_eq(w1, &one) != Validity::Valid {
                            self.require_valid(&w1.eq(&one), lhs_span, "type_mismatch", || {
                                format!(
                                    "Logical `{op}` requires 1-bit operands, got width `{w1}` on LHS."
                                )
                            });
                        }
                        if self.solver.check_int_eq(w2, &one) != Validity::Valid {
                            self.require_valid(&w2.eq(&one), rhs_span, "type_mismatch", || {
                                format!(
                                    "Logical `{op}` requires 1-bit operands, got width `{w2}` on RHS."
                                )
                            });
                        }
                        MetaVal::LogicVal(LogicValInfo::rvalue(LogicTy::Bits(one), timing))
                    }

                    Operator::Eq | Operator::Ne => {
                        if self.solver.check_int_eq(w1, w2) != Validity::Valid {
                            self.require_valid(&w1.eq(w2), span, "type_mismatch", || {
                                format!(
                                    "Equality `{op}` requires matching widths, got `{w1}` and `{w2}`."
                                )
                            });
                        }
                        MetaVal::LogicVal(LogicValInfo::rvalue(
                            LogicTy::Bits(self.ctx.int_val(1)),
                            timing,
                        ))
                    }

                    Operator::Shl | Operator::Shr | Operator::Sar => {
                        let res_ty = if both_int {
                            LogicTy::Int(w1.clone())
                        } else {
                            LogicTy::Bits(w1.clone())
                        };
                        MetaVal::LogicVal(LogicValInfo::rvalue(res_ty, timing))
                    }

                    Operator::Cat => {
                        let total_w = w1.add(w2).simplify();
                        let res_ty = if both_int {
                            LogicTy::Int(total_w)
                        } else {
                            LogicTy::Bits(total_w)
                        };
                        MetaVal::LogicVal(LogicValInfo::rvalue(res_ty, timing))
                    }

                    Operator::Plus
                    | Operator::Minus
                    | Operator::Mul
                    | Operator::Div
                    | Operator::Mod => {
                        if !both_int {
                            let t1 = self.format_ty(&a.ty);
                            let t2 = self.format_ty(&b.ty);
                            self.emit_error(
                                "unsupported_operator",
                                span,
                                format!(
                                    "Arithmetic `{op}` requires both operands to be `Int`, got `{t1}` and `{t2}`."
                                ),
                            );
                            return MetaVal::Invalid;
                        }
                        if self.solver.check_int_eq(w1, w2) != Validity::Valid {
                            self.require_valid(&w1.eq(w2), span, "type_mismatch", || {
                                format!(
                                    "Arithmetic `{op}` requires matching widths, got `Int({w1})` and `Int({w2})`."
                                )
                            });
                        }
                        if matches!(op, Operator::Div | Operator::Mod) && b.const_val == Some(0) {
                            self.emit_error(
                                "division_by_zero",
                                span,
                                format!("Hardware `{op}` by constant zero is not allowed."),
                            );
                            return MetaVal::Invalid;
                        }
                        MetaVal::LogicVal(LogicValInfo::rvalue(LogicTy::Int(w1.clone()), timing))
                    }

                    Operator::Lt | Operator::Le | Operator::Gt | Operator::Ge => {
                        if !both_int {
                            let t1 = self.format_ty(&a.ty);
                            let t2 = self.format_ty(&b.ty);
                            self.emit_error(
                                "unsupported_operator",
                                span,
                                format!(
                                    "Comparison `{op}` requires both operands to be `Int`, got `{t1}` and `{t2}`."
                                ),
                            );
                            return MetaVal::Invalid;
                        }
                        if self.solver.check_int_eq(w1, w2) != Validity::Valid {
                            self.require_valid(&w1.eq(w2), span, "type_mismatch", || {
                                format!(
                                    "Comparison `{op}` requires matching widths, got `Int({w1})` and `Int({w2})`."
                                )
                            });
                        }
                        MetaVal::LogicVal(LogicValInfo::rvalue(
                            LogicTy::Bits(self.ctx.int_val(1)),
                            timing,
                        ))
                    }

                    _ => {
                        let t1 = self.format_ty(&a.ty);
                        let t2 = self.format_ty(&b.ty);
                        self.emit_error(
                            "unsupported_operator",
                            span,
                            format!("Operator `{op}` is not supported between `{t1}` and `{t2}`."),
                        );
                        MetaVal::Invalid
                    }
                }
            }

            (t1, t2) => {
                let s1 = self.format_ty(t1);
                let s2 = self.format_ty(t2);
                self.emit_error(
                    "unsupported_operator",
                    span,
                    format!("Operator `{op}` is not supported between `{s1}` and `{s2}`."),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_ternary(
        &mut self,
        cond_expr: &Expr,
        then_expr: &Expr,
        else_expr: &Expr,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let one = self.ctx.int_val(1);
        let one_bit = LogicTy::Bits(one.clone());
        let (cond_res, ctrl_reads) =
            self.collect_ctrl_reads(|this| this.eval_expr(cond_expr, scope, Some(&one_bit)));
        self.record_decision(&ctrl_reads, crate::context::DecisionKind::Ternary, cond_expr.span());
        let cond_val = match cond_res {
            MetaVal::LogicVal(v) => v,
            MetaVal::Invalid => return MetaVal::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    cond_expr.span(),
                    format!(
                        "Ternary condition must be a 1-bit logic value, got `{}`.",
                        other.kind_name()
                    ),
                );
                return MetaVal::Invalid;
            }
        };
        self.require_one_bit_condition(&cond_val.ty, cond_expr.span());

        let then_val = self.eval_expr(then_expr, scope, expected_ty);
        let else_val = self.eval_expr(else_expr, scope, expected_ty);

        match (then_val, else_val) {
            (MetaVal::LogicVal(tv), MetaVal::LogicVal(ev)) => {
                let ty = self.join_branch_types(&tv.ty, &ev.ty, span);
                let t1 = self.join_timings(&cond_val.timing, &tv.timing, span);
                let timing = self.join_timings(&t1, &ev.timing, span);
                let mut result = LogicValInfo::rvalue(ty, timing);
                result.tag_only = tv.tag_only;
                result.tag_only.merge(&ev.tag_only);
                MetaVal::LogicVal(result)
            }
            (MetaVal::Invalid, _) | (_, MetaVal::Invalid) => MetaVal::Invalid,
            (t, e) => {
                self.emit_error(
                    "type_mismatch",
                    span,
                    format!(
                        "Ternary branches must be logic values, got `{}` and `{}`.",
                        t.kind_name(),
                        e.kind_name()
                    ),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_block_expr(
        &mut self,
        block: &BlockExpr,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let mut child = scope.child();
        let mut local_assigns = AssignTracker::new();
        let mut uninit_locals: Vec<(String, LogicTy, u32, Span)> = Vec::new();
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let { name, expr, .. } => {
                    let v = self.eval_let_binding(expr, name, &child);
                    if let MetaVal::Timing(ref tv) = v {
                        self.record_trigger_name(tv, &name.name);
                    }
                    self.record_meta_val_hover(name.span, &name.name, &v);
                    self.record_type_inlay_hint(name.span, &v);
                    self.record_dot_target(name.span, &v);
                    child.insert(name.name.clone(), v, Some(name.span));
                }
                Stmt::LogicDecl {
                    name,
                    timing,
                    ty,
                    init,
                    span,
                } => {
                    if let Some((sid, lty)) = self.check_logic_decl_stmt(
                        name,
                        timing,
                        ty.as_ref(),
                        init.as_ref(),
                        *span,
                        &mut child,
                        &mut local_assigns,
                        false,
                    ) && init.is_none()
                    {
                        uninit_locals.push((name.name.clone(), lty, sid, name.span));
                    }
                }
                Stmt::RegDecl { span, .. } => {
                    self.emit_error(
                        "reg_in_block",
                        *span,
                        "Registers are declared at module level (`reg x(t + 1): T;`), not inside a block.",
                    );
                }
                Stmt::Comb { span, .. } | Stmt::Seq { span, .. } | Stmt::Assign { span, .. } => {
                    self.emit_error(
                        "nested_logic_block",
                        *span,
                        "Logic blocks cannot be nested inside expressions.",
                    );
                }
                Stmt::ModInst { span, .. } => {
                    self.emit_error(
                        "invalid_statement",
                        *span,
                        "Module instantiation is only valid at module top level.",
                    );
                }
                Stmt::For { span, .. } => {
                    self.emit_error(
                        "for_in_value_block",
                        *span,
                        "`for` loops are only allowed at module level or inside `assign`, `comb`, or `seq` blocks.",
                    );
                }
                Stmt::ExprStmt { expr, .. } => {
                    self.eval_expr(expr, &child, None);
                }
            }
        }
        for (lname, lty, sid, lspan) in uninit_locals {
            let root = AssignRoot::Signal {
                id: sid,
                name: lname.clone(),
            };
            self.require_coverage(&lty, root, &local_assigns, lspan, "undriven_logic");
        }
        if let Some(ref tail) = block.tail {
            self.eval_expr(tail, &child, expected_ty)
        } else {
            MetaVal::Void
        }
    }

    /// Evaluates an `if` condition expression (shared between expression and statement forms).
    /// Evaluates a `case` pattern expression, which takes part in the `case` decision.
    fn eval_case_pattern(
        &mut self,
        pat_expr: &Expr,
        scope: &Scope,
        scrutinee_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let (v, reads) =
            self.collect_ctrl_reads(|this| this.eval_expr(pat_expr, scope, scrutinee_ty));
        self.record_decision(&reads, crate::context::DecisionKind::Case, pat_expr.span());
        v
    }

    pub(crate) fn resolve_if_condition(
        &mut self,
        cond_expr: &Expr,
        scope: &Scope,
        collect_reads: bool,
    ) -> ResolvedIfCond {
        let one_bit = LogicTy::Bits(self.ctx.int_val(1));
        let ((cond, cond_reads), ctrl_reads) = self.collect_ctrl_reads(|this| {
            if collect_reads {
                this.collect_comb_reads(|this| this.eval_expr(cond_expr, scope, Some(&one_bit)))
            } else {
                (this.eval_expr(cond_expr, scope, Some(&one_bit)), Vec::new())
            }
        });
        if matches!(cond, MetaVal::LogicVal(_)) {
            self.record_decision(&ctrl_reads, crate::context::DecisionKind::If, cond_expr.span());
        }
        match cond {
            MetaVal::Bool(b) => {
                if let Some(v) = b.as_bool() {
                    ResolvedIfCond::ConstBool(v)
                } else {
                    ResolvedIfCond::SymbolicBool(b)
                }
            }
            MetaVal::LogicVal(val) => {
                self.require_one_bit_condition(&val.ty, cond_expr.span());
                ResolvedIfCond::Logic {
                    val: Box::new(val),
                    reads: cond_reads,
                }
            }
            MetaVal::Invalid => ResolvedIfCond::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    cond_expr.span(),
                    format!(
                        "`if` condition must be a 1-bit logic value or `Bool`, got `{}`.",
                        other.kind_name()
                    ),
                );
                ResolvedIfCond::Invalid
            }
        }
    }

    /// Evaluates a `case` scrutinee expression (shared between expression and statement forms).
    pub(crate) fn resolve_case_scrutinee(
        &mut self,
        scrutinee_expr: &Expr,
        scope: &Scope,
        collect_reads: bool,
    ) -> Option<(LogicValInfo, Vec<AssignPath>)> {
        let ((scr_res, scr_reads), ctrl_reads) = self.collect_ctrl_reads(|this| {
            if collect_reads {
                this.collect_comb_reads(|this| this.eval_expr(scrutinee_expr, scope, None))
            } else {
                (this.eval_expr(scrutinee_expr, scope, None), Vec::new())
            }
        });
        self.record_decision(&ctrl_reads, crate::context::DecisionKind::Case, scrutinee_expr.span());
        match scr_res {
            MetaVal::LogicVal(v) => Some((v, scr_reads)),
            MetaVal::Invalid => None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    scrutinee_expr.span(),
                    format!(
                        "`case` scrutinee must be a logic value, got `{}`.",
                        other.kind_name()
                    ),
                );
                None
            }
        }
    }

    /// Evaluates a `match` scrutinee expression and resolves its matchable variants
    /// (shared between expression and statement forms).
    pub(crate) fn resolve_match_scrutinee(
        &mut self,
        scrutinee_expr: &Expr,
        scope: &Scope,
        collect_reads: bool,
    ) -> Option<(LogicValInfo, Vec<MatchVariantInfo>, Vec<AssignPath>)> {
        // A match observes only the tag. Record that decision here, independently
        // of outer collectors. Payload bindings replay their guarded reads on use.
        let outer = std::mem::take(&mut self.mod_ctx.ctrl.sinks);
        let ((scr_res, scr_reads), ctrl_reads) = self.collect_ctrl_reads(|this| {
            if collect_reads {
                this.collect_comb_reads(|this| this.eval_expr(scrutinee_expr, scope, None))
            } else {
                (this.eval_expr(scrutinee_expr, scope, None), Vec::new())
            }
        });
        self.mod_ctx.ctrl.sinks = outer;
        self.record_decision(
            &ctrl_reads,
            crate::context::DecisionKind::Match,
            scrutinee_expr.span(),
        );
        let scrutinee = match scr_res {
            MetaVal::LogicVal(mut v) => {
                v.payload_reads = Self::payload_reads_of(&ctrl_reads);
                v
            }
            MetaVal::Invalid => return None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    scrutinee_expr.span(),
                    format!(
                        "`match` scrutinee must be a union or `Option` logic value, got `{}`.",
                        other.kind_name()
                    ),
                );
                return None;
            }
        };
        let variants = self.get_matchable_variants(&scrutinee.ty, scrutinee_expr.span())?;
        Some((scrutinee, variants, scr_reads))
    }

    fn eval_symbolic_if_expr(
        &mut self,
        b: &BoolExpr,
        then_expr: &Expr,
        else_expr: Option<&Expr>,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let tv = self.with_solver_scope(|this| {
            this.solver.assert(b);
            this.eval_expr(then_expr, scope, expected_ty)
        });
        let Some(else_e) = else_expr else {
            return MetaVal::Void;
        };
        let ev = self.with_solver_scope(|this| {
            this.solver.assert(&b.not());
            this.eval_expr(else_e, scope, expected_ty)
        });
        match (tv, ev) {
            (MetaVal::LogicVal(t), MetaVal::LogicVal(e)) => {
                let ty = self.join_branch_types(&t.ty, &e.ty, span);
                let timing = self.join_timings(&t.timing, &e.timing, span);
                let mut result = LogicValInfo::rvalue(ty, timing);
                result.tag_only = t.tag_only;
                result.tag_only.merge(&e.tag_only);
                MetaVal::LogicVal(result)
            }
            (MetaVal::UInt(t), MetaVal::UInt(e)) => {
                MetaVal::UInt(b.ite_int(&t, &e).simplify())
            }
            (MetaVal::Bool(t), MetaVal::Bool(e)) => {
                MetaVal::Bool(b.ite_bool(&t, &e).simplify())
            }
            (MetaVal::Range(t), MetaVal::Range(e)) => {
                let one = self.ctx.int_val(1);
                let (t_end, e_end, inclusive) = if t.inclusive == e.inclusive {
                    (t.end, e.end, t.inclusive)
                } else {
                    let te = if t.inclusive { t.end.add(&one) } else { t.end };
                    let ee = if e.inclusive { e.end.add(&one) } else { e.end };
                    (te, ee, false)
                };
                MetaVal::Range(crate::types::RangeInfo {
                    start: b.ite_int(&t.start, &e.start).simplify(),
                    end: b.ite_int(&t_end, &e_end).simplify(),
                    inclusive,
                })
            }
            (MetaVal::Void, MetaVal::Void) => MetaVal::Void,
            (MetaVal::Invalid, _) | (_, MetaVal::Invalid) => MetaVal::Invalid,
            (a, c) => {
                self.emit_error(
                    "type_mismatch",
                    span,
                    format!(
                        "Incompatible `if` branch kinds `{}` and `{}`.",
                        a.kind_name(),
                        c.kind_name()
                    ),
                );
                MetaVal::Invalid
            }
        }
    }

    fn eval_if_expr(
        &mut self,
        cond_expr: &Expr,
        then_expr: &Expr,
        else_expr: Option<&Expr>,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let mut cur_cond = cond_expr;
        let mut cur_then = then_expr;
        let mut cur_else = else_expr;
        let mut cur_span = span;
        let mut hw_arms: Vec<(TimingVal, MetaVal, Span)> = Vec::new();

        let final_val = loop {
            let cond_val = match self.resolve_if_condition(cur_cond, scope, false) {
                ResolvedIfCond::ConstBool(true) => {
                    let v = self.eval_expr(cur_then, scope, expected_ty);
                    if hw_arms.is_empty() {
                        return v;
                    }
                    break v;
                }
                ResolvedIfCond::ConstBool(false) => {
                    if let Some(eb) = cur_else {
                        if let Expr::If {
                            cond,
                            then_branch,
                            else_branch,
                            span: next_span,
                            ..
                        } = eb
                        {
                            cur_cond = cond;
                            cur_then = then_branch;
                            cur_else = else_branch.as_deref();
                            cur_span = *next_span;
                            continue;
                        }
                        let v = self.eval_expr(eb, scope, expected_ty);
                        if hw_arms.is_empty() {
                            return v;
                        }
                        break v;
                    } else if hw_arms.is_empty() {
                        return MetaVal::Void;
                    } else {
                        self.emit_error(
                            "inconsistent_conditional_assignments",
                            cur_span,
                            "`if` used as a value expression must have an `else` branch.",
                        );
                        return MetaVal::Invalid;
                    }
                }
                ResolvedIfCond::SymbolicBool(b) => {
                    let v = self.eval_symbolic_if_expr(
                        &b,
                        cur_then,
                        cur_else,
                        cur_span,
                        scope,
                        expected_ty,
                    );
                    if hw_arms.is_empty() {
                        return v;
                    }
                    break v;
                }
                ResolvedIfCond::Logic { val, .. } => val,
                ResolvedIfCond::Invalid => return MetaVal::Invalid,
            };

            let Some(else_e) = cur_else else {
                self.emit_error(
                    "inconsistent_conditional_assignments",
                    cur_span,
                    "`if` used as a value expression must have an `else` branch.",
                );
                return MetaVal::Invalid;
            };

            let tv = self.eval_expr(cur_then, scope, expected_ty);
            hw_arms.push((cond_val.timing, tv, cur_span));

            if let Expr::If {
                cond,
                then_branch,
                else_branch,
                span: next_span,
                ..
            } = else_e
            {
                cur_cond = cond;
                cur_then = then_branch;
                cur_else = else_branch.as_deref();
                cur_span = *next_span;
                continue;
            }
            break self.eval_expr(else_e, scope, expected_ty);
        };

        let mut acc = final_val;
        while let Some((cond_timing, tv, arm_span)) = hw_arms.pop() {
            acc = match (tv, acc) {
                (MetaVal::LogicVal(t), MetaVal::LogicVal(e)) => {
                    let ty = self.join_branch_types(&t.ty, &e.ty, arm_span);
                    let t1 = self.join_timings(&cond_timing, &t.timing, arm_span);
                    let timing = self.join_timings(&t1, &e.timing, arm_span);
                    let mut result = LogicValInfo::rvalue(ty, timing);
                    result.tag_only = t.tag_only;
                    result.tag_only.merge(&e.tag_only);
                    MetaVal::LogicVal(result)
                }
                (MetaVal::Invalid, _) | (_, MetaVal::Invalid) => MetaVal::Invalid,
                (a, c) => {
                    self.emit_error(
                        "type_mismatch",
                        arm_span,
                        format!(
                            "`if` branches must evaluate to logic values, got `{}` and `{}`.",
                            a.kind_name(),
                            c.kind_name()
                        ),
                    );
                    MetaVal::Invalid
                }
            };
        }
        acc
    }

    fn eval_case_expr(
        &mut self,
        scrutinee_expr: &Expr,
        arms: &[neo_syntax::CaseArm],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let Some((scrutinee, _)) = self.resolve_case_scrutinee(scrutinee_expr, scope, false) else {
            return MetaVal::Invalid;
        };

        let mut case_state = CaseCheckState::default();
        let mut acc_ty: Option<LogicTy> = None;
        let mut acc_timing = scrutinee.timing.clone();
        let mut tag_only = TagPaths::default();

        for (arm_idx, arm) in arms.iter().enumerate() {
            if let Some((pat_timing, pat_span)) = self.check_case_arm_pattern(
                arm_idx,
                arms.len(),
                &arm.pattern,
                Some(&scrutinee.ty),
                scope,
                &mut case_state,
            ) {
                acc_timing = self.join_timings(&acc_timing, &pat_timing, pat_span);
            }

            match self.eval_expr(&arm.body, scope, expected_ty) {
                MetaVal::LogicVal(bv) => {
                    tag_only.merge(&bv.tag_only);
                    acc_timing = self.join_timings(&acc_timing, &bv.timing, arm.body.span());
                    acc_ty = Some(match acc_ty {
                        None => bv.ty,
                        Some(prev) => self.join_branch_types(&prev, &bv.ty, arm.body.span()),
                    });
                }
                MetaVal::Invalid => {
                    acc_ty = Some(LogicTy::Invalid);
                }
                other => {
                    self.emit_error(
                        "type_mismatch",
                        arm.body.span(),
                        format!(
                            "`case` arm must evaluate to a logic value, got `{}`.",
                            other.kind_name()
                        ),
                    );
                }
            }
        }

        if arms.is_empty() {
            self.emit_error("empty_case", span, "`case` expression must have at least one arm.");
            return MetaVal::Invalid;
        }
        self.check_case_exhaustiveness(&scrutinee.ty, &case_state, span);

        match acc_ty {
            Some(ty) => MetaVal::LogicVal(LogicValInfo::rvalue(ty, acc_timing).with_tags(tag_only)),
            None => MetaVal::Invalid,
        }
    }

    pub(crate) fn check_case_arm_pattern(
        &mut self,
        arm_idx: usize,
        total_arms: usize,
        pattern: &CasePattern,
        scrutinee_ty: Option<&LogicTy>,
        scope: &Scope,
        state: &mut CaseCheckState,
    ) -> Option<(TimingVal, Span)> {
        match pattern {
            CasePattern::Wildcard(ws) => {
                if state.has_wildcard {
                    self.emit_error(
                        "multiple_default_cases",
                        *ws,
                        "Only one wildcard `_` arm is allowed in a `case`.",
                    );
                } else {
                    state.has_wildcard = true;
                    state.wildcard_span = Some(*ws);
                    if arm_idx + 1 < total_arms {
                        state.nontrailing = true;
                        self.emit_warning(
                            "non_trailing_wildcard",
                            *ws,
                            "Wildcard `_` arm should be the last arm in a `case`.",
                        );
                    }
                }
                None
            }
            CasePattern::Expr(Expr::BitString { value, span }) if value.contains('?') => {
                let w = match scrutinee_ty {
                    Some(LogicTy::Bits(w) | LogicTy::Int(w)) => w,
                    None | Some(LogicTy::Invalid) => return None,
                    Some(_) => {
                        self.emit_error(
                            "invalid_case_mask",
                            *span,
                            "Masked patterns require Bits or Int.",
                        );
                        return None;
                    }
                };
                if value.len() > 128 || !value.bytes().all(|c| matches!(c, b'0' | b'1' | b'?')) {
                    self.emit_error(
                        "invalid_case_mask",
                        *span,
                        "Masked literals accept up to 128 characters of 0, 1 or ?.",
                    );
                    return None;
                }
                if !self.require_valid(
                    &w.eq(&self.ctx.int_val(value.len() as i64)),
                    *span,
                    "type_mismatch",
                    || format!("Masked pattern must be `{w}` bits wide."),
                ) {
                    return None;
                }
                let (mask, bits) = value.bytes().fold((0u128, 0u128), |(m, b), c| {
                    (
                        (m << 1) | u128::from(c != b'?'),
                        (b << 1) | u128::from(c == b'1'),
                    )
                });
                if let Some(prev) = state
                    .masks
                    .iter()
                    .find(|(m, v, _)| (v ^ bits) & m & mask == 0)
                    .map(|t| t.2)
                    .or_else(|| {
                        state
                            .seen_consts
                            .iter()
                            .find(|(v, _)| (**v ^ bits) & mask == 0)
                            .map(|(_, s)| *s)
                    })
                {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "overlapping_case_pattern",
                            *span,
                            "Masked case patterns overlap.",
                        )
                        .with_related(prev, "first pattern here"),
                    );
                }
                state.masks.push((mask, bits, *span));
                None
            }
            CasePattern::Expr(pat_expr) => {
                match self.eval_case_pattern(pat_expr, scope, scrutinee_ty) {
                    MetaVal::LogicVal(pv) => {
                        if let Some(sty) = scrutinee_ty {
                            self.check_logic_assignable(&pv.ty, sty, pat_expr.span());
                        }
                        if pv.const_val.is_none() {
                            state.nonliteral = Some(pat_expr.span());
                        }
                        if let Some(cval) = pv.const_val {
                            if let Some((_, _, prev)) =
                                state.masks.iter().find(|(m, v, _)| (v ^ cval) & m == 0)
                            {
                                self.diagnostics.push(
                                    Diagnostic::error(
                                        "overlapping_case_pattern",
                                        pat_expr.span(),
                                        "Case value overlaps a masked pattern.",
                                    )
                                    .with_related(*prev, "first pattern here"),
                                );
                            }
                            if let Some(&prev_span) = state.seen_consts.get(&cval) {
                                state.duplicate = Some(pat_expr.span());
                                let val_desc = match scrutinee_ty {
                                    Some(LogicTy::Enum(decl_id)) => self
                                        .get_enum_decl(*decl_id)
                                        .variants
                                        .iter()
                                        .find(|v| v.value == cval)
                                        .map(|v| v.name.name.clone())
                                        .unwrap_or_else(|| cval.to_string()),
                                    _ => cval.to_string(),
                                };
                                self.diagnostics.push(
                                    Diagnostic::warning(
                                        "duplicate_case_arm",
                                        pat_expr.span(),
                                        format!("Duplicate `case` arm for value `{val_desc}`."),
                                    )
                                    .with_related(prev_span, "first matched here"),
                                );
                            } else {
                                state.seen_consts.insert(cval, pat_expr.span());
                            }
                        }
                        Some((pv.timing, pat_expr.span()))
                    }
                    MetaVal::Invalid => None,
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            pat_expr.span(),
                            format!(
                                "`case` pattern must be a logic value, got `{}`.",
                                other.kind_name()
                            ),
                        );
                        None
                    }
                }
            },
        }
    }

    pub(crate) fn check_case_exhaustiveness(
        &mut self,
        scrutinee_ty: &LogicTy,
        state: &CaseCheckState,
        case_span: Span,
    ) {
        if !state.masks.is_empty() {
            if let Some(s) = state.nonliteral {
                self.emit_error(
                    "invalid_case_mask",
                    s,
                    "A masked case requires constant patterns.",
                );
            }
            if let Some(s) = state.duplicate {
                self.emit_error(
                    "overlapping_case_pattern",
                    s,
                    "A masked case requires disjoint patterns.",
                );
            }
            if !state.has_wildcard || state.nontrailing {
                self.emit_error(
                    "non_exhaustive_case",
                    case_span,
                    "A masked case requires a final `_` arm.",
                );
            }
            return;
        }
        match scrutinee_ty {
            LogicTy::Invalid => {}
            LogicTy::Enum(decl_id) => {
                let enum_decl = self.get_enum_decl(*decl_id);
                let missing: Vec<&str> = enum_decl
                    .variants
                    .iter()
                    .filter(|v| !state.seen_consts.contains_key(&v.value))
                    .map(|v| v.name.name.as_str())
                    .collect();
                if missing.is_empty() {
                    if let Some(ws) = state.wildcard_span {
                        self.emit_warning(
                            "unreachable_wildcard",
                            ws,
                            format!(
                                "Unreachable wildcard `_` arm: all variants of enum `{}` are already covered.",
                                enum_decl.name.name
                            ),
                        );
                    }
                } else if !state.has_wildcard {
                    self.emit_error(
                        "non_exhaustive_case",
                        case_span,
                        format!(
                            "Non-exhaustive `case` on enum `{}`: missing variant(s) {}.",
                            enum_decl.name.name,
                            missing.join(", ")
                        ),
                    );
                }
            }
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                if let Some(cw) = w.as_i64()
                    && (0..=8).contains(&cw)
                {
                    let total = 1u128 << cw;
                    let missing_count = (0..total)
                        .filter(|v| !state.seen_consts.contains_key(v))
                        .count();
                    let tname = self.format_ty(scrutinee_ty);
                    if missing_count == 0 {
                        if let Some(ws) = state.wildcard_span {
                            self.emit_warning(
                                "unreachable_wildcard",
                                ws,
                                format!(
                                    "Unreachable wildcard `_` arm: all {total} possible value(s) of `{tname}` are already covered."
                                ),
                            );
                        }
                    } else if !state.has_wildcard {
                        self.emit_error(
                            "non_exhaustive_case",
                            case_span,
                            format!(
                                "Non-exhaustive `case` on `{tname}`: {missing_count} of {total} possible value(s) are not covered (add missing arms or a `_` wildcard)."
                            ),
                        );
                    }
                } else if !state.has_wildcard {
                    let tname = self.format_ty(scrutinee_ty);
                    self.emit_error(
                        "non_exhaustive_case",
                        case_span,
                        format!(
                            "Non-exhaustive `case` on `{tname}`: a wildcard `_` arm is required."
                        ),
                    );
                }
            }
            other => {
                if !state.has_wildcard {
                    let tname = self.format_ty(other);
                    self.emit_error(
                        "non_exhaustive_case",
                        case_span,
                        format!(
                            "Non-exhaustive `case` on `{tname}`: a wildcard `_` arm is required."
                        ),
                    );
                }
            }
        }
    }

    fn eval_match_expr(
        &mut self,
        scrutinee_expr: &Expr,
        arms: &[neo_syntax::MatchArm],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&LogicTy>,
    ) -> MetaVal {
        let Some((scrutinee, variants, _)) =
            self.resolve_match_scrutinee(scrutinee_expr, scope, false)
        else {
            return MetaVal::Invalid;
        };

        let mut covered = HashSet::new();
        let mut has_wildcard = false;
        let mut acc_ty: Option<LogicTy> = None;
        let mut acc_timing = scrutinee.timing.clone();
        let mut tag_only = TagPaths::default();

        for arm in arms {
            let arm_scope = self.bind_match_pattern(
                &arm.pattern,
                &variants,
                &scrutinee,
                scope,
                &mut covered,
                &mut has_wildcard,
            );
            match self.eval_expr(&arm.body, &arm_scope, expected_ty) {
                MetaVal::LogicVal(bv) => {
                    tag_only.merge(&bv.tag_only);
                    acc_timing = self.join_timings(&acc_timing, &bv.timing, arm.body.span());
                    acc_ty = Some(match acc_ty {
                        None => bv.ty,
                        Some(prev) => self.join_branch_types(&prev, &bv.ty, arm.body.span()),
                    });
                }
                MetaVal::Invalid => {
                    acc_ty = Some(LogicTy::Invalid);
                }
                other => {
                    self.emit_error(
                        "type_mismatch",
                        arm.body.span(),
                        format!(
                            "`match` arm must evaluate to a logic value, got `{}`.",
                            other.kind_name()
                        ),
                    );
                }
            }
        }

        self.check_match_exhaustiveness(&variants, &covered, has_wildcard, span);

        match acc_ty {
            Some(ty) => MetaVal::LogicVal(LogicValInfo::rvalue(ty, acc_timing).with_tags(tag_only)),
            None => MetaVal::Invalid,
        }
    }

    pub(crate) fn get_matchable_variants(
        &mut self,
        ty: &LogicTy,
        span: Span,
    ) -> Option<Vec<MatchVariantInfo>> {
        match ty {
            LogicTy::Union { decl, args } => {
                let vs = self.instantiate_union_variants(*decl, args)?;
                Some(
                    vs.into_iter()
                        .map(|(name, payload, s)| MatchVariantInfo {
                            name,
                            payload,
                            def_span: Some(s),
                        })
                        .collect(),
                )
            }
            LogicTy::Option(inner) => Some(vec![
                MatchVariantInfo {
                    name: "Invalid".to_string(),
                    payload: None,
                    def_span: None,
                },
                MatchVariantInfo {
                    name: "Valid".to_string(),
                    payload: Some((**inner).clone()),
                    def_span: None,
                },
            ]),
            LogicTy::Invalid => None,
            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "type_mismatch",
                    span,
                    format!("`match` requires a `union` or `Option` type, got `{tname}`."),
                );
                None
            }
        }
    }

    pub(crate) fn bind_match_pattern(
        &mut self,
        pattern: &MatchPattern,
        variants: &[MatchVariantInfo],
        scrutinee: &LogicValInfo,
        scope: &Scope,
        covered: &mut HashSet<String>,
        has_wildcard: &mut bool,
    ) -> Scope {
        match pattern {
            MatchPattern::Wildcard(ws) => {
                if *has_wildcard {
                    self.emit_error(
                        "multiple_default_cases",
                        *ws,
                        "Only one wildcard `_` arm is allowed in a `match` expression.",
                    );
                }
                *has_wildcard = true;
                scope.child()
            }
            MatchPattern::Variant { name, binding, .. } => {
                let mut arm_scope = scope.child();
                let found = variants.iter().find(|v| v.name == name.name);
                let Some(variant) = found else {
                    let tname = self.format_ty(&scrutinee.ty);
                    self.emit_error(
                        "unknown_variant",
                        name.span,
                        format!("Variant `{}` does not exist on `{tname}`.", name.name),
                    );
                    if let Some(b) = binding {
                        arm_scope.insert(b.name.clone(), MetaVal::Invalid, Some(b.span));
                    }
                    return arm_scope;
                };
                if let Some(ds) = variant.def_span {
                    self.record_ref(name.span, ds);
                }
                self.record_hover_with(name.span, |this| {
                    let scrutinee_ty_str = this.format_ty(&scrutinee.ty);
                    let variant_title = match &variant.payload {
                        Some(pty) => format!(
                            "{scrutinee_ty_str}.{}({})",
                            name.name,
                            this.format_ty(pty)
                        ),
                        None => format!("{scrutinee_ty_str}.{}", name.name),
                    };
                    (variant_title, "match variant pattern")
                });
                if !covered.insert(name.name.clone()) {
                    self.emit_error(
                        "duplicate_match_arm",
                        name.span,
                        format!("Duplicate `match` arm for variant `{}`.", name.name),
                    );
                }
                if let Some(b) = binding {
                    match &variant.payload {
                        Some(pty) => {
                            let mut binding_val =
                                LogicValInfo::rvalue(pty.clone(), scrutinee.timing.clone());
                            binding_val.payload_reads = scrutinee.payload_reads.clone();
                            let meta = MetaVal::LogicVal(binding_val);
                            self.record_meta_val_hover(b.span, &b.name, &meta);
                            self.record_type_inlay_hint(b.span, &meta);
                            self.record_dot_target(b.span, &meta);
                            arm_scope.insert(b.name.clone(), meta, Some(b.span));
                        }
                        None => {
                            self.emit_error(
                                "union_variant_no_data",
                                b.span,
                                format!(
                                    "Variant `{}` does not carry a payload.",
                                    name.name
                                ),
                            );
                            arm_scope.insert(b.name.clone(), MetaVal::Invalid, Some(b.span));
                        }
                    }
                }
                arm_scope
            }
        }
    }

    pub(crate) fn check_match_exhaustiveness(
        &mut self,
        variants: &[MatchVariantInfo],
        covered: &HashSet<String>,
        has_wildcard: bool,
        span: Span,
    ) {
        if has_wildcard {
            return;
        }
        let missing: Vec<&str> = variants
            .iter()
            .filter(|v| !covered.contains(&v.name))
            .map(|v| v.name.as_str())
            .collect();
        if !missing.is_empty() {
            self.emit_error(
                "non_exhaustive_match",
                span,
                format!(
                    "Non-exhaustive `match`: missing variant(s) {}.",
                    missing.join(", ")
                ),
            );
        }
    }

    fn eval_logic_fn(
        &mut self,
        assigns: &[Expr],
        inputs: &[ModuleIo],
        output: Option<&ModuleIo>,
        body: &Expr,
        span: Span,
        scope: &Scope,
    ) -> MetaVal {
        // 1. Validate external capture targets (`#[out, ...]`).
        let mut external_assigns: Vec<AssignPath> = Vec::new();
        let mut external_assign_spans: Vec<Span> = Vec::new();
        self.with_assign_lhs(true, |this| {
            for cap_expr in assigns {
                match this.eval_expr(cap_expr, scope, None) {
                    MetaVal::LogicVal(lv) => {
                        if let Some(path) = lv.assign_path {
                            external_assigns.push(path);
                            external_assign_spans.push(cap_expr.span());
                        } else {
                            this.emit_error(
                                "unassignable_target",
                                cap_expr.span(),
                                "Captured target in logic function `#[...]` is not assignable.",
                            );
                        }
                    }
                    MetaVal::Invalid => {}
                    other => {
                        this.emit_error(
                            "type_mismatch",
                            cap_expr.span(),
                            format!(
                                "Logic function capture must be a logic value, got `{}`.",
                                other.kind_name()
                            ),
                        );
                    }
                }
            }
        });

        // 2. Resolve input parameters and bind in body scope.
        // Capture `min_local_sid` BEFORE creating parameter IDs so `is_external_to_logic_fn`
        // distinguishes outer captures from function parameters and body locals.
        let min_local_sid = self.ids.peek_next_signal_id();
        let mut fn_scope = scope.child();
        let mut resolved_inputs = Vec::with_capacity(inputs.len());
        let mut seen_params = HashSet::new();
        for io in inputs {
            match io {
                ModuleIo::Port {
                    is_output,
                    name,
                    timing,
                    ty,
                    reg,
                    span: io_span,
                } => {
                    if reg.is_some() {
                        self.emit_error(
                            "reg_in_logic_fn",
                            *io_span,
                            "Logic function ports can't be registers.",
                        );
                    }
                    if !seen_params.insert(name.name.clone()) {
                        self.emit_error(
                            "duplicate_declaration",
                            name.span,
                            format!("Duplicate parameter `{}` in logic function.", name.name),
                        );
                        continue;
                    }
                    let t = self.resolve_timing_expr(timing, scope);
                    let lty = self.resolve_logic_type_opt(ty.as_ref(), scope);
                    let param_sid = self.fresh_signal_id();
                    let val_info = LogicValInfo::rvalue_with_path(
                        lty.clone(),
                        t.clone(),
                        AssignPath::signal(param_sid, name.name.clone()),
                    );
                    let meta = MetaVal::LogicVal(val_info);
                    self.record_meta_val_hover(name.span, &name.name, &meta);
                    self.record_dot_target(name.span, &meta);
                    fn_scope.insert(name.name.clone(), meta, Some(name.span));
                    resolved_inputs.push(LogicFnParam {
                        name: name.name.clone(),
                        is_output: *is_output,
                        ty: lty,
                        timing: t,
                        span: *io_span,
                        sid: param_sid,
                    });
                }
                ModuleIo::Interface { span: io_span, .. }
                | ModuleIo::Let { span: io_span, .. }
                | ModuleIo::ClockOutput { span: io_span, .. } => {
                    self.emit_error(
                        "invalid_logic_fn_io",
                        *io_span,
                        "Interfaces, `let` bindings, and clock outputs are not supported as logic function parameters.",
                    );
                }
            }
        }

        // 3. Resolve optional output return signature.
        let resolved_output = match output {
            None => None,
            Some(ModuleIo::Port {
                is_output,
                name,
                timing,
                ty,
                reg,
                span: io_span,
            }) => {
                if reg.is_some() {
                    self.emit_error(
                        "reg_in_logic_fn",
                        *io_span,
                        "Logic function ports can't be registers.",
                    );
                }
                let t = self.resolve_timing_expr(timing, scope);
                let lty = self.resolve_logic_type_opt(ty.as_ref(), scope);
                Some(LogicFnParam {
                    name: name.name.clone(),
                    is_output: *is_output,
                    ty: lty,
                    timing: t,
                    span: *io_span,
                    sid: self.fresh_signal_id(),
                })
            }
            Some(
                ModuleIo::Interface { span: io_span, .. }
                | ModuleIo::Let { span: io_span, .. }
                | ModuleIo::ClockOutput { span: io_span, .. },
            ) => {
                self.emit_error(
                    "invalid_logic_fn_io",
                    *io_span,
                    "Interfaces, `let` bindings, and clock outputs are not supported as logic function outputs.",
                );
                None
            }
        };

        // 4. Validate body using a fresh local assignability tracker so checking the definition
        //    does not mark external signals as assigned before the function is actually called.
        let ret_target = resolved_output.as_ref().map(|o| {
            LogicValInfo::assignable(
                o.ty.clone(),
                o.timing.clone(),
                AssignPath::signal(o.sid, o.name.clone()),
            )
        });

        let prev_comb_edges = std::mem::take(&mut self.mod_ctx.comb_edges);
        let (mut body_tracker, finished_logic) = self.with_logic_block_ctx(
            crate::context::LogicBlockCtx::for_logic_fn(min_local_sid),
            |this| {
                this.check_logic_block_expr(
                    body,
                    &fn_scope,
                    LogicMode::Comb,
                    ret_target.as_ref(),
                )
            },
        );
        self.mod_ctx.comb_edges = prev_comb_edges;
        let (external_assign_timings, external_reads) = finished_logic
            .active_logic_fn_capture
            .map(|cap| (cap.assigns, cap.reads))
            .unwrap_or_default();

        if let Some(ref rt) = ret_target
            && let Some(ref path) = rt.assign_path
            && let crate::types::AssignRoot::Signal { id, .. } = path.root
        {
            body_tracker.remove_signal_root(id);
        }

        // Verify every external assignment inside `body` is covered by a capture in `#[...]`.
        for assigned_path in body_tracker.assigned_paths() {
            let allowed = external_assigns
                .iter()
                .any(|cap| crate::assign::path_covers(cap, assigned_path, &self.solver));
            if !allowed {
                self.emit_error(
                    "unassignable_target",
                    body.span(),
                    format!(
                        "Logic function assigns to `{}` without listing it in `#[...]` captures.",
                        assigned_path.display_name()
                    ),
                );
            }
        }

        // Warn for any capture listed in `#[...]` that is never assigned in the body.
        for (cap_path, cap_span) in external_assigns.iter().zip(external_assign_spans.iter()) {
            let used = body_tracker.assigned_paths().iter().any(|assigned_path| {
                crate::assign::paths_disjoint(cap_path, assigned_path, &self.solver)
                    != Validity::Valid
            });
            if !used {
                self.emit_warning(
                    "unused_logic_fn_assign",
                    *cap_span,
                    format!(
                        "Captured target `{}` in logic function `#[...]` is never assigned in the function body.",
                        cap_path.display_name()
                    ),
                );
            }
        }

        MetaVal::LogicFn(LogicFnInfo {
            inputs: resolved_inputs,
            output: resolved_output,
            external_assigns,
            external_assign_timings,
            external_reads,
            def_span: span,
        })
    }

    pub(crate) fn eval_logic_call_expr(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        span: Span,
        scope: &Scope,
    ) -> MetaVal {
        let Some(info) = self.validate_logic_call_args(callee, args, span, scope) else {
            return MetaVal::Invalid;
        };
        if !info.external_assigns.is_empty() {
            self.emit_error(
                "invalid_logic_call",
                span,
                "Logic function with external assignments must be called inside a `comb` or `seq` block.",
            );
        }
        self.replay_logic_fn_external_reads(
            &info.external_reads,
            info.output.as_ref().map(|o| &o.timing),
            span,
        );
        match info.output {
            Some(out) => MetaVal::LogicVal(LogicValInfo::rvalue(out.ty, out.timing)),
            None => MetaVal::Void,
        }
    }

    pub(crate) fn validate_logic_call_args(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        span: Span,
        scope: &Scope,
    ) -> Option<LogicFnInfo> {
        let info = match self.eval_expr(callee, scope, None) {
            MetaVal::LogicFn(info) => info,
            MetaVal::Invalid => return None,
            other => {
                self.emit_error(
                    "not_callable",
                    callee.span(),
                    format!(
                        "Logic call `#(...)` requires a logic function, got `{}`.",
                        other.kind_name()
                    ),
                );
                return None;
            }
        };

        if args.len() != info.inputs.len() {
            self.emit_error(
                "argument_count_mismatch",
                span,
                format!(
                    "Logic function expects {} argument(s), but got {}.",
                    info.inputs.len(),
                    args.len()
                ),
            );
            return Some(info);
        }

        for (arg_expr, param) in args.iter().zip(info.inputs.iter()) {
            let (arg_val, arg_reads) =
                self.collect_ctrl_reads(|this| this.eval_expr(arg_expr, scope, Some(&param.ty)));
            // The parameter takes its value from the argument (for the reset rules).
            self.record_ctrl_edge(&AssignPath::signal(param.sid, &param.name), &arg_reads);
            match arg_val {
                MetaVal::LogicVal(v) => {
                    self.check_logic_assignable(&v.ty, &param.ty, arg_expr.span());
                    self.check_timing_assignable(&param.timing, &v.timing, arg_expr.span());
                }
                MetaVal::Invalid => {}
                other => {
                    self.emit_error(
                        "type_mismatch",
                        arg_expr.span(),
                        format!(
                            "Logic function argument `{}` expects a logic value, got `{}`.",
                            param.name,
                            other.kind_name()
                        ),
                    );
                }
            }
        }

        Some(info)
    }

    pub(crate) fn require_one_bit_condition(&mut self, ty: &LogicTy, span: Span) {
        match ty {
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                let one = self.ctx.int_val(1);
                self.require_valid(&w.eq(&one), span, "type_mismatch", || {
                    format!("Condition must be 1 bit wide, got width `{w}`.")
                });
            }
            LogicTy::Invalid => {}
            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "type_mismatch",
                    span,
                    format!("Condition must be `Bits(1)` or `Int(1)`, got `{tname}`."),
                );
            }
        }
    }

    pub(crate) fn check_logic_assignable(&mut self, src: &LogicTy, dst: &LogicTy, span: Span) {
        match is_assignable_to(src, dst, &self.solver) {
            Validity::Valid => {}
            Validity::Invalid => {
                let dst_s = self.format_ty(dst);
                let src_s = self.format_ty(src);
                let cond = failing_cond_assignable_to(src, dst, &self.solver);
                self.emit_error_with_opt_counterexample(
                    "type_mismatch",
                    span,
                    format!("Expected logic type `{dst_s}`, but got `{src_s}`."),
                    cond.as_ref(),
                );
            }
            Validity::Unknown => {
                let dst_s = self.format_ty(dst);
                let src_s = self.format_ty(src);
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!("Z3 solver could not prove `{src_s}` is assignable to `{dst_s}`."),
                );
            }
        }
    }

    pub(crate) fn check_seq_read_clock(&mut self, lv: &mut LogicValInfo, span: Span) {
        let Some(ref seq_clk) = self.logic_ctx.active_seq_clock else {
            return;
        };
        if let Some(sig_clk) = lv.timing.clock_domain()
            && !ClockDomain::readable_in(seq_clk, sig_clk)
        {
            let seq_clk_str = seq_clk.describe_clock();
            let sig_clk_str = sig_clk.describe_domain();
            self.emit_error(
                "clock_domain_mismatch",
                span,
                format!(
                    "Cannot read signal in {sig_clk_str} inside `seq` block clocked by {seq_clk_str}."
                ),
            );
            // Relax clock domain on the recovered value to prevent cascading duplicate CDC errors
            // while still preserving cycle-offset checks.
            lv.timing = lv.timing.with_clock(ClockDomain::Any);
        }
    }

    pub(crate) fn check_timing_assignable(
        &mut self,
        target: &TimingVal,
        source: &TimingVal,
        span: Span,
    ) {
        match target.can_assign_from(source, &self.solver) {
            TimingAssign::Ok => {}
            TimingAssign::ClockMismatch {
                target: target_clk,
                source: source_clk,
            } => {
                let hint = if ClockDomain::same_aligned_family(&target_clk, &source_clk) {
                    format!(
                        " Use `.on({})` or capture inside `seq {}` if the instant aligns with an edge of {}.",
                        target_clk.name(),
                        target_clk.name(),
                        target_clk.describe_clock()
                    )
                } else if ClockDomain::same_family(&target_clk, &source_clk) {
                    " A gated clock ticks on an unknown subset of its source's edges, so a value crossing between them can only go to a `Dynamic` target.".to_string()
                } else {
                    String::new()
                };
                self.emit_error(
                    "clock_domain_mismatch",
                    span,
                    format!(
                        "Clock domain mismatch: target expects {}, but source is in {}.{hint}",
                        target_clk.describe_domain(),
                        source_clk.describe_domain()
                    ),
                );
            }
            TimingAssign::TimingMismatch => {
                let target_s = self.format_timing(target);
                let source_s = self.format_timing(source);
                let cond = target.failing_offset_cond(source);
                self.emit_error_with_opt_counterexample(
                    "timing_mismatch",
                    span,
                    format!("Expected timing `{target_s}`, but got `{source_s}`."),
                    cond.as_ref(),
                );
            }
            TimingAssign::Unknown => {
                let target_s = self.format_timing(target);
                let source_s = self.format_timing(source);
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!("Z3 solver could not prove timing `{source_s}` matches `{target_s}`."),
                );
            }
        }
    }

    pub(crate) fn join_branch_types(
        &mut self,
        a: &LogicTy,
        b: &LogicTy,
        span: Span,
    ) -> LogicTy {
        match join_logic_ty(a, b, &self.solver) {
            Ok(ty) => ty,
            Err(Validity::Invalid) => {
                let sa = self.format_ty(a);
                let sb = self.format_ty(b);
                let cond = failing_cond_join_logic_ty(a, b, &self.solver);
                self.emit_error_with_opt_counterexample(
                    "type_mismatch",
                    span,
                    format!("Incompatible branch types `{sa}` and `{sb}`."),
                    cond.as_ref(),
                );
                LogicTy::Invalid
            }
            Err(Validity::Unknown) => {
                let sa = self.format_ty(a);
                let sb = self.format_ty(b);
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!("Z3 solver could not prove branch types `{sa}` and `{sb}` compatible."),
                );
                LogicTy::Invalid
            }
            Err(Validity::Valid) => unreachable!(),
        }
    }
}

/// Compose two MSB-first projections by intersecting intervals in the
/// intermediate coordinate system, without enumerating the bits.
fn compose_slices(base: &[(i64, i64)], selection: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for &(start, end) in selection {
        let first = out.len();
        let mut offset = 0;
        for &(a, b) in base.iter().rev() {
            let next = offset + (a - b).abs() + 1;
            let lo = start.min(end).max(offset);
            let hi = start.max(end).min(next - 1);
            if lo <= hi {
                let map = |x| {
                    if a >= b {
                        b + (x - offset)
                    } else {
                        b - (x - offset)
                    }
                };
                out.push(if start >= end {
                    (map(hi), map(lo))
                } else {
                    (map(lo), map(hi))
                });
            }
            offset = next;
        }
        if start >= end {
            out[first..].reverse();
        }
    }
    out
}
