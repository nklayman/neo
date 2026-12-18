use std::collections::HashMap;

use neo_diag::{FileId, Span};
use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IrAssign, IrTiming, LValue, SignalId, SignalKind,
    Stmt, UnaryOp,
};
use neo_syntax::{
    BitRange, BlockExpr, CasePattern, EnumDecl, Expr as AstExpr, FieldName, InterfaceDecl,
    InterfaceItem, MatchPattern, ModuleIo, Operator, Stmt as AstStmt, StructDecl, TopLevelItem,
    UnionDecl,
};

use crate::builder::ModuleBuilder;
use crate::lower::LogicMode;
use crate::value::{
    AssignTarget, BoolMethod, Builtin, CallArg, ConcreteArg, ElabClock, ElabTiming, ElabType,
    HwExpr, HwMethod, InterfaceInstVal, InterfaceRefField, InterfaceRefVal, LambdaVal, LogicFnVal,
    MAX_HW_WIDTH, Scope, UIntMethod, Val,
};
use crate::{Elaborator, MAX_EVAL_DEPTH};

/// Concatenates MSB-first `parts`, flattening nested concats, dropping 0-width parts,
/// merging adjacent constants, and collapsing 1-part concats.
pub(crate) fn make_concat(parts: Vec<Expr>) -> Expr {
    fn push_part(out: &mut Vec<Expr>, total_w: &mut u32, p: Expr) {
        match p {
            Expr::Concat { parts: inner, .. } => {
                for sub in inner {
                    push_part(out, total_w, sub);
                }
            }
            other => {
                let w = other.width();
                if w == 0 {
                    return;
                }
                *total_w = total_w.saturating_add(w);
                if let (Some(Expr::Const(prev)), Expr::Const(cur)) = (out.last_mut(), &other)
                    && prev.bits.len() == prev.width as usize
                    && cur.bits.len() == cur.width as usize
                {
                    prev.bits.push_str(&cur.bits);
                    prev.width = prev.width.saturating_add(cur.width);
                } else {
                    out.push(other);
                }
            }
        }
    }

    let mut non_zero: Vec<Expr> = Vec::with_capacity(parts.len());
    let mut total_w = 0u32;
    for p in parts {
        push_part(&mut non_zero, &mut total_w, p);
    }
    match non_zero.len() {
        0 => Expr::Const(BitConst::zero(0)),
        1 => non_zero.into_iter().next().unwrap(),
        _ => Expr::Concat {
            parts: non_zero,
            width: total_w,
        },
    }
}

/// Constructs a slice `[hi:lo]` (avoiding redundant full-width slices, collapsing nested slices,
/// and returning 0-width on invalid ranges).
pub(crate) fn make_slice(operand: Expr, hi: u32, lo: u32) -> Expr {
    let ow = operand.width();
    if ow == 0 || lo > hi || hi >= ow {
        return Expr::Const(BitConst::zero(0));
    }
    if lo == 0 && hi + 1 == ow {
        return operand;
    }
    if let Expr::Slice {
        operand: inner,
        lo: inner_lo,
        ..
    } = operand
    {
        return make_slice(*inner, inner_lo + hi, inner_lo + lo);
    }
    Expr::Slice {
        operand: Box::new(operand),
        hi,
        lo,
    }
}

/// Extracts element `idx` from an array expression (LSB-first).
pub(crate) fn array_elem_expr(arr: &Expr, elem_ty: &ElabType, idx: u32) -> Expr {
    let w = elem_ty.width();
    if w == 0 {
        return Expr::Const(BitConst::zero(0));
    }
    let lo = idx.saturating_mul(w);
    make_slice(arr.clone(), lo + w - 1, lo)
}

/// Projects `[lo, lo + w)` of `base` as a hardware value with type `elem_ty` and sliced lvalue.
fn project_hw_slice(base: HwExpr, lo: u32, w: u32, elem_ty: ElabType) -> Val {
    let total_w = base.ty.width();
    let expr = if w == 0 {
        Expr::Const(BitConst::zero(0))
    } else {
        make_slice(base.expr, lo + w - 1, lo)
    };
    let lvalue = base
        .lvalue
        .and_then(|lv| lv.project_slice(lo, w, total_w));
    Val::HwExpr(HwExpr {
        expr,
        ty: elem_ty,
        lvalue,
        is_zero_payload_variant: false,
    })
}

fn join_acc_ty(acc_ty: &mut Option<ElabType>, ty: &ElabType) {
    *acc_ty = Some(match acc_ty.take() {
        None => ty.clone(),
        Some(prev) => prev.join(ty),
    });
}

/// Constant-folds a pure constant `Expr` into a [`BitConst`] (used for `case` patterns).
pub(crate) fn eval_const_bits(expr: &Expr) -> Option<BitConst> {
    match expr {
        Expr::Const(c) => Some(c.clone()),
        Expr::Concat { parts, width } => {
            let mut bits = String::with_capacity(*width as usize);
            for p in parts {
                if p.width() == 0 {
                    continue;
                }
                let pc = eval_const_bits(p)?;
                bits.push_str(&pc.bits);
            }
            Some(BitConst {
                width: bits.len() as u32,
                bits,
            })
        }
        Expr::Repeat {
            operand,
            count,
            width,
        } => {
            let c = eval_const_bits(operand)?;
            let mut bits = String::with_capacity(*width as usize);
            for _ in 0..*count {
                bits.push_str(&c.bits);
            }
            Some(BitConst {
                width: *width,
                bits,
            })
        }
        Expr::Slice { operand, hi, lo } => {
            let c = eval_const_bits(operand)?;
            let ow = c.width;
            if ow == 0 || lo > hi || *hi >= ow {
                return Some(BitConst::zero(0));
            }
            // BitConst.bits is MSB-first: index 0 is bit (ow - 1), index (ow - 1 - b) is bit b.
            let start = (ow - 1 - *hi) as usize;
            let end = (ow - *lo) as usize;
            let slice_bits = c.bits[start..end].to_string();
            Some(BitConst {
                width: slice_bits.len() as u32,
                bits: slice_bits,
            })
        }
        Expr::ZeroExtend { operand, width } => {
            let c = eval_const_bits(operand)?;
            let pad = width.saturating_sub(c.width);
            let mut bits = "0".repeat(pad as usize);
            bits.push_str(&c.bits);
            Some(BitConst {
                width: *width,
                bits,
            })
        }
        Expr::SignExtend { operand, width } => {
            let c = eval_const_bits(operand)?;
            let pad = width.saturating_sub(c.width);
            let sign = c.bits.chars().next().unwrap_or('0');
            let mut bits: String = std::iter::repeat_n(sign, pad as usize).collect();
            bits.push_str(&c.bits);
            Some(BitConst {
                width: *width,
                bits,
            })
        }
        _ => None,
    }
}

/// Emits continuous assignment(s) for `target = rhs` into `builder`.
pub(crate) fn emit_assign_target_to_builder(
    builder: &mut ModuleBuilder,
    target: &AssignTarget,
    rhs: Expr,
) {
    if rhs.width() == 0 {
        return;
    }
    match target {
        AssignTarget::Single(lv) => builder.push_assign(lv.clone(), rhs),
        AssignTarget::Multi(lvs) => {
            let total_w = rhs.width();
            let rhs = if lvs.len() > 1 && !matches!(rhs, Expr::Signal { .. } | Expr::Const(_)) {
                let tmp = builder.add_temp_wire("_rhs_", neo_ir::HwType::Bits { width: total_w });
                builder.push_assign(LValue::Whole { signal: tmp }, rhs);
                Expr::Signal {
                    id: tmp,
                    width: total_w,
                }
            } else {
                rhs
            };
            let mut cursor_hi = total_w;
            for lv in lvs {
                let slice_w = match lv {
                    LValue::Whole { signal } => builder.signal_width(*signal),
                    LValue::Slice { width, .. } => *width,
                };
                if slice_w == 0 {
                    continue;
                }
                let lo = cursor_hi.saturating_sub(slice_w);
                let hi = cursor_hi - 1;
                let part_rhs = make_slice(rhs.clone(), hi, lo);
                builder.push_assign(lv.clone(), part_rhs);
                cursor_hi = lo;
            }
        }
    }
}

/// Emits procedural assignment statement(s) for `target = rhs` into `out`.
pub(crate) fn emit_assign_target_to_stmts(
    builder: &ModuleBuilder,
    target: &AssignTarget,
    rhs: Expr,
    out: &mut Vec<Stmt>,
) {
    if rhs.width() == 0 {
        return;
    }
    match target {
        AssignTarget::Single(lv) => {
            if let LValue::Slice { width: 0, .. } = lv {
                return;
            }
            out.push(Stmt::Assign {
                lhs: lv.clone(),
                rhs,
            });
        }
        AssignTarget::Multi(lvs) => {
            let total_w = rhs.width();
            let mut cursor_hi = total_w;
            for lv in lvs {
                let slice_w = match lv {
                    LValue::Whole { signal } => builder.signal_width(*signal),
                    LValue::Slice { width, .. } => *width,
                };
                if slice_w == 0 {
                    continue;
                }
                let lo = cursor_hi.saturating_sub(slice_w);
                let hi = cursor_hi - 1;
                let part_rhs = make_slice(rhs.clone(), hi, lo);
                out.push(Stmt::Assign {
                    lhs: lv.clone(),
                    rhs: part_rhs,
                });
                cursor_hi = lo;
            }
        }
    }
}

/// Builds a packed union/option variant expression `[zero_pad, payload, tag]`.
pub(crate) fn build_union_variant_expr(
    union_ty: &ElabType,
    tag: u64,
    payload: Option<Expr>,
) -> Expr {
    let ElabType::Union {
        tag_width,
        data_width,
        ..
    } = union_ty
    else {
        return Expr::Const(BitConst::zero(0));
    };

    let mut parts = Vec::with_capacity(3);
    match payload {
        Some(p_expr) => {
            let pw = p_expr.width();
            let pad_w = data_width.saturating_sub(pw);
            if pad_w > 0 {
                parts.push(Expr::Const(BitConst::zero(pad_w)));
            }
            if pw > 0 {
                parts.push(p_expr);
            }
        }
        None => {
            if *data_width > 0 {
                parts.push(Expr::Const(BitConst::zero(*data_width)));
            }
        }
    }
    if *tag_width > 0 {
        parts.push(Expr::Const(BitConst::from_u64(tag, *tag_width)));
    }
    make_concat(parts)
}

pub(crate) fn compute_enum_type(file_id: FileId, item_idx: usize, decl: &EnumDecl) -> ElabType {
    let width = if decl.variants.is_empty() {
        0
    } else {
        let max_val = decl.variants.iter().map(|v| v.value).max().unwrap_or(0);
        if max_val == 0 {
            1
        } else {
            128 - max_val.leading_zeros()
        }
    };
    let variants = decl
        .variants
        .iter()
        .map(|v| (v.name.name.clone(), v.value as u64))
        .collect();
    ElabType::Enum {
        file_id,
        item_idx,
        name: decl.name.name.clone(),
        width,
        variants,
    }
}

pub(crate) fn clog2_u128(n: u128) -> u128 {
    if n <= 1 {
        0
    } else {
        (128 - (n - 1).leading_zeros()) as u128
    }
}

impl<'a> Elaborator<'a> {
    pub(crate) fn eval_logic_type_opt(
        &mut self,
        ty_expr: Option<&AstExpr>,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<ElabType> {
        match ty_expr {
            None => Some(ElabType::Bits(1)),
            Some(e) => self.eval_logic_type(e, scope, builder),
        }
    }

    pub(crate) fn eval_logic_type(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<ElabType> {
        match self.eval_expr(expr, scope, None, builder) {
            Val::LogicType(ty) => Some(ty),
            Val::Invalid => None,
            _ => {
                self.emit_error(
                    "elab_type_error",
                    expr.span(),
                    "Expected a concrete `LogicType` during elaboration.",
                );
                None
            }
        }
    }

    pub(crate) fn validate_param_arg(
        &mut self,
        param_name: &str,
        param_ty: &str,
        arg: &CallArg,
        span: Span,
    ) {
        match (param_ty, arg) {
            ("UInt", CallArg::UInt(n)) if *n < 0 => {
                self.emit_error(
                    "elab_invalid_param",
                    span,
                    format!(
                        "Parameter `{param_name}` of type `UInt` must be >= 0, got `{n}`."
                    ),
                );
            }
            _ => {}
        }
    }

    pub(crate) fn eval_uint(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<i128> {
        match self.eval_expr(expr, scope, None, builder) {
            Val::UInt(n) => Some(n),
            Val::Invalid => None,
            _ => {
                self.emit_error(
                    "elab_type_error",
                    expr.span(),
                    "Expected a concrete `UInt` during elaboration.",
                );
                None
            }
        }
    }

    pub(crate) fn eval_hw(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<HwExpr> {
        match self.eval_expr(expr, scope, expected_ty, builder) {
            Val::HwExpr(hw) => Some(hw),
            Val::Invalid => None,
            _ => {
                self.emit_error(
                    "elab_type_error",
                    expr.span(),
                    "Expected a hardware value during elaboration.",
                );
                None
            }
        }
    }

    pub(crate) fn check_hw_width(
        &mut self,
        value: i128,
        span: Span,
        context: &str,
    ) -> Option<u32> {
        match u32::try_from(value) {
            Ok(w) if w <= MAX_HW_WIDTH => Some(w),
            _ => {
                self.emit_error(
                    "elab_width_overflow",
                    span,
                    format!(
                        "{context} width `{value}` is invalid or exceeds maximum hardware width ({MAX_HW_WIDTH} bits)."
                    ),
                );
                None
            }
        }
    }

    pub(crate) fn check_hw_width_u32(
        &mut self,
        width: Option<u32>,
        span: Span,
        context: &str,
    ) -> Option<u32> {
        match width {
            Some(w) if w <= MAX_HW_WIDTH => Some(w),
            _ => {
                self.emit_error(
                    "elab_width_overflow",
                    span,
                    format!(
                        "{context} exceeds maximum hardware width ({MAX_HW_WIDTH} bits)."
                    ),
                );
                None
            }
        }
    }

    pub(crate) fn check_type_width(&mut self, ty: &ElabType, span: Span, context: &str) -> bool {
        if ty.checked_width().is_some() {
            true
        } else {
            self.emit_error(
                "elab_width_overflow",
                span,
                format!("{context} exceeds maximum hardware width ({MAX_HW_WIDTH} bits)."),
            );
            false
        }
    }

    pub(crate) fn eval_expr(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        if self.eval_depth >= MAX_EVAL_DEPTH {
            self.emit_error(
                "elab_max_depth",
                expr.span(),
                format!("Maximum elaboration expression depth ({MAX_EVAL_DEPTH}) exceeded."),
            );
            return Val::Invalid;
        }
        self.eval_depth += 1;
        // A call can elaborate a module, recursing once per level of module nesting, so it
        // bypasses the large frame of `eval_expr_inner`.
        let result = match expr {
            AstExpr::Call { callee, args, span } => {
                self.eval_call_expr(callee, args, *span, scope, expected_ty, builder)
            }
            _ => self.eval_expr_inner(expr, scope, expected_ty, builder),
        };
        self.eval_depth -= 1;
        result
    }

    #[inline(never)]
    fn eval_call_expr(
        &mut self,
        callee: &AstExpr,
        args: &[AstExpr],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let callee_hint = matches!(callee, AstExpr::FieldAccess { base: None, .. })
            .then_some(expected_ty)
            .flatten();
        let callee_val = self.eval_expr(callee, scope, callee_hint, builder.as_deref_mut());
        self.eval_call(callee_val, args, span, scope, builder)
    }

    fn eval_expr_inner(
        &mut self,
        expr: &AstExpr,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        match expr {
            AstExpr::Error(_) | AstExpr::NamedArg { .. } => Val::Invalid,
            AstExpr::Paren { expr, .. } => self.eval_expr(expr, scope, expected_ty, builder),

            AstExpr::Ident(ident) => {
                let Some(val) = scope.lookup(&ident.name).cloned() else {
                    self.emit_error(
                        "elab_unknown_ident",
                        ident.span,
                        format!("Unknown identifier `{}` during elaboration.", ident.name),
                    );
                    return Val::Invalid;
                };
                match val {
                    Val::DeclRef(fid, idx) => self.resolve_decl_ref_on_lookup(fid, idx, ident.span),
                    Val::StructGetter {
                        receiver,
                        getter_name,
                    } => self.eval_struct_getter(&receiver, &getter_name, ident.span, builder),
                    other => other,
                }
            }

            AstExpr::Number { value, width, span } => {
                self.eval_number(*value, width.as_deref(), *span, scope, expected_ty, builder)
            }

            AstExpr::BitString { value, span } => match BitConst::from_bit_str(value) {
                Ok(c) => {
                    let w = c.width;
                    Val::HwExpr(HwExpr::rvalue(Expr::Const(c), ElabType::Bits(w)))
                }
                Err(msg) => {
                    self.emit_error("elab_invalid_bit_string", *span, msg);
                    Val::Invalid
                }
            },

            AstExpr::Tuple { elements, span } => {
                self.eval_tuple(elements, *span, scope, expected_ty, builder)
            }

            AstExpr::Lambda { params, body, .. } => Val::Lambda(Box::new(LambdaVal {
                params: params.clone(),
                body: (**body).clone(),
                captured_scope: scope.clone(),
            })),

            AstExpr::LogicFn {
                inputs,
                output,
                body,
                ..
            } => self.eval_logic_fn_def(inputs, output.as_deref(), body, scope, builder),

            AstExpr::StructLit {
                target,
                fields,
                span,
            } => self.eval_struct_lit(
                target.as_deref(),
                fields,
                *span,
                scope,
                expected_ty,
                builder,
            ),

            AstExpr::FieldAccess { base, field, span } => self.eval_field_access(
                base.as_deref(),
                field,
                *span,
                scope,
                expected_ty,
                builder,
            ),

            AstExpr::Index { base, index, span } => {
                self.eval_index(base, index, *span, scope, builder)
            }

            AstExpr::BitSelect { base, ranges, span } => {
                self.eval_bit_select(base, ranges, *span, scope, builder)
            }

            AstExpr::Call { callee, args, span } => {
                self.eval_call_expr(callee, args, *span, scope, expected_ty, builder)
            }

            AstExpr::LogicCall { callee, args, span } => {
                self.eval_logic_call_rvalue(callee, args, *span, scope, builder)
            }

            AstExpr::Unary { op, operand, span } => {
                self.eval_unary(*op, operand, *span, scope, builder)
            }

            AstExpr::Binary { op, lhs, rhs, span } => {
                self.eval_binary(*op, lhs, rhs, *span, scope, builder)
            }

            AstExpr::Ternary {
                cond,
                then_expr,
                else_expr,
                span,
            } => self.eval_ternary(
                cond,
                then_expr,
                else_expr,
                *span,
                scope,
                expected_ty,
                builder,
            ),

            AstExpr::Block(block) => self.eval_block_rvalue(block, scope, expected_ty, builder),

            AstExpr::If {
                cond,
                then_branch,
                else_branch,
                span,
                ..
            } => self.eval_if_rvalue(
                cond,
                then_branch,
                else_branch.as_deref(),
                *span,
                scope,
                expected_ty,
                builder,
            ),

            AstExpr::Case {
                scrutinee,
                arms,
                span,
            } => self.eval_case_rvalue(scrutinee, arms, *span, scope, expected_ty, builder),

            AstExpr::Match {
                scrutinee,
                arms,
                span,
            } => self.eval_match_rvalue(scrutinee, arms, *span, scope, expected_ty, builder),

            AstExpr::Assign { span, .. } => {
                self.emit_error(
                    "elab_unexpected_assign",
                    *span,
                    "Assignment expression is not valid in value position.",
                );
                Val::Invalid
            }

            AstExpr::Range {
                start,
                end,
                inclusive,
                ..
            } => {
                let sv = self.eval_expr(start, scope, None, builder.as_deref_mut());
                let ev = self.eval_expr(end, scope, None, builder);
                match (sv, ev) {
                    (Val::UInt(s), Val::UInt(e)) => Val::Range {
                        start: s,
                        end: e,
                        inclusive: *inclusive,
                    },
                    _ => Val::Invalid,
                }
            }
        }
    }

    /// Evaluates a `for` loop's iterator expression and returns the concrete iteration values.
    pub(crate) fn eval_for_range_values(
        &mut self,
        iter: &AstExpr,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<Vec<i128>> {
        const MAX_FOR_ITERS: u128 = 65_536;
        let Val::Range {
            start,
            end,
            inclusive,
        } = self.eval_expr(iter, scope, None, builder)
        else {
            return None;
        };
        let empty = if inclusive { start > end } else { start >= end };
        if empty {
            return Some(Vec::new());
        }
        let span_len = (end - start) as u128;
        let count = if inclusive {
            span_len.saturating_add(1)
        } else {
            span_len
        };
        if count > MAX_FOR_ITERS {
            self.emit_error(
                "elab_for_limit_exceeded",
                iter.span(),
                format!(
                    "`for` loop iteration count ({count}) exceeds elaboration limit ({MAX_FOR_ITERS})."
                ),
            );
            return None;
        }
        Some((start..).take(count as usize).collect())
    }

    #[inline(never)]
    fn eval_tuple(
        &mut self,
        elements: &[AstExpr],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let expected_elems = match expected_ty {
            Some(ElabType::Tuple(v)) if v.len() == elements.len() => Some(v.as_slice()),
            _ => None,
        };
        let mut elem_exprs = Vec::with_capacity(elements.len());
        let mut elem_tys = Vec::with_capacity(elements.len());
        for (i, el) in elements.iter().enumerate() {
            let hint = expected_elems.map(|v| &v[i]);
            let Some(hw) = self.eval_hw(el, scope, hint, builder.as_deref_mut()) else {
                return Val::Invalid;
            };
            elem_exprs.push(hw.expr);
            elem_tys.push(hw.ty);
        }
        let tup_ty = ElabType::Tuple(elem_tys);
        if !self.check_type_width(&tup_ty, span, "Tuple") {
            return Val::Invalid;
        }
        // LSB-first packing: index 0 at LSB -> reverse for MSB-first Concat.
        elem_exprs.reverse();
        let packed = make_concat(elem_exprs);
        Val::HwExpr(HwExpr::rvalue(packed, tup_ty))
    }

    fn resolve_decl_ref_on_lookup(&mut self, file_id: FileId, item_idx: usize, span: Span) -> Val {
        match self.get_item(file_id, item_idx) {
            TopLevelItem::Binding(b) => {
                if let Some(cached) = self.binding_val_cache.get(&(file_id, item_idx)) {
                    return cached.clone();
                }
                let scope = self.file_scopes[&file_id].clone();
                let val = self.eval_expr(&b.expr, &scope, None, None);
                self.binding_val_cache.insert((file_id, item_idx), val.clone());
                val
            }
            TopLevelItem::Enum(decl) => {
                if let Some(layout) = self.checked.hir.enum_layouts.get(&(file_id, item_idx)) {
                    Val::LogicType(ElabType::Enum {
                        file_id,
                        item_idx,
                        name: decl.name.name.clone(),
                        width: layout.width,
                        variants: layout.variants.clone(),
                    })
                } else {
                    Val::LogicType(compute_enum_type(file_id, item_idx, decl))
                }
            }
            TopLevelItem::Struct(decl) if decl.params.params.is_empty() => {
                match self.instantiate_struct_type(file_id, item_idx, &[], span) {
                    Some(ty) => Val::LogicType(ty),
                    None => Val::Invalid,
                }
            }
            TopLevelItem::Union(decl) if decl.params.params.is_empty() => {
                match self.instantiate_union_type(file_id, item_idx, &[], span) {
                    Some(ty) => Val::LogicType(ty),
                    None => Val::Invalid,
                }
            }
            TopLevelItem::Interface(decl) if decl.params.params.is_empty() => {
                match self.instantiate_interface_ref(file_id, item_idx, &[], span) {
                    Some(iref) => Val::InterfaceRef(Box::new(iref)),
                    None => Val::Invalid,
                }
            }
            _ => Val::DeclRef(file_id, item_idx),
        }
    }

    fn eval_number(
        &mut self,
        value: u128,
        width: Option<&AstExpr>,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some(w_expr) = width else {
            if (value == 0 || value == 1)
                && let Some(exp) = expected_ty
            {
                let ty = match exp {
                    ElabType::Int(1) => ElabType::Int(1),
                    _ => ElabType::Bits(1),
                };
                return Val::HwExpr(HwExpr::rvalue(
                    Expr::Const(BitConst::from_u64(value as u64, 1)),
                    ty,
                ));
            }
            let Ok(v_i128) = i128::try_from(value) else {
                self.emit_error(
                    "elab_arithmetic_overflow",
                    span,
                    format!("Compile-time integer literal `{value}` exceeds maximum representable value."),
                );
                return Val::Invalid;
            };
            return Val::UInt(v_i128);
        };

        let Some(w_uint) = self.eval_uint(w_expr, scope, builder) else {
            return Val::Invalid;
        };
        let Some(w) = self.check_hw_width(w_uint, span, "Constant") else {
            return Val::Invalid;
        };
        Val::HwExpr(HwExpr::rvalue(
            Expr::Const(BitConst::from_u128(value, w)),
            ElabType::Int(w),
        ))
    }

    fn eval_logic_fn_def(
        &mut self,
        inputs: &[ModuleIo],
        output: Option<&ModuleIo>,
        body: &AstExpr,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let mut resolved_inputs = Vec::with_capacity(inputs.len());
        for io in inputs {
            if let ModuleIo::Port { name, ty, .. } = io {
                let Some(lty) = self.eval_logic_type_opt(ty.as_ref(), scope, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                resolved_inputs.push((name.name.clone(), lty));
            }
        }
        let resolved_output = match output {
            None => None,
            Some(ModuleIo::Port { name, ty, .. }) => {
                let Some(lty) = self.eval_logic_type_opt(ty.as_ref(), scope, builder) else {
                    return Val::Invalid;
                };
                Some((name.name.clone(), lty))
            }
            Some(
                ModuleIo::Interface { .. }
                | ModuleIo::Let { .. }
                | ModuleIo::ClockOutput { .. },
            ) => None,
        };
        Val::LogicFn(Box::new(LogicFnVal {
            inputs: resolved_inputs,
            output: resolved_output,
            body: body.clone(),
            captured_scope: scope.clone(),
        }))
    }

    fn eval_struct_lit(
        &mut self,
        target: Option<&AstExpr>,
        lit_fields: &[neo_syntax::StructLitField],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let struct_ty = if let Some(target_expr) = target {
            match self.eval_expr(target_expr, scope, None, builder.as_deref_mut()) {
                Val::LogicType(ty @ ElabType::Struct { .. }) => ty,
                Val::Invalid => return Val::Invalid,
                _ => {
                    self.emit_error(
                        "elab_type_error",
                        target_expr.span(),
                        "Struct literal target must be a `struct` type.",
                    );
                    return Val::Invalid;
                }
            }
        } else {
            match expected_ty {
                Some(ty @ ElabType::Struct { .. }) => ty.clone(),
                _ => {
                    self.emit_error(
                        "elab_cannot_infer",
                        span,
                        "Cannot infer struct type for `.{ ... }` literal.",
                    );
                    return Val::Invalid;
                }
            }
        };

        let ElabType::Struct { ref fields, .. } = struct_ty else {
            unreachable!();
        };

        // Evaluate each field in declaration order with its expected type, then concat in reverse
        // order so field 0 lands at LSB.
        let mut field_exprs: Vec<Expr> = Vec::with_capacity(fields.len());
        for (fname, fty) in fields {
            let Some(lit) = lit_fields.iter().find(|f| &f.name.name == fname) else {
                self.emit_error(
                    "elab_missing_field",
                    span,
                    format!("Missing field `{fname}` in struct literal."),
                );
                return Val::Invalid;
            };
            let val_expr_owned;
            let val_expr = if let Some(ref ve) = lit.value {
                ve
            } else {
                val_expr_owned = AstExpr::Ident(lit.name.clone());
                &val_expr_owned
            };
            let Some(hw) = self.eval_hw(val_expr, scope, Some(fty), builder.as_deref_mut()) else {
                return Val::Invalid;
            };
            field_exprs.push(hw.expr);
        }

        field_exprs.reverse();
        let packed = make_concat(field_exprs);
        Val::HwExpr(HwExpr::rvalue(packed, struct_ty))
    }

    fn eval_field_access(
        &mut self,
        base: Option<&AstExpr>,
        field: &FieldName,
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some(base_expr) = base else {
            let FieldName::Named(ident) = field else {
                self.emit_error(
                    "elab_cannot_infer",
                    span,
                    "Leading-dot access requires a variant identifier.",
                );
                return Val::Invalid;
            };
            let Some(exp) = expected_ty else {
                self.emit_error(
                    "elab_cannot_infer",
                    span,
                    format!("Cannot infer type for leading-dot variant `.{}`.", ident.name),
                );
                return Val::Invalid;
            };
            return self.resolve_type_variant(exp, &ident.name, ident.span);
        };

        let base_val = self.eval_expr(base_expr, scope, None, builder.as_deref_mut());
        match base_val {
            Val::Invalid => Val::Invalid,

            Val::Clock(c) => match field {
                FieldName::Named(ident) if ident.name == "hasReset" => Val::Bool(c.reset.is_some()),
                FieldName::Named(ident) if ident.name == "divide" => {
                    Val::builtin(Builtin::ClockDivide { clock: c })
                }
                FieldName::Named(ident) if ident.name == "gate" => {
                    Val::builtin(Builtin::ClockGate { clock: c })
                }
                FieldName::Named(ident) if ident.name == "withResetFrom" => {
                    Val::builtin(Builtin::ClockWithResetFrom { clock: c })
                }
                _ => {
                    self.emit_error(
                        "elab_type_error",
                        field.span(),
                        "Only `.hasReset`, `.divide(k [, phase: p])`, `.gate(en)`, and `.withResetFrom(other)` can be used on a `Clock`.",
                    );
                    Val::Invalid
                }
            },

            Val::Timing(timing) => match field {
                FieldName::Named(ident) if ident.name == "on" => {
                    Val::builtin(Builtin::TimingOn { timing })
                }
                FieldName::Named(ident) if ident.name == "clock" => match timing.clock() {
                    Some(c) => Val::Clock(c.clone()),
                    None => {
                        self.emit_error(
                            "elab_type_error",
                            field.span(),
                            "Constant timing does not have a `.clock`.",
                        );
                        Val::Invalid
                    }
                },
                _ => {
                    self.emit_error(
                        "elab_type_error",
                        field.span(),
                        "Only `.clock` and `.on(clk)` can be used on a `Timing`.",
                    );
                    Val::Invalid
                }
            },

            Val::LogicType(ty) => {
                let FieldName::Named(ident) = field else {
                    return Val::Invalid;
                };
                if ident.name == "width" {
                    return Val::UInt(ty.width() as i128);
                }
                self.resolve_type_variant(&ty, &ident.name, ident.span)
            }

            Val::UInt(n) => {
                let FieldName::Named(ident) = field else {
                    return Val::Invalid;
                };
                match ident.name.as_str() {
                    "toBits" => Val::builtin(Builtin::UIntMethod {
                        value: n,
                        method: UIntMethod::ToBits,
                    }),
                    "toInt" => Val::builtin(Builtin::UIntMethod {
                        value: n,
                        method: UIntMethod::ToInt,
                    }),
                    _ => Val::Invalid,
                }
            }

            Val::Bool(b) => {
                let FieldName::Named(ident) = field else {
                    return Val::Invalid;
                };
                match ident.name.as_str() {
                    "toBits" => Val::builtin(Builtin::BoolMethod {
                        value: b,
                        method: BoolMethod::ToBits,
                    }),
                    _ => Val::Invalid,
                }
            }

            Val::ModuleInst(inst) => {
                let FieldName::Named(ident) = field else {
                    return Val::Invalid;
                };
                if let Some(port) = inst.ports.get(&ident.name) {
                    let sig_expr = Expr::Signal {
                        id: port.signal,
                        width: port.ty.width(),
                    };
                    // Submodule input is assignable by parent; submodule output is readable.
                    let hw = if !port.is_output {
                        HwExpr::assignable(
                            sig_expr,
                            port.ty.clone(),
                            AssignTarget::whole(port.signal),
                        )
                    } else {
                        HwExpr::rvalue(sig_expr, port.ty.clone())
                    };
                    return Val::HwExpr(hw);
                }
                if let Some(intf) = inst.interfaces.get(&ident.name) {
                    return Val::InterfaceInst(Box::new(intf.clone()));
                }
                if let Some(clk) = inst.clock_outputs.get(&ident.name) {
                    return Val::Clock(clk.clone());
                }
                self.emit_error(
                    "elab_unknown_field",
                    ident.span,
                    format!(
                        "Module instance `{}` has no port or interface `{}`.",
                        inst.inst_name, ident.name
                    ),
                );
                Val::Invalid
            }

            Val::InterfaceInst(intf) => {
                let FieldName::Named(ident) = field else {
                    return Val::Invalid;
                };
                let Some(finfo) = intf.fields.iter().find(|f| f.name == ident.name) else {
                    self.emit_error(
                        "elab_unknown_field",
                        ident.span,
                        format!(
                            "Interface `{}` has no field `{}`.",
                            intf.name, ident.name
                        ),
                    );
                    return Val::Invalid;
                };
                let sig_expr = Expr::Signal {
                    id: finfo.signal,
                    width: finfo.ty.width(),
                };
                let hw = if intf.field_is_sink(finfo) {
                    HwExpr::assignable(
                        sig_expr,
                        finfo.ty.clone(),
                        AssignTarget::whole(finfo.signal),
                    )
                } else {
                    HwExpr::rvalue(sig_expr, finfo.ty.clone())
                };
                Val::HwExpr(hw)
            }

            Val::HwExpr(hw) => self.eval_hw_field_access(hw, field, span, builder),

            _ => Val::Invalid,
        }
    }

    fn resolve_type_variant(&mut self, ty: &ElabType, variant_name: &str, span: Span) -> Val {
        match ty {
            ElabType::Enum {
                width, variants, ..
            } => {
                if let Some((_, val)) = variants.iter().find(|(n, _)| n == variant_name) {
                    Val::HwExpr(HwExpr::rvalue(
                        Expr::Const(BitConst::from_u64(*val, *width)),
                        ty.clone(),
                    ))
                } else {
                    self.emit_error(
                        "elab_unknown_variant",
                        span,
                        format!("Unknown enum variant `{variant_name}`."),
                    );
                    Val::Invalid
                }
            }
            ElabType::Union { variants, .. } => {
                let Some((_, tag, payload_opt)) = variants.iter().find(|(n, _, _)| n == variant_name)
                else {
                    self.emit_error(
                        "elab_unknown_variant",
                        span,
                        format!("Unknown union variant `{variant_name}`."),
                    );
                    return Val::Invalid;
                };
                match payload_opt {
                    Some(pty) => Val::builtin(Builtin::UnionVariantCtor {
                        union_ty: ty.clone(),
                        tag: *tag,
                        payload_ty: pty.clone(),
                    }),
                    None => {
                        let packed = build_union_variant_expr(ty, *tag, None);
                        Val::HwExpr(HwExpr::zero_payload_variant(packed, ty.clone()))
                    }
                }
            }
            _ => {
                self.emit_error(
                    "elab_unknown_variant",
                    span,
                    format!("Type has no variant `{variant_name}`."),
                );
                Val::Invalid
            }
        }
    }

    fn eval_hw_field_access(
        &mut self,
        hw: HwExpr,
        field: &FieldName,
        span: Span,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        if let FieldName::Index(idx, _) = field {
            let Some((lo, w, elem_ty)) = hw.ty.tuple_elem_range(*idx as usize) else {
                self.emit_error(
                    "elab_index_out_of_bounds",
                    span,
                    format!("Tuple index `.{idx}` out of bounds."),
                );
                return Val::Invalid;
            };
            let elem_ty = elem_ty.clone();
            return project_hw_slice(hw, lo, w, elem_ty);
        }

        let FieldName::Named(ident) = field else {
            unreachable!();
        };

        if let Some(op) = hw
            .ty
            .receiver()
            .and_then(|ty| neo_syntax::operations::Operation::lookup(&ident.name, ty))
        {
            return Val::builtin(Builtin::HwMethod {
                receiver: Box::new(hw),
                method: HwMethod::Operation(op),
            });
        }
        if ident.name == "castTo" {
            return Val::builtin(Builtin::HwMethod {
                receiver: Box::new(hw),
                method: HwMethod::CastTo,
            });
        }

        match &hw.ty {
            ElabType::Bits(_) => match ident.name.as_str() {
                "repeat" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Repeat,
                }),
                "zextend" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::ZExtend,
                }),
                "asInt" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::AsInt,
                }),
                _ => Val::Invalid,
            },
            ElabType::Int(_) => match ident.name.as_str() {
                "repeat" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Repeat,
                }),
                "zextend" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::ZExtend,
                }),
                "sextend" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::SExtend,
                }),
                "asInt" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::AsInt,
                }),
                "slt" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Slt,
                }),
                "slte" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Slte,
                }),
                "sgt" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Sgt,
                }),
                "sgte" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Sgte,
                }),
                _ => Val::Invalid,
            },
            ElabType::Array { .. } => match ident.name.as_str() {
                "select" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Select,
                }),
                "map" => Val::builtin(Builtin::HwMethod {
                    receiver: Box::new(hw),
                    method: HwMethod::Map,
                }),
                _ => Val::Invalid,
            },
            ElabType::Struct { .. } => {
                if let Some((lo, w, fty)) = hw.ty.struct_field_range(&ident.name) {
                    let fty = fty.clone();
                    return project_hw_slice(hw, lo, w, fty);
                }
                // Try struct getter.
                self.eval_struct_getter(&hw, &ident.name, ident.span, builder)
            }
            _ => Val::Invalid,
        }
    }

    fn eval_struct_getter(
        &mut self,
        receiver: &HwExpr,
        getter_name: &str,
        span: Span,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let ElabType::Struct {
            file_id,
            item_idx,
            ref args,
            ref fields,
            ..
        } = receiver.ty
        else {
            return Val::Invalid;
        };

        let TopLevelItem::Struct(decl) = self.get_item(file_id, item_idx) else {
            return Val::Invalid;
        };
        let Some(getter) = decl.getters.iter().find(|g| g.name.name == getter_name) else {
            self.emit_error(
                "elab_unknown_field",
                span,
                format!("Struct `{}` has no field or getter `{getter_name}`.", decl.name.name),
            );
            return Val::Invalid;
        };

        let mut getter_scope = self.build_struct_param_scope(file_id, decl, args);
        let ret_ty = self.eval_logic_type_opt(
            getter.ty.as_ref(),
            &getter_scope,
            builder.as_deref_mut(),
        );

        // Bind `this`, all fields, and lazy references to all sibling getters.
        let recv_rval = HwExpr::rvalue(receiver.expr.clone(), receiver.ty.clone());
        getter_scope.insert("this", Val::HwExpr(recv_rval.clone()));

        let mut lo = 0u32;
        for (fname, fty) in fields {
            let w = fty.width();
            let fexpr = if w == 0 {
                Expr::Const(BitConst::zero(0))
            } else {
                make_slice(receiver.expr.clone(), lo + w - 1, lo)
            };
            getter_scope.insert(fname.clone(), Val::HwExpr(HwExpr::rvalue(fexpr, fty.clone())));
            lo = lo.saturating_add(w);
        }

        for g in &decl.getters {
            getter_scope.insert(
                g.name.name.clone(),
                Val::StructGetter {
                    receiver: Box::new(recv_rval.clone()),
                    getter_name: g.name.name.clone(),
                },
            );
        }

        let body_val = self.eval_expr(&getter.body, &getter_scope, ret_ty.as_ref(), builder);
        match (body_val, ret_ty) {
            (Val::HwExpr(mut hw), Some(rty)) => {
                hw.ty = rty;
                hw.lvalue = None;
                Val::HwExpr(hw)
            }
            (other, _) => other,
        }
    }

    fn eval_index(
        &mut self,
        base: &AstExpr,
        index: &AstExpr,
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some(base_hw) = self.eval_hw(base, scope, None, builder.as_deref_mut()) else {
            return Val::Invalid;
        };
        let Some(idx_uint) = self.eval_uint(index, scope, builder) else {
            return Val::Invalid;
        };
        let Ok(idx) = u32::try_from(idx_uint) else {
            self.emit_error(
                "elab_index_out_of_bounds",
                span,
                format!("Array index `{idx_uint}` out of bounds."),
            );
            return Val::Invalid;
        };
        let Some((lo, w, elem_ty)) = base_hw.ty.array_elem_range(idx) else {
            self.emit_error(
                "elab_index_out_of_bounds",
                span,
                format!("Array index `{idx}` out of bounds."),
            );
            return Val::Invalid;
        };
        let elem_ty = elem_ty.clone();
        project_hw_slice(base_hw, lo, w, elem_ty)
    }

    fn eval_bit_select_index(
        &mut self,
        expr: &AstExpr,
        base_w: u32,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Option<u32> {
        let idx_uint = self.eval_uint(expr, scope, builder)?;
        let Ok(idx) = u32::try_from(idx_uint) else {
            self.emit_error("elab_select_oob", expr.span(), "Bit index out of range.");
            return None;
        };
        if idx >= base_w {
            self.emit_error(
                "elab_select_oob",
                expr.span(),
                format!("Bit index `{idx}` out of bounds for width `{base_w}`."),
            );
            return None;
        }
        Some(idx)
    }

    fn eval_bit_select(
        &mut self,
        base: &AstExpr,
        ranges: &[BitRange],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some(base_hw) = self.eval_hw(base, scope, None, builder.as_deref_mut()) else {
            return Val::Invalid;
        };
        let (base_w, base_is_int) = match &base_hw.ty {
            ElabType::Bits(w) => (*w, false),
            ElabType::Int(w) => (*w, true),
            _ => {
                self.emit_error(
                    "elab_type_error",
                    base.span(),
                    "Bit-select requires `Bits` or `Int`.",
                );
                return Val::Invalid;
            }
        };

        let mut parts: Vec<Expr> = Vec::new();
        let mut lvalue_parts: Vec<LValue> = Vec::new();
        let mut lvalue_ok = base_hw.lvalue.is_some();
        let mut total_w = 0u32;

        let mut push_lvalue_slice = |lo: u32, sw: u32| {
            if lvalue_ok {
                match base_hw
                    .lvalue
                    .as_ref()
                    .and_then(|t| t.project_slice(lo, sw, base_w))
                {
                    Some(AssignTarget::Single(lv)) => lvalue_parts.push(lv),
                    Some(AssignTarget::Multi(lvs)) => lvalue_parts.extend(lvs),
                    None => lvalue_ok = false,
                }
            }
        };

        for range in ranges {
            let Some(msb) =
                self.eval_bit_select_index(&range.msb, base_w, scope, builder.as_deref_mut())
            else {
                return Val::Invalid;
            };
            let lsb = if let Some(ref lsb_expr) = range.lsb {
                let Some(lsb) =
                    self.eval_bit_select_index(lsb_expr, base_w, scope, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                Some(lsb)
            } else {
                None
            };

            let sw = match lsb {
                Some(lsb) if msb >= lsb => msb - lsb + 1,
                Some(lsb) => lsb - msb + 1,
                None => 1,
            };
            let Some(next_w) =
                self.check_hw_width_u32(total_w.checked_add(sw), span, "Bit-select")
            else {
                return Val::Invalid;
            };
            total_w = next_w;

            match lsb {
                Some(lsb) if msb >= lsb => {
                    parts.push(make_slice(base_hw.expr.clone(), msb, lsb));
                    push_lvalue_slice(lsb, sw);
                }
                Some(lsb) => {
                    // Reversed bit range `x{a:b}` where a < b: emit single-bit slices a, a+1, ..., b MSB-first!
                    for bit in msb..=lsb {
                        parts.push(make_slice(base_hw.expr.clone(), bit, bit));
                        push_lvalue_slice(bit, 1);
                    }
                }
                None => {
                    parts.push(make_slice(base_hw.expr.clone(), msb, msb));
                    push_lvalue_slice(msb, 1);
                }
            }
        }

        if parts.is_empty() {
            self.emit_error("elab_empty_bit_select", span, "Empty bit-select.");
            return Val::Invalid;
        }

        let res_expr = make_concat(parts);
        let res_ty = if base_is_int && total_w > 1 {
            ElabType::Int(total_w)
        } else {
            ElabType::Bits(total_w)
        };
        let lvalue = if lvalue_ok {
            match lvalue_parts.len() {
                0 => None,
                1 => Some(AssignTarget::Single(lvalue_parts.into_iter().next().unwrap())),
                _ => Some(AssignTarget::Multi(lvalue_parts)),
            }
        } else {
            None
        };

        Val::HwExpr(HwExpr {
            expr: res_expr,
            ty: res_ty,
            lvalue,
            is_zero_payload_variant: false,
        })
    }

    fn eval_call(
        &mut self,
        callee: Val,
        args: &[AstExpr],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        match callee {
            Val::Invalid => Val::Invalid,
            Val::Builtin(b) => self.eval_builtin_call(*b, args, span, scope, builder),
            Val::DeclRef(file_id, item_idx) => {
                self.eval_decl_call(file_id, item_idx, args, span, scope, builder)
            }
            Val::Lambda(lam) => {
                let mut call_scope = lam.captured_scope.child();
                for (param, arg_expr) in lam.params.iter().zip(args.iter()) {
                    let v = self.eval_expr(arg_expr, scope, None, builder.as_deref_mut());
                    call_scope.insert(param.name.clone(), v);
                }
                self.eval_expr(&lam.body, &call_scope, None, builder)
            }
            Val::HwExpr(mut hw) if hw.is_zero_payload_variant && args.is_empty() => {
                hw.is_zero_payload_variant = false;
                Val::HwExpr(hw)
            }
            _ => {
                self.emit_error(
                    "elab_not_callable",
                    span,
                    "Target expression is not callable during elaboration.",
                );
                Val::Invalid
            }
        }
    }

    fn eval_decl_call(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        arg_exprs: &[AstExpr],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let mut eval_args = Vec::with_capacity(arg_exprs.len());
        for a in arg_exprs {
            match self.eval_expr(a, scope, None, builder.as_deref_mut()) {
                Val::UInt(n) => eval_args.push(CallArg::UInt(n)),
                Val::Bool(b) => eval_args.push(CallArg::Bool(b)),
                Val::LogicType(t) => eval_args.push(CallArg::LogicType(t)),
                Val::Timing(clk) => {
                    let clk = match builder.as_deref_mut() {
                        Some(b) => self.materialize_timing(&clk, b),
                        None => clk,
                    };
                    eval_args.push(CallArg::Timing(clk));
                }
                Val::Clock(clk) => {
                    let clk = match builder.as_deref_mut() {
                        Some(b) => self.materialize_clock(&clk, b),
                        None => clk,
                    };
                    eval_args.push(CallArg::Clock(clk));
                }
                Val::Invalid => return Val::Invalid,
                _ => {
                    self.emit_error(
                        "elab_invalid_arg",
                        a.span(),
                        "Unsupported argument kind in declaration instantiation.",
                    );
                    return Val::Invalid;
                }
            }
        }

        match self.get_item(file_id, item_idx) {
            TopLevelItem::Struct(_) => {
                match self.instantiate_struct_type(file_id, item_idx, &eval_args, span) {
                    Some(ty) => Val::LogicType(ty),
                    None => Val::Invalid,
                }
            }
            TopLevelItem::Union(_) => {
                match self.instantiate_union_type(file_id, item_idx, &eval_args, span) {
                    Some(ty) => Val::LogicType(ty),
                    None => Val::Invalid,
                }
            }
            TopLevelItem::Interface(_) => {
                match self.instantiate_interface_ref(file_id, item_idx, &eval_args, span) {
                    Some(iref) => Val::InterfaceRef(Box::new(iref)),
                    None => Val::Invalid,
                }
            }
            TopLevelItem::Module(_) => {
                match self.elaborate_module(file_id, item_idx, &eval_args, false, span) {
                    Some(mod_id) => {
                        let TopLevelItem::Module(decl) = self.get_item(file_id, item_idx) else {
                            return Val::Invalid;
                        };
                        let clocks = decl
                            .params
                            .params
                            .iter()
                            .zip(eval_args.iter())
                            .filter_map(|(p, a)| match a {
                                CallArg::Clock(c) => Some((p.name.name.clone(), c.clone())),
                                CallArg::Timing(t) => {
                                    t.clock().map(|c| (p.name.name.clone(), c.clone()))
                                }
                                _ => None,
                            })
                            .collect();
                        let timings = decl
                            .params
                            .params
                            .iter()
                            .zip(eval_args.iter())
                            .filter_map(|(p, a)| match a {
                                CallArg::Timing(t) => Some((p.name.name.clone(), t.clone())),
                                _ => None,
                            })
                            .collect();
                        Val::ModuleSpec(mod_id, clocks, timings)
                    }
                    None => Val::Invalid,
                }
            }
            TopLevelItem::Binding(_) | TopLevelItem::Enum(_) => Val::Invalid,
        }
    }

    fn build_struct_param_scope(
        &self,
        file_id: FileId,
        decl: &StructDecl,
        concrete_args: &[ConcreteArg],
    ) -> Scope {
        let mut scope = self.file_scopes[&file_id].child();
        let mut non_timing_iter = concrete_args.iter();
        for p in &decl.params.params {
            if p.ty.name == "Timing" {
                scope.insert(p.name.name.clone(), Val::Timing(ElabTiming::Constant));
            } else if p.ty.name == "Clock" {
                // Struct and union layouts never depend on a clock.
                continue;
            } else if let Some(arg) = non_timing_iter.next() {
                let v = match arg {
                    ConcreteArg::UInt(n) => Val::UInt(*n),
                    ConcreteArg::Bool(b) => Val::Bool(*b),
                    ConcreteArg::LogicType(t) => Val::LogicType(t.clone()),
                };
                scope.insert(p.name.name.clone(), v);
            }
        }
        scope
    }

    pub(crate) fn instantiate_struct_type(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        args: &[CallArg],
        span: Span,
    ) -> Option<ElabType> {
        let TopLevelItem::Struct(decl) = self.get_item(file_id, item_idx) else {
            return None;
        };
        let mut scope = self.file_scopes[&file_id].child();
        let mut concrete_args = Vec::new();
        for (p, a) in decl.params.params.iter().zip(args.iter()) {
            self.validate_param_arg(&p.name.name, &p.ty.name, a, span);
            scope.insert(p.name.name.clone(), a.to_val());
            if let Some(ca) = a.to_concrete() {
                concrete_args.push(ca);
            }
        }
        let mut fields = Vec::with_capacity(decl.fields.len());
        for f in &decl.fields {
            let fty = self.eval_logic_type_opt(f.ty.as_ref(), &scope, None)?;
            fields.push((f.name.name.clone(), fty));
        }
        let struct_ty = ElabType::Struct {
            file_id,
            item_idx,
            name: decl.name.name.clone(),
            args: concrete_args,
            fields,
        };
        if !self.check_type_width(&struct_ty, span, &format!("Struct `{}`", decl.name.name)) {
            return None;
        }
        Some(struct_ty)
    }

    pub(crate) fn instantiate_union_type(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        args: &[CallArg],
        span: Span,
    ) -> Option<ElabType> {
        let TopLevelItem::Union(decl) = self.get_item(file_id, item_idx) else {
            return None;
        };
        let mut scope = self.file_scopes[&file_id].child();
        for (p, a) in decl.params.params.iter().zip(args.iter()) {
            self.validate_param_arg(&p.name.name, &p.ty.name, a, span);
            scope.insert(p.name.name.clone(), a.to_val());
        }
        let k = decl.variants.len();
        let tag_width = if k <= 1 {
            0
        } else {
            u32::BITS - ((k as u32) - 1).leading_zeros()
        };
        let mut data_width = 0u32;
        let mut variants = Vec::with_capacity(k);
        for (idx, v) in decl.variants.iter().enumerate() {
            let payload = match &v.payload {
                Some(pe) => {
                    let pty = self.eval_logic_type(pe, &scope, None)?;
                    data_width = data_width.max(pty.width());
                    Some(pty)
                }
                None => None,
            };
            variants.push((v.name.name.clone(), idx as u64, payload));
        }
        let union_ty = ElabType::Union {
            file_id: Some((file_id, item_idx)),
            name: decl.name.name.clone(),
            tag_width,
            data_width,
            variants,
        };
        if !self.check_type_width(&union_ty, span, &format!("Union `{}`", decl.name.name)) {
            return None;
        }
        Some(union_ty)
    }

    pub(crate) fn instantiate_interface_ref(
        &mut self,
        file_id: FileId,
        item_idx: usize,
        args: &[CallArg],
        span: Span,
    ) -> Option<InterfaceRefVal> {
        let TopLevelItem::Interface(decl) = self.get_item(file_id, item_idx) else {
            return None;
        };
        let mut scope = self.file_scopes[&file_id].child();
        for (p, a) in decl.params.params.iter().zip(args.iter()) {
            self.validate_param_arg(&p.name.name, &p.ty.name, a, span);
            scope.insert(p.name.name.clone(), a.to_val());
        }
        let mut fields = Vec::new();
        for item in &decl.items {
            match item {
                InterfaceItem::Let { name, expr, .. } => {
                    let val = self.eval_expr(expr, &scope, None, None);
                    scope.insert(name.name.clone(), val);
                }
                InterfaceItem::Field(f) => {
                    let ty = self.eval_logic_type_opt(f.ty.as_ref(), &scope, None)?;
                    let timing = self.eval_timing(&f.timing, &scope, None);
                    fields.push(InterfaceRefField {
                        name: f.name.name.clone(),
                        is_output: f.is_output,
                        ty,
                        timing,
                    });
                }
            }
        }
        Some(InterfaceRefVal {
            iface_type: decl.name.name.clone(),
            fields,
        })
    }

    fn eval_builtin_call(
        &mut self,
        builtin: Builtin,
        args: &[AstExpr],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        match builtin {
            Builtin::Bits => {
                let Some(n) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Some(w) = self.check_hw_width(n, span, "Bits") else {
                    return Val::Invalid;
                };
                Val::LogicType(ElabType::Bits(w))
            }
            Builtin::Int => {
                let Some(n) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Some(w) = self.check_hw_width(n, span, "Int") else {
                    return Val::Invalid;
                };
                Val::LogicType(ElabType::Int(w))
            }
            Builtin::Array => {
                if args.len() != 2 {
                    return Val::Invalid;
                }
                let Some(elem) = self.eval_logic_type(&args[0], scope, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                let Some(len_val) = self.eval_uint(&args[1], scope, builder) else {
                    return Val::Invalid;
                };
                let Some(len) = self.check_hw_width(len_val, span, "Array length") else {
                    return Val::Invalid;
                };
                let arr_ty = ElabType::Array {
                    element: Box::new(elem),
                    length: len,
                };
                if !self.check_type_width(&arr_ty, span, "Array") {
                    return Val::Invalid;
                }
                Val::LogicType(arr_ty)
            }
            Builtin::Option => {
                let Some(inner) = args
                    .first()
                    .and_then(|a| self.eval_logic_type(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let opt_ty = ElabType::option(inner);
                if !self.check_type_width(&opt_ty, span, "Option") {
                    return Val::Invalid;
                }
                Val::LogicType(opt_ty)
            }
            Builtin::Decoupled => {
                let Some(inner) = args
                    .first()
                    .and_then(|a| self.eval_logic_type(a, scope, builder.as_deref_mut()))
                else {
                    return Val::Invalid;
                };
                let clock = args.get(1).and_then(|a| {
                    match self.eval_expr(a, scope, None, builder) {
                        Val::Clock(c) => Some(c),
                        _ => None,
                    }
                });
                let req_ty = ElabType::option(inner);
                if !self.check_type_width(&req_ty, span, "Decoupled") {
                    return Val::Invalid;
                }
                let timing = match clock {
                    Some(c) => ElabTiming::Dynamic { clock: c },
                    None => ElabTiming::Constant,
                };
                Val::InterfaceRef(Box::new(InterfaceRefVal {
                    iface_type: "Decoupled".to_string(),
                    fields: vec![
                        InterfaceRefField {
                            name: "ready".to_string(),
                            is_output: false,
                            ty: ElabType::Bits(1),
                            timing: timing.clone(),
                        },
                        InterfaceRefField {
                            name: "req".to_string(),
                            is_output: true,
                            ty: req_ty,
                            timing,
                        },
                    ],
                }))
            }
            Builtin::Tuple => {
                let mut elems = Vec::with_capacity(args.len());
                for a in args {
                    let Some(ty) = self.eval_logic_type(a, scope, builder.as_deref_mut()) else {
                        return Val::Invalid;
                    };
                    elems.push(ty);
                }
                let tup_ty = ElabType::Tuple(elems);
                if !self.check_type_width(&tup_ty, span, "Tuple") {
                    return Val::Invalid;
                }
                Val::LogicType(tup_ty)
            }
            Builtin::Clog2 => {
                let Some(n_i128) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Ok(n) = u128::try_from(n_i128) else {
                    self.emit_error(
                        "elab_arithmetic_overflow",
                        span,
                        format!("`clog2` argument `{n_i128}` must be non-negative."),
                    );
                    return Val::Invalid;
                };
                Val::UInt(clog2_u128(n) as i128)
            }
            Builtin::Timing => {
                // `Timing(clk)` creates a fresh single-cycle trigger on `clk`.
                let Some(clk_arg) = args.first() else {
                    return Val::Invalid;
                };
                let clk_val = self.eval_expr(clk_arg, scope, None, builder.as_deref_mut());
                match clk_val {
                    Val::Clock(c) => {
                        let trigger = builder
                            .as_deref_mut()
                            .map_or(u32::MAX, ModuleBuilder::alloc_trigger);
                        Val::Timing(ElabTiming::SingleCycle {
                            trigger,
                            offset: 0,
                            clock: c,
                        })
                    }
                    _ => Val::Invalid,
                }
            }
            Builtin::Dynamic => {
                // `Dynamic(clk)` is an untimed dynamic signal on `clk`.
                let Some(clk_arg) = args.first() else {
                    return Val::Invalid;
                };
                match self.eval_expr(clk_arg, scope, None, builder) {
                    Val::Clock(c) => Val::Timing(ElabTiming::Dynamic { clock: c }),
                    _ => Val::Invalid,
                }
            }
            Builtin::Reg => {
                let Some(v) = args
                    .first()
                    .and_then(|a| self.eval_hw(a, scope, None, builder.as_deref_mut()))
                else {
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_reg_outside_module",
                        span,
                        "`Reg(...)` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };
                let w = v.ty.width();
                if w == 0 {
                    return Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), v.ty));
                }
                // Infer the clock directly from the expression's signals so multi-clock lambdas
                // and local shadowing of parameter names work reliably; fall back to the HIR
                // parameter resolution (looked up on the builder, not lexical scope).
                let clock_port = b.expr_clock_port(&v.expr).or_else(|| {
                    match self.checked.hir.resolutions.get(&span) {
                        Some(neo_check::HirResolution::RegClock { param }) => {
                            b.clock_port_for_param(param).map(str::to_string)
                        }
                        _ => None,
                    }
                });
                let Some(clock_port) = clock_port else {
                    self.emit_error(
                        "elab_invalid_clock",
                        span,
                        "Could not determine the clock of `Reg(...)`.",
                    );
                    return Val::Invalid;
                };
                let Some(cycles) = self.reg_cycles(&args[1..], span, scope, b) else {
                    return Val::Invalid;
                };
                // `Reg(x)` on a gated clock updates only on enabled edges.
                let reg_clock = b.expr_clock(&v.expr, &clock_port, &clock_port);
                let reg_clock = self.materialize_clock(&reg_clock, b);
                let clock_port = reg_clock.port.clone();
                let enable = b.clock_enable(&reg_clock);
                // One register per cycle, each fed by the previous one and reset the same way.
                let base_timing = b.expr_timing(&v.expr).unwrap_or_else(|| {
                    neo_ir::IrTiming::Dynamic {
                        clock: clock_port.clone(),
                    }
                });
                let reg_base: Option<String> = match &v.expr {
                    Expr::Signal { id, .. } => {
                        if !b.debug.synthetic_signals.contains(id) {
                            b.signal_name(*id).map(|s| s.to_string())
                        } else {
                            None
                        }
                    }
                    Expr::Slice { operand, hi, lo } => {
                        if let Expr::Signal { id, .. } = operand.as_ref()
                            && !b.debug.synthetic_signals.contains(id)
                            && let (Some(sig_name), Some(hw_ty)) =
                                (b.signal_name(*id), b.signal_hw_type(*id))
                            && let Some(part) = hw_ty.describe_bit_range(*lo, hi - lo + 1)
                        {
                            Some(format!("{sig_name}_{part}"))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let mut out = v.expr;
                let reg_loc = self.span_to_loc(span);
                for step in 1..=cycles {
                    let reg_id = if let Some(base) = &reg_base {
                        let raw = if cycles == 1 {
                            format!("{base}_q")
                        } else {
                            format!("{base}_d{step}")
                        };
                        let name = b.loop_suffixed_name(&raw);
                        b.add_synthetic_signal(&name, SignalKind::Reg, v.ty.to_hw_type())
                    } else {
                        b.add_temp_reg("_reg_", v.ty.to_hw_type())
                    };
                    if let Some(ref loc) = reg_loc {
                        b.set_signal_loc(reg_id, loc.clone());
                        b.set_seq_loc(&clock_port, ClockEdge::Posedge, loc.clone());
                    }
                    b.set_signal_timing(
                        reg_id,
                        base_timing.add_cycles((step as i64).saturating_mul(reg_clock.cycle_scale as i64)),
                    );
                    b.set_signal_gate(reg_id, Some(&reg_clock));
                    b.set_signal_reset(reg_id, Some(&reg_clock));
                    self.plan_anon_reg_reset(
                        reg_id, &v.ty, &reg_clock, &args[1..], span, scope, b,
                    );
                    b.push_seq_block(
                        &clock_port,
                        ClockEdge::Posedge,
                        enable,
                        vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: reg_id },
                            rhs: out,
                        }],
                    );
                    out = Expr::Signal {
                        id: reg_id,
                        width: w,
                    };
                }
                Val::HwExpr(HwExpr::rvalue(out, v.ty))
            }
            Builtin::Synchronize => {
                if args.len() < 2 {
                    return Val::Invalid;
                }
                let Some(v) = self.eval_hw(
                    &args[0],
                    scope,
                    Some(&ElabType::Bits(1)),
                    builder.as_deref_mut(),
                ) else {
                    return Val::Invalid;
                };
                let Val::Clock(dst_clk) =
                    self.eval_expr(&args[1], scope, None, builder.as_deref_mut())
                else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[1].span(),
                        "`Synchronize` destination must be a `Clock`.",
                    );
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_synchronize",
                        span,
                        "`Synchronize(...)` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };
                let w = v.ty.width();
                if w == 0 {
                    return Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), v.ty));
                }
                let Some(stages) = self.sync_stages(&args[2..], span, scope, b) else {
                    return Val::Invalid;
                };
                let dst_clk = self.materialize_clock(&dst_clk, b);
                let sync_base = Self::named_signal_base(b, &v.expr);
                let out = self.emit_unreset_sync_chain(
                    b,
                    &dst_clk,
                    v.expr,
                    &v.ty.to_hw_type(),
                    stages,
                    sync_base.as_deref(),
                    "sync",
                    "_sync_",
                    "synchronizer stage",
                    span,
                );
                Val::HwExpr(HwExpr::rvalue(out, v.ty))
            }
            Builtin::UnsafeCross => {
                if args.len() < 2 {
                    return Val::Invalid;
                }
                let Some(v) = self.eval_hw(&args[0], scope, None, builder.as_deref_mut()) else {
                    return Val::Invalid;
                };
                let Val::Clock(dst_clk) =
                    self.eval_expr(&args[1], scope, None, builder.as_deref_mut())
                else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[1].span(),
                        "`UnsafeCross` destination must be a `Clock`.",
                    );
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_unsafe_cross",
                        span,
                        "`UnsafeCross(...)` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };
                let w = v.ty.width();
                if w == 0 {
                    return Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), v.ty));
                }
                let Some(stages) =
                    self.cross_stages(&args[2..], span, scope, b, 0, 0, "UnsafeCross")
                else {
                    return Val::Invalid;
                };
                if stages == 0 {
                    return Val::HwExpr(HwExpr::rvalue(v.expr, v.ty));
                }
                let dst_clk = self.materialize_clock(&dst_clk, b);
                let sync_base = Self::named_signal_base(b, &v.expr);
                let out = self.emit_unreset_sync_chain(
                    b,
                    &dst_clk,
                    v.expr,
                    &v.ty.to_hw_type(),
                    stages,
                    sync_base.as_deref(),
                    "ucross",
                    "_ucross_",
                    "unsafe cross stage",
                    span,
                );
                Val::HwExpr(HwExpr::rvalue(out, v.ty))
            }
            Builtin::GraySync => {
                if args.len() < 2 {
                    return Val::Invalid;
                }
                let Some(v) = self.eval_hw(&args[0], scope, None, builder.as_deref_mut()) else {
                    return Val::Invalid;
                };
                let Val::Clock(dst_clk) =
                    self.eval_expr(&args[1], scope, None, builder.as_deref_mut())
                else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[1].span(),
                        "`GraySync` destination must be a `Clock`.",
                    );
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_gray_sync",
                        span,
                        "`GraySync(...)` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };
                let w = v.ty.width();
                if w == 0 {
                    return Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), v.ty));
                }
                let Some(stages) = self.cross_stages(&args[2..], span, scope, b, 2, 2, "GraySync")
                else {
                    return Val::Invalid;
                };
                let src_port = b.expr_clock_port(&v.expr).or_else(|| {
                    match self.checked.hir.resolutions.get(&span) {
                        Some(neo_check::HirResolution::RegClock { param }) => {
                            b.clock_port_for_param(param).map(str::to_string)
                        }
                        _ => None,
                    }
                });
                let Some(src_port) = src_port else {
                    self.emit_error(
                        "elab_invalid_clock",
                        span,
                        "Could not determine the source clock of `GraySync(...)`.",
                    );
                    return Val::Invalid;
                };
                let src_clk = b.expr_clock(&v.expr, &src_port, &src_port);
                let src_clk = self.materialize_clock(&src_clk, b);
                b.ensure_clock_port(&src_clk.port);
                let src_en = b.clock_enable(&src_clk);
                let reg_loc = self.span_to_loc(span);
                let bin_sig = match &v.expr {
                    Expr::Signal { id, .. } => *id,
                    _ => {
                        let w_id = b.add_temp_wire("_gray_in_", HwType::Bits { width: w });
                        if let Some(ref loc) = reg_loc {
                            b.set_signal_loc(w_id, loc.clone());
                        }
                        b.set_signal_timing(
                            w_id,
                            IrTiming::Dynamic {
                                clock: src_clk.port.clone(),
                            },
                        );
                        b.push_assign_raw(IrAssign {
                            lhs: LValue::Whole { signal: w_id },
                            rhs: v.expr,
                        });
                        w_id
                    }
                };
                let gray_d = crate::cdc::bin_to_gray_expr(bin_sig, w);
                let gray_reg = b.add_temp_reg("_gray_tx_", HwType::Bits { width: w });
                if let Some(ref loc) = reg_loc {
                    b.set_signal_loc(gray_reg, loc.clone());
                    b.set_seq_loc(&src_clk.port, ClockEdge::Posedge, loc.clone());
                }
                b.set_signal_timing(
                    gray_reg,
                    IrTiming::Dynamic {
                        clock: src_clk.port.clone(),
                    },
                );
                b.set_signal_gate(gray_reg, Some(&src_clk));
                b.set_signal_reset(gray_reg, Some(&src_clk));
                b.set_signal_note(
                    gray_reg,
                    format!("GraySync launch register on {}", src_clk.port),
                );
                b.push_seq_block(
                    &src_clk.port,
                    ClockEdge::Posedge,
                    src_en,
                    vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: gray_reg },
                        rhs: gray_d,
                    }],
                );

                let dst_clk = self.materialize_clock(&dst_clk, b);
                let mut cur = self.emit_unreset_sync_chain(
                    b,
                    &dst_clk,
                    Expr::Signal {
                        id: gray_reg,
                        width: w,
                    },
                    &HwType::Bits { width: w },
                    stages,
                    None,
                    "gray_sync",
                    "_gray_sync_",
                    "GraySync stage",
                    span,
                );
                if w > 1 {
                    let mut shift = 1u32;
                    while shift < w {
                        let shifted = make_concat(vec![
                            Expr::Const(BitConst::zero(shift)),
                            Expr::Slice {
                                operand: Box::new(cur.clone()),
                                hi: w - 1,
                                lo: shift,
                            },
                        ]);
                        let rhs = Expr::Binary {
                            op: BinaryOp::BitXor,
                            lhs: Box::new(cur),
                            rhs: Box::new(shifted),
                            width: w,
                        };
                        let g2b_w = b.add_temp_wire("_g2b_", HwType::Bits { width: w });
                        if let Some(ref loc) = reg_loc {
                            b.set_signal_loc(g2b_w, loc.clone());
                        }
                        b.set_signal_timing(
                            g2b_w,
                            IrTiming::Dynamic {
                                clock: dst_clk.port.clone(),
                            },
                        );
                        b.push_assign_raw(IrAssign {
                            lhs: LValue::Whole { signal: g2b_w },
                            rhs,
                        });
                        cur = Expr::Signal {
                            id: g2b_w,
                            width: w,
                        };
                        shift = shift.saturating_mul(2);
                    }
                }
                Val::HwExpr(HwExpr::rvalue(cur, v.ty))
            }
            Builtin::HandshakeSync => {
                if args.len() < 3 {
                    return Val::Invalid;
                }
                let Some(ty) = self.eval_logic_type(&args[0], scope, builder.as_deref_mut()) else {
                    return Val::Invalid;
                };
                let Val::Clock(src_clk) =
                    self.eval_expr(&args[1], scope, None, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                let Val::Clock(dst_clk) =
                    self.eval_expr(&args[2], scope, None, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_handshake_sync",
                        span,
                        "`HandshakeSync(...)` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };
                let Some(stages) =
                    self.cross_stages(&args[3..], span, scope, b, 2, 2, "HandshakeSync")
                else {
                    return Val::Invalid;
                };
                let src_clk = self.materialize_clock(&src_clk, b);
                let dst_clk = self.materialize_clock(&dst_clk, b);
                let Some((_, src_rst)) = b.clock_reset(&src_clk) else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[1].span(),
                        "`HandshakeSync` requires source clock reset.",
                    );
                    return Val::Invalid;
                };
                let Some((_, dst_rst)) = b.clock_reset(&dst_clk) else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[2].span(),
                        "`HandshakeSync` requires destination clock reset.",
                    );
                    return Val::Invalid;
                };
                let src_gated = b.clock_enable(&src_clk).is_some();
                let dst_gated = b.clock_enable(&dst_clk).is_some();
                let mod_id = self.elaborate_handshake_sync(
                    ty, stages, src_rst, dst_rst, src_gated, dst_gated,
                );
                let mut child_clocks = HashMap::new();
                child_clocks.insert("src_clk".to_string(), src_clk);
                child_clocks.insert("dst_clk".to_string(), dst_clk);
                Val::ModuleSpec(mod_id, child_clocks, HashMap::new())
            }
            Builtin::AsyncFifo => {
                if args.len() < 4 {
                    return Val::Invalid;
                }
                let Some(ty) = self.eval_logic_type(&args[0], scope, builder.as_deref_mut()) else {
                    return Val::Invalid;
                };
                let Some(depth_i128) = self.eval_uint(&args[1], scope, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                let Val::Clock(wr_clk) =
                    self.eval_expr(&args[2], scope, None, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                let Val::Clock(rd_clk) =
                    self.eval_expr(&args[3], scope, None, builder.as_deref_mut())
                else {
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_async_fifo",
                        span,
                        "`AsyncFifo(...)` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };
                let Ok(depth) = u64::try_from(depth_i128) else {
                    self.emit_error(
                        "elab_invalid_async_fifo_depth",
                        args[1].span(),
                        format!("`AsyncFifo` depth must be between 2 and {}, got `{depth_i128}`.", crate::cdc::MAX_ASYNC_FIFO_DEPTH),
                    );
                    return Val::Invalid;
                };
                if !(2..=crate::cdc::MAX_ASYNC_FIFO_DEPTH).contains(&depth) || !depth.is_power_of_two()
                {
                    self.emit_error(
                        "elab_invalid_async_fifo_depth",
                        args[1].span(),
                        format!(
                            "`AsyncFifo` depth must be a power of two between 2 and {}, got `{depth}`.",
                            crate::cdc::MAX_ASYNC_FIFO_DEPTH
                        ),
                    );
                    return Val::Invalid;
                }
                let Some(stages) =
                    self.cross_stages(&args[4..], span, scope, b, 2, 2, "AsyncFifo")
                else {
                    return Val::Invalid;
                };
                let wr_clk = self.materialize_clock(&wr_clk, b);
                let rd_clk = self.materialize_clock(&rd_clk, b);
                let Some((_, wr_rst)) = b.clock_reset(&wr_clk) else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[2].span(),
                        "`AsyncFifo` requires write clock reset.",
                    );
                    return Val::Invalid;
                };
                let Some((_, rd_rst)) = b.clock_reset(&rd_clk) else {
                    self.emit_error(
                        "elab_invalid_clock",
                        args[3].span(),
                        "`AsyncFifo` requires read clock reset.",
                    );
                    return Val::Invalid;
                };
                let wr_gated = b.clock_enable(&wr_clk).is_some();
                let rd_gated = b.clock_enable(&rd_clk).is_some();
                let mod_id = self.elaborate_async_fifo(
                    ty, depth, stages, wr_rst, rd_rst, wr_gated, rd_gated,
                );
                let mut child_clocks = HashMap::new();
                child_clocks.insert("wr_clk".to_string(), wr_clk);
                child_clocks.insert("rd_clk".to_string(), rd_clk);
                Val::ModuleSpec(mod_id, child_clocks, HashMap::new())
            }
            Builtin::ClockDivide { clock } => {
                const MAX_CLOCK_DIVISOR: u64 = 1 << 24;
                let Some(k_arg) = args.first() else {
                    self.emit_error(
                        "elab_invalid_divide",
                        span,
                        "`c.divide(k [, phase: p])` expects a positive divisor `k`.",
                    );
                    return Val::Invalid;
                };
                let mut phase_expr: Option<&AstExpr> = None;
                for extra in &args[1..] {
                    match extra {
                        AstExpr::NamedArg { name, value, .. }
                            if name.name == "phase" && phase_expr.is_none() =>
                        {
                            phase_expr = Some(value);
                        }
                        other => {
                            self.emit_error(
                                "elab_invalid_divide",
                                other.span(),
                                "`divide` takes a divisor `k` and optionally `phase: p`.",
                            );
                            return Val::Invalid;
                        }
                    }
                }
                let Some(k_val) = self.eval_uint(k_arg, scope, builder.as_deref_mut()) else {
                    return Val::Invalid;
                };
                let Ok(k) = u64::try_from(k_val) else {
                    self.emit_error(
                        "elab_invalid_divide",
                        k_arg.span(),
                        format!("Clock divisor `{k_val}` must be between 1 and {MAX_CLOCK_DIVISOR}."),
                    );
                    return Val::Invalid;
                };
                if k == 0 || k > MAX_CLOCK_DIVISOR {
                    self.emit_error(
                        "elab_invalid_divide",
                        k_arg.span(),
                        format!("Clock divisor `{k}` must be between 1 and {MAX_CLOCK_DIVISOR}."),
                    );
                    return Val::Invalid;
                }
                let p = if let Some(pe) = phase_expr {
                    let Some(p_val) = self.eval_uint(pe, scope, builder) else {
                        return Val::Invalid;
                    };
                    match u64::try_from(p_val) {
                        Ok(pv) if pv < k => pv,
                        _ => {
                            self.emit_error(
                                "elab_invalid_divide",
                                pe.span(),
                                format!("Clock phase `{p_val}` must satisfy `0 <= phase < {k}`."),
                            );
                            return Val::Invalid;
                        }
                    }
                } else {
                    0
                };
                if k == 1 && p == 0 {
                    return Val::Clock(clock);
                }
                let (k1, p1) = clock.divide;
                let total = k1
                    .checked_mul(k)
                    .filter(|&tk| tk <= MAX_CLOCK_DIVISOR)
                    .and_then(|tk| k1.checked_mul(p)?.checked_add(p1).map(|tp| (tk, tp)));
                let Some((total_k, total_p)) = total else {
                    self.emit_error(
                        "elab_invalid_divide",
                        span,
                        format!(
                            "Composed clock divisor exceeds maximum supported divisor ({MAX_CLOCK_DIVISOR})."
                        ),
                    );
                    return Val::Invalid;
                };
                Val::Clock(ElabClock {
                    gated: clock.gated || total_k > 1,
                    divide: (total_k, total_p),
                    cycle_scale: clock.cycle_scale.saturating_mul(k),
                    ..clock
                })
            }
            Builtin::ClockGate { clock } => {
                // `c.gate(en)`: `c`, updating its registers only on edges where `en` is 1.
                let Some(en) = args.first().and_then(|a| {
                    self.eval_hw(a, scope, Some(&ElabType::Bits(1)), builder.as_deref_mut())
                }) else {
                    return Val::Invalid;
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_clock",
                        span,
                        "`c.gate(en)` can only be used inside a module body.",
                    );
                    return Val::Invalid;
                };
                let en = b.gate_enable_signal(en.expr);
                let gate = b.gate_signal(&clock, en);
                Val::Clock(ElabClock {
                    gated: true,
                    gate: Some(gate),
                    divide: (1, 0),
                    ..clock
                })
            }
            Builtin::ClockWithResetFrom { clock } => {
                let Some(other_arg) = args.first() else {
                    return Val::Invalid;
                };
                let other = match self.eval_expr(other_arg, scope, None, builder.as_deref_mut()) {
                    Val::Clock(c) => c,
                    Val::Invalid => return Val::Invalid,
                    _ => {
                        self.emit_error(
                            "elab_invalid_clock",
                            other_arg.span(),
                            "Expected a `Clock` argument to `withResetFrom`.",
                        );
                        return Val::Invalid;
                    }
                };
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_invalid_clock",
                        span,
                        "`c.withResetFrom(other)` can only be used inside a module.",
                    );
                    return Val::Invalid;
                };
                let Some((src_rst_sig, _)) = b.clock_reset(&other) else {
                    self.emit_error(
                        "elab_invalid_clock",
                        other_arg.span(),
                        format!("Clock `{}` has no reset for `withResetFrom`.", other.port),
                    );
                    return Val::Invalid;
                };
                let sync_rst = b.ensure_reset_synchronizer(&clock.port, src_rst_sig);
                Val::Clock(ElabClock {
                    reset: Some((neo_ir::IrResetKind::Async, false)),
                    reset_signal: Some(sync_rst),
                    ..clock
                })
            }
            Builtin::TimingOn { timing } => {
                let Some(clk_arg) = args.first() else {
                    self.emit_error(
                        "elab_invalid_clock",
                        span,
                        "`t.on(clk)` expects a destination `Clock` argument.",
                    );
                    return Val::Invalid;
                };
                let target_clk = match self.eval_expr(clk_arg, scope, None, builder) {
                    Val::Clock(c) => c,
                    Val::Invalid => return Val::Invalid,
                    _ => {
                        self.emit_error(
                            "elab_invalid_clock",
                            clk_arg.span(),
                            "Expected a `Clock` argument to `.on(...)`.",
                        );
                        return Val::Invalid;
                    }
                };
                let projected = match timing {
                    ElabTiming::Constant => ElabTiming::Constant,
                    ElabTiming::Dynamic { .. } => ElabTiming::Dynamic { clock: target_clk },
                    ElabTiming::SingleCycle {
                        trigger, offset, ..
                    } => ElabTiming::SingleCycle {
                        trigger,
                        offset,
                        clock: target_clk,
                    },
                };
                Val::Timing(projected)
            }
            Builtin::Connect => {
                if args.len() != 2 {
                    return Val::Void;
                }
                let a = self.eval_expr(&args[0], scope, None, builder.as_deref_mut());
                let b_val = self.eval_expr(&args[1], scope, None, builder.as_deref_mut());
                let (Val::InterfaceInst(ia), Val::InterfaceInst(ib)) = (a, b_val) else {
                    return Val::Void;
                };
                let Some(b) = builder else {
                    return Val::Void;
                };
                self.emit_connect(&ia, &ib, b);
                Val::Void
            }
            Builtin::UnionVariantCtor {
                union_ty,
                tag,
                payload_ty,
            } => {
                let Some(payload) = args
                    .first()
                    .and_then(|a| self.eval_hw(a, scope, Some(&payload_ty), builder))
                else {
                    return Val::Invalid;
                };
                let packed = build_union_variant_expr(&union_ty, tag, Some(payload.expr));
                Val::HwExpr(HwExpr::rvalue(packed, union_ty))
            }
            Builtin::UIntMethod { value, method } => {
                let Some(n) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Some(w) = self.check_hw_width(n, span, "Integer conversion") else {
                    return Val::Invalid;
                };
                let raw = value as u128;
                let ty = match method {
                    UIntMethod::ToBits => ElabType::Bits(w),
                    UIntMethod::ToInt => ElabType::Int(w),
                };
                Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::from_u128(raw, w)), ty))
            }
            Builtin::BoolMethod { value, method } => match method {
                BoolMethod::ToBits => Val::HwExpr(HwExpr::rvalue(
                    Expr::Const(BitConst::from_u64(u64::from(value), 1)),
                    ElabType::Bits(1),
                )),
            },
            Builtin::HwMethod { receiver, method } => {
                self.eval_hw_method(*receiver, method, args, span, scope, builder)
            }
        }
    }

    fn emit_connect(
        &self,
        a: &InterfaceInstVal,
        b: &InterfaceInstVal,
        builder: &mut ModuleBuilder,
    ) {
        for fa in &a.fields {
            let Some(fb) = b.fields.iter().find(|f| f.name == fa.name) else {
                continue;
            };
            let w = fa.ty.width();
            if w == 0 {
                continue;
            }
            let a_is_sink = a.field_is_sink(fa);
            let b_is_sink = b.field_is_sink(fb);
            if a_is_sink && !b_is_sink {
                builder.push_assign(
                    LValue::Whole { signal: fa.signal },
                    Expr::Signal {
                        id: fb.signal,
                        width: w,
                    },
                );
            } else if b_is_sink && !a_is_sink {
                builder.push_assign(
                    LValue::Whole { signal: fb.signal },
                    Expr::Signal {
                        id: fa.signal,
                        width: w,
                    },
                );
            }
        }
    }

    fn eval_hw_method(
        &mut self,
        receiver: HwExpr,
        method: HwMethod,
        args: &[AstExpr],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        match method {
            HwMethod::Operation(op) => self
                .lower_operation(receiver, op, args, span, scope, builder)
                .unwrap_or(Val::Invalid),
            HwMethod::CastTo => {
                let Some(target_ty) = args
                    .first()
                    .and_then(|a| self.eval_logic_type(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                Val::HwExpr(HwExpr::rvalue(receiver.expr, target_ty))
            }
            HwMethod::Repeat => {
                let Some(v) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Some(n) = self.check_hw_width(v, span, "Repeat count") else {
                    return Val::Invalid;
                };
                let ow = receiver.ty.width();
                let Some(res_w) =
                    self.check_hw_width_u32(ow.checked_mul(n), span, "Repeat result")
                else {
                    return Val::Invalid;
                };
                let res_ty = match receiver.ty {
                    ElabType::Int(_) => ElabType::Int(res_w),
                    _ => ElabType::Bits(res_w),
                };
                let expr = if res_w == 0 {
                    Expr::Const(BitConst::zero(0))
                } else if n == 1 {
                    receiver.expr
                } else {
                    Expr::Repeat {
                        operand: Box::new(receiver.expr),
                        count: n,
                        width: res_w,
                    }
                };
                Val::HwExpr(HwExpr::rvalue(expr, res_ty))
            }
            HwMethod::ZExtend => {
                let Some(v) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Some(w2) = self.check_hw_width(v, span, "Zero-extend") else {
                    return Val::Invalid;
                };
                let ow = receiver.ty.width();
                let res_ty = match receiver.ty {
                    ElabType::Int(_) => ElabType::Int(w2),
                    _ => ElabType::Bits(w2),
                };
                let expr = if ow == w2 {
                    receiver.expr
                } else if ow == 0 {
                    Expr::Const(BitConst::zero(w2))
                } else {
                    Expr::ZeroExtend {
                        operand: Box::new(receiver.expr),
                        width: w2,
                    }
                };
                Val::HwExpr(HwExpr::rvalue(expr, res_ty))
            }
            HwMethod::SExtend => {
                let Some(v) = args
                    .first()
                    .and_then(|a| self.eval_uint(a, scope, builder))
                else {
                    return Val::Invalid;
                };
                let Some(w2) = self.check_hw_width(v, span, "Sign-extend") else {
                    return Val::Invalid;
                };
                let ow = receiver.ty.width();
                let expr = if ow == w2 {
                    receiver.expr
                } else if ow == 0 {
                    Expr::Const(BitConst::zero(w2))
                } else {
                    Expr::SignExtend {
                        operand: Box::new(receiver.expr),
                        width: w2,
                    }
                };
                Val::HwExpr(HwExpr::rvalue(expr, ElabType::Int(w2)))
            }
            HwMethod::AsInt => {
                let w = receiver.ty.width();
                Val::HwExpr(HwExpr::rvalue(receiver.expr, ElabType::Int(w)))
            }
            HwMethod::Slt | HwMethod::Slte | HwMethod::Sgt | HwMethod::Sgte => {
                let Some(other) = args
                    .first()
                    .and_then(|a| self.eval_hw(a, scope, Some(&receiver.ty), builder))
                else {
                    return Val::Invalid;
                };
                let op = match method {
                    HwMethod::Slt => BinaryOp::SLt,
                    HwMethod::Slte => BinaryOp::SLte,
                    HwMethod::Sgt => BinaryOp::SGt,
                    HwMethod::Sgte => BinaryOp::SGte,
                    _ => unreachable!(),
                };
                Val::HwExpr(HwExpr::rvalue(
                    Expr::Binary {
                        op,
                        lhs: Box::new(receiver.expr),
                        rhs: Box::new(other.expr),
                        width: 1,
                    },
                    ElabType::Bits(1),
                ))
            }
            HwMethod::Select => {
                let ElabType::Array { element, length } = receiver.ty else {
                    return Val::Invalid;
                };
                let idx_w = clog2_u128(length as u128) as u32;
                let idx_hint = ElabType::Bits(idx_w);
                let Some(idx_hw) = args
                    .first()
                    .and_then(|a| self.eval_hw(a, scope, Some(&idx_hint), builder))
                else {
                    return Val::Invalid;
                };
                let elem_w = element.width();
                if elem_w == 0 {
                    return Val::HwExpr(HwExpr::rvalue(
                        Expr::Const(BitConst::zero(0)),
                        *element,
                    ));
                }
                if length <= 1 {
                    let e0 = array_elem_expr(&receiver.expr, &element, 0);
                    return Val::HwExpr(HwExpr::rvalue(e0, *element));
                }
                let elements: Vec<Expr> = (0..length)
                    .map(|i| array_elem_expr(&receiver.expr, &element, i))
                    .collect();
                Val::HwExpr(HwExpr::rvalue(
                    Expr::Select {
                        index: Box::new(idx_hw.expr),
                        elements,
                        default_zero: true,
                        width: elem_w,
                    },
                    *element,
                ))
            }
            HwMethod::Map => {
                let ElabType::Array { element, length } = receiver.ty else {
                    return Val::Invalid;
                };
                let Some(arg0) = args.first() else {
                    return Val::Invalid;
                };
                let Val::LogicFn(lfn) =
                    self.eval_expr(arg0, scope, None, builder.as_deref_mut())
                else {
                    self.emit_error(
                        "elab_type_error",
                        arg0.span(),
                        "`Array.map` requires a logic function.",
                    );
                    return Val::Invalid;
                };
                let Some((in_name, in_ty)) = lfn.inputs.first().cloned() else {
                    return Val::Invalid;
                };
                let Some((_, out_ty)) = lfn.output.clone() else {
                    return Val::Invalid;
                };
                let res_ty = ElabType::Array {
                    element: Box::new(out_ty.clone()),
                    length,
                };
                let res_w = res_ty.width();
                if res_w == 0 {
                    return Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), res_ty));
                }
                let Some(b) = builder else {
                    self.emit_error(
                        "elab_map_outside_module",
                        span,
                        "`Array.map` cannot be used outside a module body.",
                    );
                    return Val::Invalid;
                };

                let map_sig = b.add_temp_wire("_map_", res_ty.to_hw_type());
                let out_w = out_ty.width();
                let was_inline = b.has_inline_comb();
                let prev_inline = if was_inline {
                    b.add_inline_comb_default_zero(map_sig, res_w);
                    None
                } else {
                    Some(b.begin_inline_comb())
                };
                let saved_pending = b.take_inline_comb_pending();
                let mut all_stmts: Vec<Stmt> = Vec::new();
                for i in 0..length {
                    let elem_expr = array_elem_expr(&receiver.expr, &element, i);
                    let target = if length == 1 {
                        AssignTarget::whole(map_sig)
                    } else {
                        AssignTarget::slice(map_sig, i.saturating_mul(out_w), out_w)
                    };
                    let mut iter_scope = lfn.captured_scope.child();
                    iter_scope.insert(
                        in_name.clone(),
                        Val::HwExpr(HwExpr::rvalue(elem_expr, in_ty.clone())),
                    );
                    self.lower_logic_stmt_expr(
                        &lfn.body,
                        &iter_scope,
                        LogicMode::Comb,
                        Some((&target, &out_ty)),
                        0,
                        b,
                        &mut all_stmts,
                        None,
                    );
                    b.drain_inline_comb(&mut all_stmts);
                }
                b.restore_inline_comb_pending(saved_pending);

                if was_inline {
                    b.push_inline_comb_stmts(all_stmts);
                } else {
                    let mut ic = b.end_inline_comb(prev_inline.flatten());
                    let all_simple_map_assigns = ic.preamble.is_empty()
                        && ic.pending.is_empty()
                        && all_stmts.iter().all(|s| {
                            matches!(s, Stmt::Assign { lhs, .. } if lhs.signal() == map_sig)
                        });
                    if all_simple_map_assigns {
                        for s in all_stmts {
                            if let Stmt::Assign { lhs, rhs } = s {
                                b.push_assign(lhs, rhs);
                            }
                        }
                    } else {
                        let mut combined = ic.preamble;
                        combined.append(&mut ic.pending);
                        combined.append(&mut all_stmts);
                        let comb_idx = b.comb_block_count();
                        b.push_comb_block(Some("map".into()), combined);
                        if b.comb_block_count() > comb_idx
                            && let Some(loc) = self.span_to_loc(span)
                        {
                            b.set_comb_loc(comb_idx, loc);
                        }
                    }
                }

                Val::HwExpr(HwExpr::rvalue(
                    Expr::Signal {
                        id: map_sig,
                        width: res_w,
                    },
                    res_ty,
                ))
            }
        }
    }

    fn eval_unary(
        &mut self,
        op: Operator,
        operand: &AstExpr,
        span: Span,
        scope: &Scope,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let val = self.eval_expr(operand, scope, None, builder);
        match val {
            Val::Invalid => Val::Invalid,
            Val::Bool(b) if op == Operator::Not => Val::Bool(!b),
            Val::HwExpr(hw) => {
                let (ir_op, res_ty) = match op {
                    Operator::BitNot => (UnaryOp::BitNot, hw.ty.clone()),
                    Operator::Not => (UnaryOp::LogNot, ElabType::Bits(1)),
                    Operator::BitAnd => (UnaryOp::RedAnd, ElabType::Bits(1)),
                    Operator::BitOr => (UnaryOp::RedOr, ElabType::Bits(1)),
                    Operator::BitXor => (UnaryOp::RedXor, ElabType::Bits(1)),
                    _ => {
                        self.emit_error(
                            "elab_unsupported_op",
                            span,
                            format!("Unsupported unary operator `{op}`."),
                        );
                        return Val::Invalid;
                    }
                };
                let res_w = res_ty.width();
                Val::HwExpr(HwExpr::rvalue(
                    Expr::Unary {
                        op: ir_op,
                        operand: Box::new(hw.expr),
                        width: res_w,
                    },
                    res_ty,
                ))
            }
            _ => Val::Invalid,
        }
    }

    fn eval_binary(
        &mut self,
        op: Operator,
        lhs_expr: &AstExpr,
        rhs_expr: &AstExpr,
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        // Iteratively unroll flat left-associative binary chains (e.g. `a + a + ... + a`)
        // so long chains don't exhaust `MAX_EVAL_DEPTH` or overflow the Rust call stack.
        let mut chain: Vec<(Operator, &AstExpr, Span)> = vec![(op, rhs_expr, span)];
        let mut cur_lhs = lhs_expr;
        let mut first_op = op;
        while let AstExpr::Binary {
            op: inner_op,
            lhs: inner_lhs,
            rhs: inner_rhs,
            span: inner_span,
        } = cur_lhs
        {
            first_op = *inner_op;
            chain.push((*inner_op, inner_rhs, *inner_span));
            cur_lhs = inner_lhs;
        }

        let one_bit = ElabType::Bits(1);
        let lhs_hint = if matches!(first_op, Operator::And | Operator::Or) {
            Some(&one_bit)
        } else {
            None
        };
        let mut acc = self.eval_expr(cur_lhs, scope, lhs_hint, builder.as_deref_mut());

        for (step_op, step_rhs_expr, step_span) in chain.into_iter().rev() {
            if matches!(acc, Val::Invalid) {
                return Val::Invalid;
            }
            let rhs_hint_owned: Option<ElabType> = match &acc {
                Val::HwExpr(hw)
                    if matches!(
                        step_op,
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
                    Some(hw.ty.clone())
                }
                Val::HwExpr(_) if matches!(step_op, Operator::And | Operator::Or) => {
                    Some(ElabType::Bits(1))
                }
                _ => None,
            };
            let rhs = self.eval_expr(
                step_rhs_expr,
                scope,
                rhs_hint_owned.as_ref(),
                builder.as_deref_mut(),
            );
            acc = self.apply_binary(step_op, acc, rhs, step_span);
        }

        acc
    }

    fn apply_binary(&mut self, op: Operator, lhs: Val, rhs: Val, span: Span) -> Val {
        match (lhs, rhs) {
            (Val::Invalid, _) | (_, Val::Invalid) => Val::Invalid,

            (Val::UInt(a), Val::UInt(b)) => match op {
                Operator::Plus => match a.checked_add(b) {
                    Some(res) if res >= 0 => Val::UInt(res),
                    _ => {
                        self.emit_error(
                            "elab_arithmetic_overflow",
                            span,
                            format!("Compile-time integer addition overflow: `{a} + {b}`."),
                        );
                        Val::Invalid
                    }
                },
                Operator::Minus => match a.checked_sub(b) {
                    Some(res) if res >= 0 => Val::UInt(res),
                    _ => {
                        self.emit_error(
                            "elab_arithmetic_overflow",
                            span,
                            format!("Compile-time integer subtraction overflow/underflow: `{a} - {b}`."),
                        );
                        Val::Invalid
                    }
                },
                Operator::Mul => match a.checked_mul(b) {
                    Some(res) if res >= 0 => Val::UInt(res),
                    _ => {
                        self.emit_error(
                            "elab_arithmetic_overflow",
                            span,
                            format!("Compile-time integer multiplication overflow: `{a} * {b}`."),
                        );
                        Val::Invalid
                    }
                },
                Operator::Div => {
                    if b == 0 {
                        self.emit_error("elab_div_zero", span, "Compile-time division by zero.");
                        Val::Invalid
                    } else {
                        match a.checked_div(b) {
                            Some(res) if res >= 0 => Val::UInt(res),
                            _ => {
                                self.emit_error(
                                    "elab_arithmetic_overflow",
                                    span,
                                    format!("Compile-time integer division overflow: `{a} / {b}`."),
                                );
                                Val::Invalid
                            }
                        }
                    }
                }
                Operator::Mod => {
                    if b == 0 {
                        self.emit_error("elab_div_zero", span, "Compile-time modulo by zero.");
                        Val::Invalid
                    } else {
                        match a.checked_rem(b) {
                            Some(res) if res >= 0 => Val::UInt(res),
                            _ => {
                                self.emit_error(
                                    "elab_arithmetic_overflow",
                                    span,
                                    format!("Compile-time integer modulo overflow: `{a} % {b}`."),
                                );
                                Val::Invalid
                            }
                        }
                    }
                }
                Operator::Lt => Val::Bool(a < b),
                Operator::Le => Val::Bool(a <= b),
                Operator::Gt => Val::Bool(a > b),
                Operator::Ge => Val::Bool(a >= b),
                Operator::Eq => Val::Bool(a == b),
                Operator::Ne => Val::Bool(a != b),
                _ => Val::Invalid,
            },

            (Val::Bool(a), Val::Bool(b)) => match op {
                Operator::And => Val::Bool(a && b),
                Operator::Or => Val::Bool(a || b),
                Operator::BitXor => Val::Bool(a ^ b),
                Operator::Eq => Val::Bool(a == b),
                Operator::Ne => Val::Bool(a != b),
                _ => Val::Invalid,
            },

            (Val::Timing(t), Val::UInt(n)) if op == Operator::Plus => {
                match i64::try_from(n)
                    .ok()
                    .filter(|&d| d >= 0)
                    .and_then(|d| t.checked_add_cycles(d))
                {
                    Some(next) => Val::Timing(next),
                    None => {
                        self.emit_error(
                            "elab_arithmetic_overflow",
                            span,
                            format!("Timing cycle offset overflow: `+{n}`."),
                        );
                        Val::Invalid
                    }
                }
            }

            (Val::Clock(a), Val::Clock(b)) if op == Operator::Eq => Val::Bool(
                a.port == b.port
                    && a.gate == b.gate
                    && a.gated == b.gated
                    && a.divide == b.divide
                    && a.cycle_scale == b.cycle_scale
                    && a.reset_signal == b.reset_signal
                    && a.reset == b.reset,
            ),
            (Val::Clock(a), Val::Clock(b)) if op == Operator::Ne => Val::Bool(
                a.port != b.port
                    || a.gate != b.gate
                    || a.gated != b.gated
                    || a.divide != b.divide
                    || a.cycle_scale != b.cycle_scale
                    || a.reset_signal != b.reset_signal
                    || a.reset != b.reset,
            ),

            (Val::HwExpr(a), Val::HwExpr(b)) => self.eval_hw_binary(op, a, b, span),

            _ => {
                self.emit_error(
                    "elab_unsupported_op",
                    span,
                    format!("Unsupported binary operator `{op}`."),
                );
                Val::Invalid
            }
        }
    }

    fn eval_hw_binary(&mut self, op: Operator, a: HwExpr, b: HwExpr, span: Span) -> Val {
        if op == Operator::Cat {
            let both_int = matches!((&a.ty, &b.ty), (ElabType::Int(_), ElabType::Int(_)));
            let Some(total_w) = self.check_hw_width_u32(
                a.ty.width().checked_add(b.ty.width()),
                span,
                "Concatenation",
            ) else {
                return Val::Invalid;
            };
            let res_ty = if both_int {
                ElabType::Int(total_w)
            } else {
                ElabType::Bits(total_w)
            };
            // `##` is MSB-first: `a` at MSB, `b` at LSB.
            let expr = make_concat(vec![a.expr, b.expr]);
            return Val::HwExpr(HwExpr::rvalue(expr, res_ty));
        }

        let both_int = matches!((&a.ty, &b.ty), (ElabType::Int(_), ElabType::Int(_)));
        let lw = a.ty.width();

        if matches!(op, Operator::Div | Operator::Mod)
            && eval_const_bits(&b.expr).and_then(|c| c.as_u128()) == Some(0)
        {
            self.emit_error(
                "division_by_zero",
                span,
                format!("Hardware `{op}` by constant zero is not allowed."),
            );
            return Val::Invalid;
        }

        let (ir_op, res_ty) = match op {
            Operator::Plus => (BinaryOp::Add, ElabType::Int(lw)),
            Operator::Minus => (BinaryOp::Sub, ElabType::Int(lw)),
            Operator::Mul => (BinaryOp::Mul, ElabType::Int(lw)),
            Operator::Div => (BinaryOp::Div, ElabType::Int(lw)),
            Operator::Mod => (BinaryOp::Rem, ElabType::Int(lw)),
            Operator::BitAnd => (
                BinaryOp::BitAnd,
                if both_int {
                    ElabType::Int(lw)
                } else {
                    ElabType::Bits(lw)
                },
            ),
            Operator::BitOr => (
                BinaryOp::BitOr,
                if both_int {
                    ElabType::Int(lw)
                } else {
                    ElabType::Bits(lw)
                },
            ),
            Operator::BitXor => (
                BinaryOp::BitXor,
                if both_int {
                    ElabType::Int(lw)
                } else {
                    ElabType::Bits(lw)
                },
            ),
            // Logical && / || on 1-bit values lower to BitAnd / BitOr.
            Operator::And => (BinaryOp::BitAnd, ElabType::Bits(1)),
            Operator::Or => (BinaryOp::BitOr, ElabType::Bits(1)),
            Operator::Eq => (BinaryOp::Eq, ElabType::Bits(1)),
            Operator::Ne => (BinaryOp::Neq, ElabType::Bits(1)),
            Operator::Lt => (BinaryOp::ULt, ElabType::Bits(1)),
            Operator::Le => (BinaryOp::ULte, ElabType::Bits(1)),
            Operator::Gt => (BinaryOp::UGt, ElabType::Bits(1)),
            Operator::Ge => (BinaryOp::UGte, ElabType::Bits(1)),
            Operator::Shl => (
                BinaryOp::Shl,
                if both_int {
                    ElabType::Int(lw)
                } else {
                    ElabType::Bits(lw)
                },
            ),
            Operator::Shr => (
                BinaryOp::LShr,
                if both_int {
                    ElabType::Int(lw)
                } else {
                    ElabType::Bits(lw)
                },
            ),
            Operator::Sar => (
                BinaryOp::AShr,
                if both_int {
                    ElabType::Int(lw)
                } else {
                    ElabType::Bits(lw)
                },
            ),
            _ => {
                self.emit_error(
                    "elab_unsupported_op",
                    span,
                    format!("Unsupported hardware binary operator `{op}`."),
                );
                return Val::Invalid;
            }
        };

        let res_w = res_ty.width();
        Val::HwExpr(HwExpr::rvalue(
            Expr::Binary {
                op: ir_op,
                lhs: Box::new(a.expr),
                rhs: Box::new(b.expr),
                width: res_w,
            },
            res_ty,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_ternary(
        &mut self,
        cond_expr: &AstExpr,
        then_expr: &AstExpr,
        else_expr: &AstExpr,
        _span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let one_bit = ElabType::Bits(1);
        let Some(cond_hw) = self.eval_hw(cond_expr, scope, Some(&one_bit), builder.as_deref_mut())
        else {
            return Val::Invalid;
        };
        let Some(then_hw) = self.eval_hw(then_expr, scope, expected_ty, builder.as_deref_mut())
        else {
            return Val::Invalid;
        };
        let Some(else_hw) = self.eval_hw(else_expr, scope, expected_ty, builder) else {
            return Val::Invalid;
        };
        let res_ty = then_hw.ty.join(&else_hw.ty);
        let w = res_ty.width();
        let expr = if w == 0 {
            Expr::Const(BitConst::zero(0))
        } else {
            Expr::Mux {
                cond: Box::new(cond_hw.expr),
                then_val: Box::new(then_hw.expr),
                else_val: Box::new(else_hw.expr),
                width: w,
            }
        };
        Val::HwExpr(HwExpr::rvalue(expr, res_ty))
    }

    fn eval_block_rvalue(
        &mut self,
        block: &BlockExpr,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let mut child = scope.child();
        for stmt in &block.stmts {
            match stmt {
                AstStmt::Let { name, expr, .. } => {
                    let v = self.eval_expr(expr, &child, None, builder.as_deref_mut());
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
                        self.eval_logic_type_opt(ty.as_ref(), &child, builder.as_deref_mut())
                    else {
                        return Val::Invalid;
                    };
                    let sig_timing = self.eval_timing(timing, &child, builder.as_deref_mut());
                    if let Some(ref mut b) = builder {
                        let sig_base = b.loop_suffixed_name(&name.name);
                        let sig_id =
                            b.add_signal(&sig_base, SignalKind::Wire, lty.to_hw_type());
                        if let Some(loc) = self.span_to_loc(name.span) {
                            b.set_signal_loc(sig_id, loc);
                        }
                        b.set_signal_timing(sig_id, sig_timing.to_ir());
                        b.set_signal_gate(sig_id, sig_timing.clock());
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
                                self.eval_hw(init_expr, &child, Some(&lty), Some(*b))
                        {
                            if b.has_inline_comb() {
                                b.add_inline_comb_default_zero(sig_id, lty.width());
                                b.push_inline_comb_stmts(vec![Stmt::Assign {
                                    lhs: LValue::Whole { signal: sig_id },
                                    rhs: rhs_hw.expr,
                                }]);
                            } else {
                                if let Some(loc) = self.span_to_loc(init_expr.span()) {
                                    b.set_assign_loc(sig_id, loc);
                                }
                                b.push_assign(LValue::Whole { signal: sig_id }, rhs_hw.expr);
                            }
                        }
                    }
                }
                AstStmt::ExprStmt { expr, .. } => {
                    self.eval_expr(expr, &child, None, builder.as_deref_mut());
                }
                _ => {}
            }
        }
        match &block.tail {
            Some(tail) => self.eval_expr(tail, &child, expected_ty, builder),
            None => Val::Void,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_if_rvalue(
        &mut self,
        cond_expr: &AstExpr,
        then_branch: &AstExpr,
        else_branch: Option<&AstExpr>,
        _span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let one_bit = ElabType::Bits(1);
        let mut cur_cond = cond_expr;
        let mut cur_then = then_branch;
        let mut cur_else = else_branch;
        let mut hw_arms: Vec<(Expr, HwExpr)> = Vec::new();

        let final_hw = loop {
            let cond_val =
                self.eval_expr(cur_cond, scope, Some(&one_bit), builder.as_deref_mut());
            match cond_val {
                Val::Bool(true) => {
                    if hw_arms.is_empty() {
                        return self.eval_expr(cur_then, scope, expected_ty, builder);
                    }
                    let Some(hw) =
                        self.eval_hw(cur_then, scope, expected_ty, builder.as_deref_mut())
                    else {
                        return Val::Invalid;
                    };
                    break hw;
                }
                Val::Bool(false) => {
                    let Some(eb) = cur_else else {
                        return Val::Void;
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
                        continue;
                    }
                    if hw_arms.is_empty() {
                        return self.eval_expr(eb, scope, expected_ty, builder);
                    }
                    let Some(hw) = self.eval_hw(eb, scope, expected_ty, builder) else {
                        return Val::Invalid;
                    };
                    break hw;
                }
                Val::HwExpr(cond_hw) => {
                    let Some(eb) = cur_else else {
                        return Val::Void;
                    };
                    let Some(then_hw) =
                        self.eval_hw(cur_then, scope, expected_ty, builder.as_deref_mut())
                    else {
                        return Val::Invalid;
                    };
                    hw_arms.push((cond_hw.expr, then_hw));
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
                    let Some(else_hw) = self.eval_hw(eb, scope, expected_ty, builder) else {
                        return Val::Invalid;
                    };
                    break else_hw;
                }
                _ => return Val::Invalid,
            }
        };

        let mut acc = final_hw;
        while let Some((cond_expr, then_hw)) = hw_arms.pop() {
            let res_ty = then_hw.ty.join(&acc.ty);
            let w = res_ty.width();
            let expr = if w == 0 {
                Expr::Const(BitConst::zero(0))
            } else {
                Expr::Mux {
                    cond: Box::new(cond_expr),
                    then_val: Box::new(then_hw.expr),
                    else_val: Box::new(acc.expr),
                    width: w,
                }
            };
            acc = HwExpr::rvalue(expr, res_ty);
        }
        Val::HwExpr(acc)
    }

    fn eval_logic_call_rvalue(
        &mut self,
        callee: &AstExpr,
        args: &[AstExpr],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Val::LogicFn(lfn) = self.eval_expr(callee, scope, None, builder.as_deref_mut()) else {
            return Val::Invalid;
        };
        let mut call_scope = lfn.captured_scope.child();
        for (arg_expr, (pname, pty)) in args.iter().zip(lfn.inputs.iter()) {
            let Some(arg_hw) =
                self.eval_hw(arg_expr, scope, Some(pty), builder.as_deref_mut())
            else {
                return Val::Invalid;
            };
            call_scope.insert(
                pname.clone(),
                Val::HwExpr(HwExpr::rvalue(arg_hw.expr, pty.clone())),
            );
        }

        self.lower_function_body(&lfn, &call_scope, span, builder)
    }

    pub(crate) fn lower_function_body(
        &mut self,
        lfn: &LogicFnVal,
        call_scope: &Scope,
        span: Span,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some((_, out_ty)) = lfn.output.clone() else {
            return Val::Void;
        };
        let Some(b) = builder else {
            self.emit_error(
                "elab_logic_call_outside_module",
                span,
                "Logic function call cannot be evaluated outside a module body.",
            );
            return Val::Invalid;
        };

        let w = out_ty.width();
        if w == 0 {
            return Val::HwExpr(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), out_ty));
        }
        let tmp_sig = b.add_temp_wire("_lfn_", out_ty.to_hw_type());
        let target = AssignTarget::whole(tmp_sig);
        let was_inline = b.has_inline_comb();
        let prev_inline = if was_inline {
            b.add_inline_comb_default_zero(tmp_sig, w);
            None
        } else {
            Some(b.begin_inline_comb())
        };
        let saved_pending = b.take_inline_comb_pending();
        let mut stmts = Vec::new();
        self.lower_logic_stmt_expr(
            &lfn.body,
            call_scope,
            LogicMode::Comb,
            Some((&target, &out_ty)),
            0,
            b,
            &mut stmts,
            None,
        );
        b.drain_inline_comb(&mut stmts);
        b.restore_inline_comb_pending(saved_pending);
        if was_inline {
            b.push_inline_comb_stmts(stmts);
        } else {
            let mut ic = b.end_inline_comb(prev_inline.flatten());
            if ic.preamble.is_empty()
                && ic.pending.is_empty()
                && stmts.len() == 1
                && let Stmt::Assign { lhs, rhs } = &stmts[0]
                && lhs.signal() == tmp_sig
            {
                b.push_assign(lhs.clone(), rhs.clone());
            } else {
                let mut combined = ic.preamble;
                combined.append(&mut ic.pending);
                combined.append(&mut stmts);
                let comb_idx = b.comb_block_count();
                b.push_comb_block(Some("logic_fn".into()), combined);
                if b.comb_block_count() > comb_idx
                    && let Some(loc) = self.span_to_loc(span)
                {
                    b.set_comb_loc(comb_idx, loc);
                }
            }
        }
        Val::HwExpr(HwExpr::rvalue(
            Expr::Signal {
                id: tmp_sig,
                width: w,
            },
            out_ty,
        ))
    }

    /// A masked decoder is a vector of independent comparisons. A successful
    /// match has exactly one set bit because overlapping patterns are rejected.
    pub(crate) fn masked_decode(
        &mut self,
        scr: &mut HwExpr,
        arms: &[neo_syntax::CaseArm],
        scope: &Scope,
        b: &mut ModuleBuilder,
    ) -> Option<(Vec<BitConst>, Vec<String>)> {
        if !arms.iter().any(|arm|matches!(&arm.pattern,CasePattern::Expr(AstExpr::BitString{value,..}) if value.contains('?'))) {return None;}
        let n = arms
            .iter()
            .take_while(|a| matches!(a.pattern, CasePattern::Expr(_)))
            .count();
        let mut comparisons = Vec::new();
        let mut codes = Vec::new();
        let mut raw_patterns = Vec::new();
        for (i, arm) in arms.iter().take(n).enumerate() {
            let CasePattern::Expr(pat) = &arm.pattern else {
                break;
            };
            let (lhs, rhs, pat_label) = if let AstExpr::BitString { value, .. } = pat
                && value.contains('?')
            {
                let mask = BitConst {
                    width: scr.ty.width(),
                    bits: value
                        .chars()
                        .map(|c| if c == '?' { '0' } else { '1' })
                        .collect(),
                };
                let bits = BitConst {
                    width: scr.ty.width(),
                    bits: value.replace('?', "0"),
                };
                (
                    Expr::Binary {
                        op: BinaryOp::BitAnd,
                        lhs: Box::new(scr.expr.clone()),
                        rhs: Box::new(Expr::Const(mask)),
                        width: scr.ty.width(),
                    },
                    Expr::Const(bits),
                    value.clone(),
                )
            } else {
                let rhs = self.eval_hw(pat, scope, Some(&scr.ty), Some(b))?;
                let label = if let AstExpr::BitString { value, .. } = pat {
                    value.clone()
                } else if let Some(c) = neo_ir::opt::fold_const_expr(&rhs.expr) {
                    c.bits
                } else {
                    "_".to_string()
                };
                (scr.expr.clone(), rhs.expr, label)
            };
            comparisons.push(Expr::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                width: 1,
            });
            codes.push(BitConst {
                width: n as u32,
                bits: format!("{}1{}", "0".repeat(i), "0".repeat(n - i - 1)),
            });
            raw_patterns.push(pat_label);
        }
        *scr = HwExpr::rvalue(make_concat(comparisons), ElabType::Bits(n as u32));
        Some((codes, raw_patterns))
    }

    fn with_inline_comb_rvalue(
        &mut self,
        b: &mut ModuleBuilder,
        label: &str,
        span: Span,
        f: impl FnOnce(&mut Self, &mut ModuleBuilder, bool) -> Option<HwExpr>,
    ) -> Val {
        let was_inline = b.has_inline_comb();
        let prev_inline = (!was_inline).then(|| b.begin_inline_comb());

        let result = f(self, b, was_inline);

        if !was_inline {
            let mut ic = b.end_inline_comb(prev_inline.flatten());
            if !ic.pending.is_empty() {
                let mut combined = ic.preamble;
                combined.append(&mut ic.pending);
                let comb_idx = b.comb_block_count();
                b.push_comb_block(Some(label.to_string()), combined);
                if b.comb_block_count() > comb_idx
                    && let Some(loc) = self.span_to_loc(span)
                {
                    b.set_comb_loc(comb_idx, loc);
                }
            }
        }

        result.map_or(Val::Invalid, Val::HwExpr)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_rvalue_case(
        b: &mut ModuleBuilder,
        prefix: &str,
        scrutinee: Expr,
        arm_items: Vec<(BitConst, Vec<Stmt>, HwExpr)>,
        default_arm: Option<(Vec<Stmt>, HwExpr)>,
        expected_ty: Option<&ElabType>,
        acc_ty: Option<ElabType>,
        was_inline: bool,
        loc: Option<neo_ir::IrLoc>,
        masked_patterns: Option<Vec<String>>,
    ) -> Option<HwExpr> {
        let res_ty = expected_ty.cloned().or(acc_ty)?;
        let w = res_ty.width();
        if w == 0 {
            return Some(HwExpr::rvalue(Expr::Const(BitConst::zero(0)), res_ty));
        }
        let tmp_sig = b.add_temp_wire(prefix, res_ty.to_hw_type());
        if let Some(loc) = loc {
            b.set_signal_loc(tmp_sig, loc);
        }
        if let Some(pats) = masked_patterns {
            b.set_masked_case_patterns(tmp_sig, pats);
        }
        let lhs = LValue::Whole { signal: tmp_sig };
        let items: Vec<neo_ir::CaseItem> = arm_items
            .into_iter()
            .map(|(pat, mut stmts, hw)| {
                stmts.push(Stmt::Assign {
                    lhs: lhs.clone(),
                    rhs: hw.expr,
                });
                neo_ir::CaseItem {
                    patterns: vec![pat],
                    stmts,
                }
            })
            .collect();
        let default = default_arm
            .map(|(mut stmts, hw)| {
                stmts.push(Stmt::Assign {
                    lhs: lhs.clone(),
                    rhs: hw.expr,
                });
                stmts
            })
            .unwrap_or_default();
        let case_stmt = Stmt::Case {
            scrutinee,
            unique: false,
            items,
            default,
        };
        if was_inline {
            b.add_inline_comb_default_zero(tmp_sig, w);
        }
        b.push_inline_comb_stmts(vec![case_stmt]);
        Some(HwExpr::rvalue(
            Expr::Signal {
                id: tmp_sig,
                width: w,
            },
            res_ty,
        ))
    }

    fn eval_case_rvalue(
        &mut self,
        scrutinee: &AstExpr,
        arms: &[neo_syntax::CaseArm],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some(b) = builder else {
            self.emit_error(
                "elab_case_outside_module",
                span,
                "`case` expression cannot be evaluated outside a module body.",
            );
            return Val::Invalid;
        };
        let loc = self.span_to_loc(span);
        self.with_inline_comb_rvalue(b, "case", span, |this, b, was_inline| {
            let mut scr_hw = this.eval_hw(scrutinee, scope, None, Some(b))?;
            if scr_hw.ty.width() == 0 {
                let first = arms.first()?;
                let mut hw = this.eval_hw(&first.body, scope, expected_ty, Some(b))?;
                if let Some(ety) = expected_ty {
                    hw.ty = ety.clone();
                }
                hw.lvalue = None;
                return Some(hw);
            }
            let decoded = this.masked_decode(&mut scr_hw, arms, scope, b);

            // Save any pending statements emitted while evaluating `scrutinee` (or earlier siblings)
            // so each arm collects only its own nested inline statements.
            let saved_pending = b.take_inline_comb_pending();

            // Evaluate every arm in a single pass so side-effecting expressions (`Reg`, logic calls,
            // nested blocks) are never duplicated, and join arm types across all branches.
            let mut arm_items: Vec<(BitConst, Vec<Stmt>, HwExpr)> = Vec::new();
            let mut default_arm: Option<(Vec<Stmt>, HwExpr)> = None;
            let mut acc_ty: Option<ElabType> = None;

            for (arm_index, arm) in arms.iter().enumerate() {
                let hint = expected_ty.or(acc_ty.as_ref());
                match &arm.pattern {
                    neo_syntax::CasePattern::Wildcard(_) => {
                        let hw_opt = this.eval_hw(&arm.body, scope, hint, Some(b));
                        let arm_stmts = b.take_inline_comb_pending();
                        if let Some(hw) = hw_opt {
                            join_acc_ty(&mut acc_ty, &hw.ty);
                            default_arm = Some((arm_stmts, hw));
                        }
                        // Arms after a wildcard are shadowed and must not take priority over `default`.
                        break;
                    }
                    neo_syntax::CasePattern::Expr(pat_expr) => {
                        let pat_bits = if let Some((codes, _)) = &decoded {
                            codes[arm_index].clone()
                        } else {
                            let Some(pat_hw) =
                                this.eval_hw(pat_expr, scope, Some(&scr_hw.ty), Some(b))
                            else {
                                let _ = b.take_inline_comb_pending();
                                continue;
                            };
                            let _ = b.take_inline_comb_pending();
                            let Some(pat_bits) = eval_const_bits(&pat_hw.expr) else {
                                this.emit_error(
                                    "elab_non_const_pattern",
                                    pat_expr.span(),
                                    "`case` pattern must evaluate to a compile-time bit constant.",
                                );
                                continue;
                            };
                            pat_bits
                        };
                        let hw_opt = this.eval_hw(&arm.body, scope, hint, Some(b));
                        let arm_stmts = b.take_inline_comb_pending();
                        if let Some(hw) = hw_opt {
                            join_acc_ty(&mut acc_ty, &hw.ty);
                            arm_items.push((pat_bits, arm_stmts, hw));
                        }
                    }
                }
            }
            b.restore_inline_comb_pending(saved_pending);
            let raw_patterns = decoded.map(|(_, p)| p);

            Self::finish_rvalue_case(
                b,
                "_case_",
                scr_hw.expr,
                arm_items,
                default_arm,
                expected_ty,
                acc_ty,
                was_inline,
                loc,
                raw_patterns,
            )
        })
    }

    fn eval_match_rvalue(
        &mut self,
        scrutinee: &AstExpr,
        arms: &[neo_syntax::MatchArm],
        span: Span,
        scope: &Scope,
        expected_ty: Option<&ElabType>,
        builder: Option<&mut ModuleBuilder>,
    ) -> Val {
        let Some(b) = builder else {
            self.emit_error(
                "elab_match_outside_module",
                span,
                "`match` expression cannot be evaluated outside a module body.",
            );
            return Val::Invalid;
        };
        let loc = self.span_to_loc(span);
        self.with_inline_comb_rvalue(b, "match", span, |this, b, was_inline| {
            let scr_hw = this.eval_hw(scrutinee, scope, None, Some(b))?;
            let ElabType::Union {
                tag_width,
                ref variants,
                ..
            } = scr_hw.ty
            else {
                return None;
            };

            if tag_width == 0 {
                // 1-variant union: evaluate only the single matching arm directly.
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
                    .or_else(|| arms.first())?;
                let arm_scope = this.bind_match_arm_scope(&chosen.pattern, &scr_hw, scope);
                let mut hw = this.eval_hw(&chosen.body, &arm_scope, expected_ty, Some(b))?;
                if let Some(ety) = expected_ty {
                    hw.ty = ety.clone();
                }
                return Some(hw);
            }

            let saved_pending = b.take_inline_comb_pending();

            // Evaluate every arm in a single pass and join arm types across all branches.
            let mut arm_items: Vec<(BitConst, Vec<Stmt>, HwExpr)> = Vec::new();
            let mut default_arm: Option<(Vec<Stmt>, HwExpr)> = None;
            let mut acc_ty: Option<ElabType> = None;

            for arm in arms {
                let hint = expected_ty.or(acc_ty.as_ref());
                match &arm.pattern {
                    MatchPattern::Wildcard(_) => {
                        let hw_opt = this.eval_hw(&arm.body, scope, hint, Some(b));
                        let arm_stmts = b.take_inline_comb_pending();
                        if let Some(hw) = hw_opt {
                            join_acc_ty(&mut acc_ty, &hw.ty);
                            default_arm = Some((arm_stmts, hw));
                        }
                        break;
                    }
                    MatchPattern::Variant { name, .. } => {
                        let Some((_, tag, _)) = variants.iter().find(|(n, _, _)| n == &name.name)
                        else {
                            continue;
                        };
                        let arm_scope = this.bind_match_arm_scope(&arm.pattern, &scr_hw, scope);
                        let hw_opt = this.eval_hw(&arm.body, &arm_scope, hint, Some(b));
                        let arm_stmts = b.take_inline_comb_pending();
                        if let Some(hw) = hw_opt {
                            join_acc_ty(&mut acc_ty, &hw.ty);
                            arm_items.push((BitConst::from_u64(*tag, tag_width), arm_stmts, hw));
                        }
                    }
                }
            }
            b.restore_inline_comb_pending(saved_pending);

            let tag_expr = make_slice(scr_hw.expr, tag_width - 1, 0);
            Self::finish_rvalue_case(
                b,
                "_match_",
                tag_expr,
                arm_items,
                default_arm,
                expected_ty,
                acc_ty,
                was_inline,
                loc,
                None,
            )
        })
    }

    pub(crate) fn bind_match_arm_scope(
        &self,
        pattern: &MatchPattern,
        scr_hw: &HwExpr,
        scope: &Scope,
    ) -> Scope {
        let mut arm_scope = scope.child();
        let MatchPattern::Variant {
            name,
            binding: Some(b),
            ..
        } = pattern
        else {
            return arm_scope;
        };
        let ElabType::Union {
            tag_width,
            ref variants,
            ..
        } = scr_hw.ty
        else {
            return arm_scope;
        };
        if let Some((_, _, Some(pty))) = variants.iter().find(|(n, _, _)| n == &name.name) {
            let pw = pty.width();
            let payload_expr = if pw == 0 {
                Expr::Const(BitConst::zero(0))
            } else {
                make_slice(scr_hw.expr.clone(), tag_width + pw - 1, tag_width)
            };
            arm_scope.insert(
                b.name.clone(),
                Val::HwExpr(HwExpr::rvalue(payload_expr, pty.clone())),
            );
        }
        arm_scope
    }

    pub(crate) fn materialize_clock_force(
        &mut self,
        clock: &ElabClock,
        builder: &mut ModuleBuilder,
    ) -> ElabClock {
        if clock.divide.0 > 1
            || clock.gate.is_some()
            || builder.is_gated_port(&clock.port)
        {
            let gate_mod_id = self.ensure_clock_gate_module();
            builder.ensure_clock_gate_net(clock, gate_mod_id)
        } else {
            clock.clone()
        }
    }

    pub(crate) fn materialize_clock(
        &mut self,
        clock: &ElabClock,
        builder: &mut ModuleBuilder,
    ) -> ElabClock {
        if self.options.clock_mode == crate::ClockMode::Clock {
            self.materialize_clock_force(clock, builder)
        } else {
            clock.clone()
        }
    }

    pub(crate) fn materialize_timing(
        &mut self,
        timing: &ElabTiming,
        builder: &mut ModuleBuilder,
    ) -> ElabTiming {
        if self.options.clock_mode != crate::ClockMode::Clock {
            return timing.clone();
        }
        match timing {
            ElabTiming::Constant => ElabTiming::Constant,
            ElabTiming::Dynamic { clock } => ElabTiming::Dynamic {
                clock: self.materialize_clock(clock, builder),
            },
            ElabTiming::SingleCycle {
                trigger,
                offset,
                clock,
            } => ElabTiming::SingleCycle {
                trigger: *trigger,
                offset: *offset,
                clock: self.materialize_clock(clock, builder),
            },
        }
    }

    fn named_signal_base(b: &ModuleBuilder, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Signal { id, .. } if !b.debug.synthetic_signals.contains(id) => {
                b.signal_name(*id).map(str::to_string)
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_unreset_sync_chain(
        &self,
        b: &mut ModuleBuilder,
        dst_clk: &ElabClock,
        input: Expr,
        hw_type: &HwType,
        stages: u32,
        sync_base: Option<&str>,
        name_suffix: &str,
        temp_prefix: &str,
        note_prefix: &str,
        span: Span,
    ) -> Expr {
        b.ensure_clock_port(&dst_clk.port);
        let enable = b.clock_enable(dst_clk);
        let w = hw_type.width();
        let mut out = input;
        let reg_loc = self.span_to_loc(span);
        for step in 1..=stages {
            let reg_id = if let Some(base) = sync_base {
                let raw = format!("{base}_{name_suffix}_{step}");
                let name = b.loop_suffixed_name(&raw);
                b.add_synthetic_signal(&name, SignalKind::Reg, hw_type.clone())
            } else {
                b.add_temp_reg(temp_prefix, hw_type.clone())
            };
            if let Some(ref loc) = reg_loc {
                b.set_signal_loc(reg_id, loc.clone());
                b.set_seq_loc(&dst_clk.port, ClockEdge::Posedge, loc.clone());
            }
            b.set_signal_timing(
                reg_id,
                IrTiming::Dynamic {
                    clock: dst_clk.port.clone(),
                },
            );
            b.set_signal_gate(reg_id, Some(dst_clk));
            b.set_signal_reset(reg_id, Some(dst_clk));
            b.set_signal_note(
                reg_id,
                format!("{note_prefix} {step}/{stages} into {}", dst_clk.port),
            );
            b.push_seq_block(
                &dst_clk.port,
                ClockEdge::Posedge,
                enable,
                vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: reg_id },
                    rhs: out,
                }],
            );
            out = Expr::Signal {
                id: reg_id,
                width: w,
            };
        }
        out
    }
}

// Keep unused-import lints happy if these AST types are referenced through `TopLevelItem`.
#[allow(dead_code)]
fn _touch_ast_types(_: &UnionDecl, _: &InterfaceDecl, _: &CasePattern, _: SignalId) {}
