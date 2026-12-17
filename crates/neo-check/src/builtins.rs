use std::collections::HashMap;

use neo_diag::{Diagnostic, Span};
use neo_syntax::Expr;
use neo_z3::{IntExpr, Validity};

use crate::assign::AssignOutcome;
use crate::checker::Checker;
use crate::scope::Scope;
use crate::timing::{ClockDomain, TimingAssign, TimingJoin, TimingVal};
use crate::types::{
    AssignPath, BoolMethodKind, BuiltinKind, InterfaceFieldInfo, InterfaceInstInfo, InterfaceKind,
    InterfaceRefInfo, LogicTy, LogicValInfo, MetaVal, ModuleInstInfo, ModuleOrigin, TypeArg,
    UIntMethodKind, ValueMethodKind, failing_cond_assignable_to, failing_cond_interface_kind_eq,
    interface_kind_eq, is_assignable_to,
};

impl Checker<'_> {
    /// Constructs the default global scope containing all built-in functions, types, and constants.
    pub(crate) fn make_global_scope(&self) -> Scope {
        let mut scope = Scope::new();
        scope.insert("Bits", MetaVal::BuiltinFn(BuiltinKind::Bits), None);
        scope.insert("Int", MetaVal::BuiltinFn(BuiltinKind::Int), None);
        scope.insert("Array", MetaVal::BuiltinFn(BuiltinKind::Array), None);
        scope.insert("Option", MetaVal::BuiltinFn(BuiltinKind::Option), None);
        scope.insert("Decoupled", MetaVal::BuiltinFn(BuiltinKind::Decoupled), None);
        scope.insert("Tuple", MetaVal::BuiltinFn(BuiltinKind::Tuple), None);
        scope.insert("clog2", MetaVal::BuiltinFn(BuiltinKind::Clog2), None);
        scope.insert("Timing", MetaVal::BuiltinFn(BuiltinKind::Timing), None);
        scope.insert("Dynamic", MetaVal::BuiltinFn(BuiltinKind::Dynamic), None);
        scope.insert("Reg", MetaVal::BuiltinFn(BuiltinKind::Reg), None);
        scope.insert("Synchronize", MetaVal::BuiltinFn(BuiltinKind::Synchronize), None);
        scope.insert("UnsafeCross", MetaVal::BuiltinFn(BuiltinKind::UnsafeCross), None);
        scope.insert("GraySync", MetaVal::BuiltinFn(BuiltinKind::GraySync), None);
        scope.insert("HandshakeSync", MetaVal::BuiltinFn(BuiltinKind::HandshakeSync), None);
        scope.insert("AsyncFifo", MetaVal::BuiltinFn(BuiltinKind::AsyncFifo), None);
        scope.insert("true", MetaVal::Bool(self.ctx.bool_val(true)), None);
        scope.insert("false", MetaVal::Bool(self.ctx.bool_val(false)), None);
        scope
    }

    pub(crate) fn eval_builtin_call(
        &mut self,
        kind: BuiltinKind,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        match kind {
            BuiltinKind::Bits => self.builtin_bits_or_int(false, args, call_span, scope),
            BuiltinKind::Int => self.builtin_bits_or_int(true, args, call_span, scope),
            BuiltinKind::Array => self.builtin_array(args, call_span, scope),
            BuiltinKind::Option => self.builtin_option(args, call_span, scope),
            BuiltinKind::Decoupled => self.builtin_decoupled(args, call_span, scope),
            BuiltinKind::Tuple => self.builtin_tuple(args, scope),
            BuiltinKind::Clog2 => self.builtin_clog2(args, call_span, scope),
            BuiltinKind::Timing => self.builtin_timing(args, call_span, scope),
            BuiltinKind::Dynamic => self.builtin_dynamic(args, call_span, scope),
            BuiltinKind::Reg => self.builtin_reg(args, call_span, scope),
            BuiltinKind::Synchronize => self.builtin_synchronize(args, call_span, scope),
            BuiltinKind::UnsafeCross => self.builtin_unsafe_cross(args, call_span, scope),
            BuiltinKind::GraySync => self.builtin_gray_sync(args, call_span, scope),
            BuiltinKind::HandshakeSync => self.builtin_handshake_sync(args, call_span, scope),
            BuiltinKind::AsyncFifo => self.builtin_async_fifo(args, call_span, scope),
            BuiltinKind::Connect => self.builtin_connect(args, call_span, scope),
            BuiltinKind::ClockDivide { clock } => {
                self.builtin_clock_divide(&clock, args, call_span, scope)
            }
            BuiltinKind::TimingOn { timing } => {
                self.builtin_timing_on(&timing, args, call_span, scope)
            }
            BuiltinKind::ClockGate { clock } => {
                self.builtin_clock_gate(&clock, args, call_span, scope)
            }
            BuiltinKind::ClockWithResetFrom { clock } => {
                self.builtin_clock_with_reset_from(&clock, args, call_span, scope)
            }
            BuiltinKind::UnionVariantCtor {
                union_ty,
                variant_name,
                payload_ty,
            } => self.with_union_payload(|this| {
                this.builtin_union_ctor(union_ty, &variant_name, payload_ty, args, call_span, scope)
            }),
            BuiltinKind::UIntMethod { value, method } => {
                self.builtin_uint_method(value, method, args, call_span, scope)
            }
            BuiltinKind::BoolMethod { value, method } => {
                self.builtin_bool_method(value, method, args, call_span)
            }
            BuiltinKind::LogicValMethod { receiver, method } => {
                self.builtin_logic_method(*receiver, method, args, call_span, scope)
            }
        }
    }

    pub(crate) fn dynamic_address(
        &mut self,
        arg: &Expr,
        scope: &Scope,
        len: &IntExpr,
        method: &str,
    ) -> Option<LogicValInfo> {
        let width = self.clog2_with_axioms(len);
        let hint = LogicTy::Bits(width.clone());
        let (idx, reads) =
            self.collect_ctrl_reads(|this| this.expect_logic_val_arg(arg, scope, Some(&hint)));
        self.record_decision(&reads, crate::context::DecisionKind::Address, arg.span());
        let idx = idx?;
        match &idx.ty {
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                self.require_valid(&w.eq(&width), arg.span(), "type_mismatch", || {
                    format!("`{method}` index must have width `{width}`, got `{w}`.")
                });
            }
            _ => self.check_logic_assignable(&idx.ty, &hint, arg.span()),
        }
        Some(idx)
    }

    pub(crate) fn check_arg_count(&mut self, expected: usize, actual: usize, span: Span) -> bool {
        if expected != actual {
            self.emit_error(
                "argument_count_mismatch",
                span,
                format!("Expected {expected} argument(s), but got {actual}."),
            );
            false
        } else {
            true
        }
    }

    pub(crate) fn expect_uint_arg(&mut self, expr: &Expr, scope: &Scope) -> Option<IntExpr> {
        match self.eval_expr(expr, scope, None) {
            MetaVal::UInt(n) => Some(n),
            MetaVal::Invalid => None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    expr.span(),
                    format!("Expected `UInt`, but got `{}`.", other.kind_name()),
                );
                None
            }
        }
    }

    fn expect_logic_type_arg(&mut self, expr: &Expr, scope: &Scope) -> Option<LogicTy> {
        match self.eval_expr(expr, scope, None) {
            MetaVal::LogicType(ty) => Some(ty),
            MetaVal::Invalid => None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    expr.span(),
                    format!("Expected `LogicType`, but got `{}`.", other.kind_name()),
                );
                None
            }
        }
    }

    pub(crate) fn expect_logic_val_arg(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        hint: Option<&LogicTy>,
    ) -> Option<LogicValInfo> {
        match self.eval_expr(expr, scope, hint) {
            MetaVal::LogicVal(val) => Some(val),
            MetaVal::Invalid => None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    expr.span(),
                    format!("Expected a logic value, but got `{}`.", other.kind_name()),
                );
                None
            }
        }
    }

    fn builtin_bits_or_int(
        &mut self,
        is_int: bool,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(w) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let zero = self.ctx.int_val(0);
        if !self.require_valid(&w.ge(&zero), args[0].span(), "argument_invariant_error", || {
            format!("Bit width `{w}` must be non-negative (>= 0).")
        }) {
            return MetaVal::Invalid;
        }
        if is_int {
            MetaVal::LogicType(LogicTy::Int(w))
        } else {
            MetaVal::LogicType(LogicTy::Bits(w))
        }
    }

    fn builtin_array(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if !self.check_arg_count(2, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let elem = self.expect_logic_type_arg(&args[0], scope);
        let len = self.expect_uint_arg(&args[1], scope);
        let (Some(elem), Some(len)) = (elem, len) else {
            return MetaVal::Invalid;
        };
        let zero = self.ctx.int_val(0);
        if !self.require_valid(
            &len.ge(&zero),
            args[1].span(),
            "argument_invariant_error",
            || format!("Array length `{len}` must be non-negative (>= 0)."),
        ) {
            return MetaVal::Invalid;
        }
        MetaVal::LogicType(LogicTy::Array {
            elem: Box::new(elem),
            len,
        })
    }

    fn builtin_option(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(inner) = self.expect_logic_type_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        MetaVal::LogicType(LogicTy::Option(Box::new(inner)))
    }

    fn make_decoupled_fields(
        &mut self,
        inner: &LogicTy,
        clock: &ClockDomain,
        span: Span,
    ) -> (HashMap<String, InterfaceFieldInfo>, Vec<String>) {
        let mut fields = HashMap::new();
        fields.insert(
            "ready".to_string(),
            InterfaceFieldInfo {
                name: "ready".to_string(),
                is_output: false,
                ty: LogicTy::Bits(self.ctx.int_val(1)),
                timing: TimingVal::Dynamic {
                    clock: clock.clone(),
                },
                span,
            },
        );
        fields.insert(
            "req".to_string(),
            InterfaceFieldInfo {
                name: "req".to_string(),
                is_output: true,
                ty: LogicTy::Option(Box::new(inner.clone())),
                timing: TimingVal::Dynamic {
                    clock: clock.clone(),
                },
                span,
            },
        );
        (fields, vec!["ready".to_string(), "req".to_string()])
    }

    fn builtin_decoupled(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.len() == 1 {
            self.emit_error(
                "missing_clock",
                call_span,
                "`Decoupled` needs the clock its handshake runs on: write `Decoupled(T, clk)`.",
            );
            return MetaVal::Invalid;
        }
        if !self.check_arg_count(2, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let inner = self.expect_logic_type_arg(&args[0], scope);
        let clock = self.expect_clock_arg(&args[1], scope);
        let (Some(inner), Some(clock)) = (inner, clock) else {
            return MetaVal::Invalid;
        };
        let (fields, field_order) = self.make_decoupled_fields(&inner, &clock, call_span);
        MetaVal::InterfaceRef(InterfaceRefInfo {
            kind: InterfaceKind::Decoupled(Box::new(inner.clone())),
            args: vec![TypeArg::LogicType(inner), TypeArg::Clock(clock)],
            fields,
            field_order,
        })
    }

    fn builtin_tuple(&mut self, args: &[Expr], scope: &Scope) -> MetaVal {
        let mut elems = Vec::with_capacity(args.len());
        let mut ok = true;
        for arg in args {
            match self.expect_logic_type_arg(arg, scope) {
                Some(ty) => elems.push(ty),
                None => ok = false,
            }
        }
        if !ok {
            return MetaVal::Invalid;
        }
        MetaVal::LogicType(LogicTy::Tuple(elems))
    }

    fn builtin_clog2(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(n) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let one = self.ctx.int_val(1);
        if !self.require_valid(
            &n.ge(&one),
            args[0].span(),
            "invalid_argument",
            || format!("`clog2` requires an argument >= 1, got `{n}`."),
        ) {
            return MetaVal::Invalid;
        }
        MetaVal::UInt(self.clog2_with_axioms(&n))
    }

    /// Evaluates `expr` as a compile-time `Clock` (`clk`, `t.clock`).
    pub(crate) fn expect_clock_arg(&mut self, expr: &Expr, scope: &Scope) -> Option<ClockDomain> {
        match self.eval_expr(expr, scope, None) {
            MetaVal::Clock(c) => Some(c),
            MetaVal::Invalid => None,
            MetaVal::LogicVal(lv) if lv.ty == LogicTy::Invalid => None,
            MetaVal::Timing(_) => {
                self.emit_error(
                    "invalid_clock",
                    expr.span(),
                    "Expected a `Clock`, but got a `Timing`. Use `.clock` to get a timing's clock (`t.clock`).",
                );
                None
            }
            other => {
                let got = match &other {
                    MetaVal::LogicVal(lv) => self.format_ty(&lv.ty),
                    _ => other.kind_name().to_string(),
                };
                self.emit_error(
                    "invalid_clock",
                    expr.span(),
                    format!(
                        "Expected a `Clock`, but got `{got}`. Clocks are compile-time values: a `clk: Clock` parameter or a timing's clock (`t.clock`)."
                    ),
                );
                None
            }
        }
    }

    fn builtin_timing(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.is_empty() {
            self.emit_error(
                "missing_clock",
                call_span,
                "`Timing` needs the clock its trigger is on: write `Timing(clk)` or `Timing(t.clock)`.",
            );
            return MetaVal::Invalid;
        }
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(clock) = self.expect_clock_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let trigger = self.fresh_trigger();
        if let Some(sched) = clock.aligned_schedule(&self.ctx) {
            self.trigger_schedules.insert(trigger, sched);
        }
        MetaVal::Timing(TimingVal::SingleCycle {
            trigger,
            offset: self.ctx.int_val(0),
            clock,
        })
    }

    /// `c.divide(k[, phase: p])`: derives an aligned divided clock ticking on root cycles
    /// `n mod k == p`, with `k >= 1` and `0 <= p < k` (§4.2 of the clocks spec).
    fn builtin_clock_divide(
        &mut self,
        clock: &ClockDomain,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if args.is_empty() {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`divide` expects a positive divisor `k`, optionally with `phase: p`: `clk.divide(k)` or `clk.divide(k, phase: p)`.",
            );
            return MetaVal::Invalid;
        }
        let mut phase_expr: Option<&Expr> = None;
        for a in &args[1..] {
            match a {
                Expr::NamedArg { name, value, .. }
                    if name.name == "phase" && phase_expr.is_none() =>
                {
                    phase_expr = Some(value);
                }
                other => {
                    self.emit_error(
                        "invalid_divide_argument",
                        other.span(),
                        "`divide` takes a divisor `k` and optionally `phase: p`.",
                    );
                }
            }
        }
        let Some(k) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let one = self.ctx.int_val(1);
        let zero = self.ctx.int_val(0);
        if !self.require_valid(
            &k.ge(&one),
            args[0].span(),
            "argument_invariant_error",
            || format!("`divide` requires a positive divisor (`>= 1`), got `{k}`."),
        ) {
            return MetaVal::Invalid;
        }
        let phase = match phase_expr {
            None => zero,
            Some(pe) => {
                let Some(p) = self.expect_uint_arg(pe, scope) else {
                    return MetaVal::Invalid;
                };
                if !self.require_valid(
                    &p.ge(&zero).and(&p.lt(&k)),
                    pe.span(),
                    "argument_invariant_error",
                    || format!("`divide` phase must satisfy `0 <= phase < {k}`, got `{p}`."),
                ) {
                    return MetaVal::Invalid;
                }
                p
            }
        };
        MetaVal::Clock(self.divided_clock(clock, k, phase))
    }

    /// `t.on(c2)`: views the instant `t` on aligned clock `c2` in the same family when Z3 proves
    /// every tick of `t` falls on an edge of `c2` (§4.3 of the clocks spec).
    fn builtin_timing_on(
        &mut self,
        timing: &TimingVal,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(dst_clk) = self.expect_clock_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        if matches!(dst_clk, ClockDomain::Any) {
            return MetaVal::Timing(TimingVal::Invalid);
        }
        match timing {
            TimingVal::Invalid => MetaVal::Timing(TimingVal::Invalid),
            TimingVal::Constant => MetaVal::Timing(TimingVal::Constant),
            TimingVal::Dynamic { clock: src_clk } => {
                if ClockDomain::in_same_aligned_family(src_clk, &dst_clk) {
                    MetaVal::Timing(TimingVal::Dynamic { clock: dst_clk })
                } else {
                    self.emit_error(
                        "clock_domain_mismatch",
                        call_span,
                        format!(
                            "Cannot view timing in {} on {}: `.on` requires aligned clocks in the same family.",
                            src_clk.describe_domain(),
                            dst_clk.describe_clock()
                        ),
                    );
                    MetaVal::Timing(TimingVal::Invalid)
                }
            }
            TimingVal::SingleCycle {
                trigger,
                offset,
                clock: src_clk,
            } => {
                if ClockDomain::compatible(src_clk, &dst_clk) {
                    return MetaVal::Timing(TimingVal::SingleCycle {
                        trigger: *trigger,
                        offset: offset.clone(),
                        clock: dst_clk,
                    });
                }
                if !ClockDomain::same_aligned_family(src_clk, &dst_clk) {
                    self.emit_error(
                        "clock_domain_mismatch",
                        call_span,
                        format!(
                            "Cannot view timing in {} on {}: `.on` requires aligned clocks in the same family.",
                            src_clk.describe_domain(),
                            dst_clk.describe_clock()
                        ),
                    );
                    return MetaVal::Timing(TimingVal::Invalid);
                }
                match self.check_instant_on_clock(*trigger, offset, &dst_clk) {
                    Validity::Valid => MetaVal::Timing(TimingVal::SingleCycle {
                        trigger: *trigger,
                        offset: offset.clone(),
                        clock: dst_clk,
                    }),
                    Validity::Invalid => {
                        let t_s = self.format_timing(timing);
                        self.emit_error(
                            "unaligned_clock_crossing",
                            call_span,
                            format!(
                                "Timing `{t_s}` is not proven to fall on an edge of {}.",
                                dst_clk.describe_clock()
                            ),
                        );
                        MetaVal::Timing(TimingVal::Invalid)
                    }
                    Validity::Unknown => {
                        let t_s = self.format_timing(timing);
                        self.emit_error(
                            "solver_unknown",
                            call_span,
                            format!(
                                "Z3 solver could not decide whether timing `{t_s}` falls on an edge of {}.",
                                dst_clk.describe_clock()
                            ),
                        );
                        MetaVal::Timing(TimingVal::Invalid)
                    }
                }
            }
        }
    }

    fn builtin_dynamic(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.is_empty() {
            self.emit_error(
                "missing_clock",
                call_span,
                "`Dynamic` needs the clock the value changes on: write `Dynamic(clk)` or `Dynamic(t.clock)`.",
            );
            return MetaVal::Invalid;
        }
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(clock) = self.expect_clock_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        MetaVal::Timing(TimingVal::Dynamic { clock })
    }

    /// `c.gate(en)`: the clock `c`, ticking only on edges where the 1-bit signal `en` is 1
    /// (§4.2 of the clocks spec). `en` is named, so `c.gate(en)` written twice is one clock.
    fn builtin_clock_gate(
        &mut self,
        clock: &ClockDomain,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let arg = &args[0];
        let one_bit = LogicTy::Bits(self.ctx.int_val(1));
        let (val, reads) =
            self.collect_ctrl_reads(|this| this.expect_logic_val_arg(arg, scope, Some(&one_bit)));
        let Some(val) = val else {
            return MetaVal::Invalid;
        };
        self.record_decision(&reads, crate::context::DecisionKind::ClockGate, arg.span());
        self.require_one_bit_condition(&val.ty, arg.span());
        let Expr::Ident(ident) = arg else {
            self.emit_error(
                "clock_gate_enable",
                arg.span(),
                "The enable of `c.gate(en)` must be a named signal. Declare it first, for example `logic en(Dynamic(clk)) = ...;`.",
            );
            return MetaVal::Invalid;
        };
        match val.timing.clock_domain() {
            Some(en_clock) if ClockDomain::readable_in(clock, en_clock) => {}
            Some(ClockDomain::Any) => {}
            Some(en_clock) => {
                self.emit_error(
                    "clock_domain_mismatch",
                    arg.span(),
                    format!(
                        "The enable of a gate on {} must be on that clock, but `{}` is in {}.",
                        clock.describe_clock(),
                        ident.name,
                        en_clock.describe_domain()
                    ),
                );
                return MetaVal::Invalid;
            }
            None => {
                self.emit_error(
                    "clock_gate_enable",
                    arg.span(),
                    format!(
                        "`{}` is a constant. The enable of `c.gate(en)` must be a signal on {}.",
                        ident.name,
                        clock.describe_clock()
                    ),
                );
                return MetaVal::Invalid;
            }
        }
        let def_span = scope.lookup(&ident.name).and_then(|b| b.def_span);
        MetaVal::Clock(self.gated_clock(clock, (ident.name.clone(), def_span)))
    }

    /// `c.withResetFrom(other)`: attaches `other`'s reset to `c` via a 2-stage reset
    /// synchronizer (§5.3 of the clocks spec).
    fn builtin_clock_with_reset_from(
        &mut self,
        clock: &ClockDomain,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(src_clk) = self.expect_clock_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let (
            ClockDomain::Clock {
                has_reset: target_has_reset,
                ..
            },
            ClockDomain::Clock {
                has_reset: src_has_reset,
                ..
            },
        ) = (clock, &src_clk)
        else {
            return MetaVal::Clock(ClockDomain::Any);
        };
        match self.solver.check_validity(src_has_reset) {
            Validity::Valid => {}
            Validity::Invalid => {
                if self.solver.check_validity(&src_has_reset.not()) == Validity::Valid {
                    self.emit_error(
                        "clock_has_no_reset",
                        args[0].span(),
                        format!(
                            "{} has no reset, so `withResetFrom` cannot attach one.",
                            src_clk.describe_clock()
                        ),
                    );
                } else {
                    self.emit_error(
                        "clock_has_no_reset",
                        args[0].span(),
                        format!(
                            "Cannot prove {} has a reset. Add `where {}.hasReset`.",
                            src_clk.describe_clock(),
                            src_clk.name()
                        ),
                    );
                }
                return MetaVal::Invalid;
            }
            Validity::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    args[0].span(),
                    format!(
                        "Z3 solver could not verify whether {} has a reset.",
                        src_clk.describe_clock()
                    ),
                );
                return MetaVal::Invalid;
            }
        }
        if self.solver.check_validity(target_has_reset) == Validity::Valid {
            self.emit_error(
                "clock_already_has_reset",
                call_span,
                format!(
                    "{} already has a reset; `withResetFrom` attaches a reset to a clock that has none.",
                    clock.describe_clock()
                ),
            );
            return MetaVal::Invalid;
        }
        MetaVal::Clock(self.reset_synced_clock(clock, &src_clk))
    }

    /// `Synchronize(x, clk[, stages: n])`: synchronizes a 1-bit signal from any clock into
    /// `Dynamic(clk)` through an unreset flop chain (2 stages by default, `n >= 2`).
    fn builtin_synchronize(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.len() < 2 {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`Synchronize` expects a 1-bit value and a destination clock: `Synchronize(x, clk)` or `Synchronize(x, clk, stages: n)`.",
            );
            return MetaVal::Invalid;
        }
        let mut stages_expr: Option<&Expr> = None;
        for a in &args[2..] {
            match a {
                Expr::NamedArg { name, value, .. }
                    if name.name == "stages" && stages_expr.is_none() =>
                {
                    stages_expr = Some(value);
                }
                other => {
                    self.emit_error(
                        "invalid_synchronize_argument",
                        other.span(),
                        "`Synchronize` takes `(x, clk)` and optionally `stages: n`.",
                    );
                }
            }
        }
        let two = self.ctx.int_val(2);
        if let Some(e) = stages_expr
            && let Some(n) = self.expect_uint_arg(e, scope)
        {
            self.require_valid(&n.ge(&two), e.span(), "argument_invariant_error", || {
                format!("`Synchronize` requires `stages` to be at least 2, got `{n}`.")
            });
        }
        let Some(dst_clk) = self.expect_clock_arg(&args[1], scope) else {
            return MetaVal::Invalid;
        };
        let one_bit = LogicTy::Bits(self.ctx.int_val(1));
        // `Synchronize` crosses clock domains via a flop chain, breaking combinational paths
        // and permitting source reads from any clock domain even inside `seq dst_clk`.
        let prev_comb_sink = self.logic_ctx.comb_read_sink.take();
        let prev_seq_clk = self.logic_ctx.active_seq_clock.take();
        let (val_opt, x_reads) = self
            .collect_ctrl_reads(|this| this.expect_logic_val_arg(&args[0], scope, Some(&one_bit)));
        self.logic_ctx.comb_read_sink = prev_comb_sink;
        self.logic_ctx.active_seq_clock = prev_seq_clk;
        let Some(val) = val_opt else {
            return MetaVal::Invalid;
        };
        let one = self.ctx.int_val(1);
        match &val.ty {
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                if !self.require_valid(&w.eq(&one), args[0].span(), "type_mismatch", || {
                    format!(
                        "`Synchronize` only supports 1-bit values, got width `{w}`. Multi-bit signals cannot be synchronized bit-by-bit."
                    )
                }) {
                    return MetaVal::Invalid;
                }
            }
            LogicTy::Invalid => return MetaVal::Invalid,
            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "type_mismatch",
                    args[0].span(),
                    format!(
                        "`Synchronize` only supports 1-bit `Bits(1)` or `Int(1)` values, got `{tname}`."
                    ),
                );
                return MetaVal::Invalid;
            }
        }
        if val.timing.clock_domain().is_none() && !matches!(val.timing, TimingVal::Invalid) {
            self.emit_error(
                "synchronize_of_constant",
                call_span,
                "`Synchronize` requires a clocked signal; constants already cross clock domains without a synchronizer.",
            );
            return MetaVal::Invalid;
        }
        // Synchronizer flops themselves are unreset (§3.1 / §6.4), while control-decision
        // dependencies still trace back to the source domain across the synchronizer.
        let sid = self.fresh_signal_id();
        let sync_path = AssignPath::signal(sid, "Synchronize(...)");
        self.record_ctrl_edge(&sync_path, &x_reads);
        self.declare_register(
            sid,
            "Synchronize(...)",
            call_span,
            val.ty.clone(),
            crate::types::RegResetDecision::NoReset,
        );
        self.record_ctrl_read(crate::types::CtrlRead {
            fields: Vec::new(),
            root: sync_path.root,
            guarded: false,
            is_union: false,
        });
        let mut result = LogicValInfo::rvalue(val.ty, TimingVal::Dynamic { clock: dst_clk });
        self.check_seq_read_clock(&mut result, call_span);
        MetaVal::LogicVal(result)
    }

    fn parse_stages_arg(
        &mut self,
        extra_args: &[Expr],
        scope: &Scope,
        min_stages: i64,
        builtin_name: &str,
        err_code: &'static str,
        usage: &str,
    ) -> (Option<IntExpr>, bool) {
        let mut stages_expr: Option<&Expr> = None;
        let mut args_ok = true;
        for a in extra_args {
            match a {
                Expr::NamedArg { name, value, .. }
                    if name.name == "stages" && stages_expr.is_none() =>
                {
                    stages_expr = Some(value);
                }
                other => {
                    args_ok = false;
                    self.emit_error(err_code, other.span(), usage);
                }
            }
        }
        let Some(e) = stages_expr else {
            return (None, args_ok);
        };
        let Some(n) = self.expect_uint_arg(e, scope) else {
            return (None, false);
        };
        let min_val = self.ctx.int_val(min_stages);
        let ok = self.require_valid(&n.ge(&min_val), e.span(), "argument_invariant_error", || {
            format!("`{builtin_name}` requires `stages` to be at least {min_stages}, got `{n}`.")
        });
        (ok.then_some(n), args_ok && ok)
    }

    fn require_clock_has_reset(&mut self, clk: &ClockDomain, span: Span, what: &str) -> bool {
        let ClockDomain::Clock { has_reset, .. } = clk else {
            return true;
        };
        match self.solver.check_validity(has_reset) {
            Validity::Valid => true,
            Validity::Invalid => {
                if self.solver.check_validity(&has_reset.not()) == Validity::Valid {
                    self.emit_error(
                        "clock_has_no_reset",
                        span,
                        format!(
                            "{} has no reset, so `{what}` cannot use it.",
                            clk.describe_clock()
                        ),
                    );
                } else {
                    self.emit_error(
                        "clock_has_no_reset",
                        span,
                        format!(
                            "Cannot prove {} has a reset for `{what}`. Add `where {}.hasReset`.",
                            clk.describe_clock(),
                            clk.name()
                        ),
                    );
                }
                false
            }
            Validity::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!(
                        "Z3 solver could not verify whether {} has a reset.",
                        clk.describe_clock()
                    ),
                );
                false
            }
        }
    }

    fn make_cdc_module_inst(
        &mut self,
        builtin_name: &'static str,
        ty: LogicTy,
        src_clk: ClockDomain,
        dst_clk: ClockDomain,
        call_span: Span,
    ) -> MetaVal {
        let mut interfaces = HashMap::new();
        for (iname, is_consumer, clk) in [("enq", true, src_clk), ("deq", false, dst_clk)] {
            let intf_inst_id = self.fresh_inst_id();
            let (fields, field_order) = self.make_decoupled_fields(&ty, &clk, call_span);
            interfaces.insert(
                iname.to_string(),
                InterfaceInstInfo {
                    kind: InterfaceKind::Decoupled(Box::new(ty.clone())),
                    args: vec![TypeArg::LogicType(ty.clone()), TypeArg::Clock(clk)],
                    inst_id: intf_inst_id,
                    inst_name: iname.to_string(),
                    is_consumer,
                    from_submodule: true,
                    fields,
                    field_order,
                    def_span: call_span,
                },
            );
        }
        MetaVal::ModuleInst(ModuleInstInfo {
            origin: ModuleOrigin::Builtin(builtin_name),
            args: Vec::new(),
            inst_id: self.fresh_inst_id(),
            inst_name: builtin_name.to_string(),
            ports: HashMap::new(),
            port_order: Vec::new(),
            clock_outputs: HashMap::new(),
            clock_output_order: Vec::new(),
            interfaces,
            interface_order: vec!["enq".to_string(), "deq".to_string()],
            comb_feedthroughs: Vec::new(),
            def_span: call_span,
        })
    }

    /// `UnsafeCross(x, clk[, stages: n])`: unchecked crossing of any `LogicTy` into
    /// `Dynamic(clk)` (`stages >= 0`, default `0`).
    fn builtin_unsafe_cross(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.len() < 2 {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`UnsafeCross` expects a value and a destination clock: `UnsafeCross(x, clk)` or `UnsafeCross(x, clk, stages: n)`.",
            );
            return MetaVal::Invalid;
        }
        let (stages_opt, _) = self.parse_stages_arg(
            &args[2..],
            scope,
            0,
            "UnsafeCross",
            "invalid_unsafe_cross_argument",
            "`UnsafeCross` takes `(x, clk)` and optionally `stages: n`.",
        );
        let one = self.ctx.int_val(1);
        let breaks_comb = stages_opt
            .as_ref()
            .is_some_and(|n| self.solver.check_validity(&n.ge(&one)) == Validity::Valid);
        let Some(dst_clk) = self.expect_clock_arg(&args[1], scope) else {
            return MetaVal::Invalid;
        };
        let prev_comb_sink = if breaks_comb {
            self.logic_ctx.comb_read_sink.take()
        } else {
            None
        };
        let prev_seq_clk = self.logic_ctx.active_seq_clock.take();
        let (val_opt, x_reads) =
            self.collect_ctrl_reads(|this| this.expect_logic_val_arg(&args[0], scope, None));
        self.logic_ctx.active_seq_clock = prev_seq_clk;
        if breaks_comb {
            self.logic_ctx.comb_read_sink = prev_comb_sink;
        }
        let Some(val) = val_opt else {
            return MetaVal::Invalid;
        };
        if matches!(val.ty, LogicTy::Invalid) {
            return MetaVal::Invalid;
        }
        if val.timing.clock_domain().is_none() && !matches!(val.timing, TimingVal::Invalid) {
            self.emit_error(
                "unsafe_cross_of_constant",
                call_span,
                "`UnsafeCross` requires a clocked signal; constants already cross clock domains without crossing logic.",
            );
            return MetaVal::Invalid;
        }
        let sid = self.fresh_signal_id();
        let sync_path = AssignPath::signal(sid, "UnsafeCross(...)");
        self.record_ctrl_edge(&sync_path, &x_reads);
        if breaks_comb {
            self.declare_register(
                sid,
                "UnsafeCross(...)",
                call_span,
                val.ty.clone(),
                crate::types::RegResetDecision::NoReset,
            );
        }
        self.record_ctrl_read(crate::types::CtrlRead {
            fields: Vec::new(),
            root: sync_path.root,
            guarded: false,
            is_union: false,
        });
        let propagated_path = if !breaks_comb {
            val.effective_path().cloned()
        } else {
            None
        };
        let mut result = LogicValInfo::rvalue(val.ty, TimingVal::Dynamic { clock: dst_clk });
        result.read_path = propagated_path;
        self.check_seq_read_clock(&mut result, call_span);
        MetaVal::LogicVal(result)
    }

    /// `GraySync(x, clk[, stages: n])`: Gray-coded synchronizer for `Bits(w)` or `Int(w)` with
    /// `w >= 1` and `stages >= 2` (default `2`).
    fn builtin_gray_sync(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.len() < 2 {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`GraySync` expects a value and a destination clock: `GraySync(x, clk)` or `GraySync(x, clk, stages: n)`.",
            );
            return MetaVal::Invalid;
        }
        self.parse_stages_arg(
            &args[2..],
            scope,
            2,
            "GraySync",
            "invalid_gray_sync_argument",
            "`GraySync` takes `(x, clk)` and optionally `stages: n`.",
        );
        let Some(dst_clk) = self.expect_clock_arg(&args[1], scope) else {
            return MetaVal::Invalid;
        };
        let prev_comb_sink = self.logic_ctx.comb_read_sink.take();
        let prev_seq_clk = self.logic_ctx.active_seq_clock.take();
        let (val_opt, x_reads) =
            self.collect_ctrl_reads(|this| this.expect_logic_val_arg(&args[0], scope, None));
        self.logic_ctx.comb_read_sink = prev_comb_sink;
        self.logic_ctx.active_seq_clock = prev_seq_clk;
        let Some(val) = val_opt else {
            return MetaVal::Invalid;
        };
        let one = self.ctx.int_val(1);
        match &val.ty {
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                if !self.require_valid(&w.ge(&one), args[0].span(), "type_mismatch", || {
                    format!("`GraySync` requires width >= 1, got `{w}`.")
                }) {
                    return MetaVal::Invalid;
                }
            }
            LogicTy::Invalid => return MetaVal::Invalid,
            other => {
                let tname = self.format_ty(other);
                self.emit_error(
                    "type_mismatch",
                    args[0].span(),
                    format!("`GraySync` only supports `Bits(w)` or `Int(w)` values, got `{tname}`."),
                );
                return MetaVal::Invalid;
            }
        }
        match val.timing.clock_domain() {
            Some(ClockDomain::Clock {
                param: Some(param), ..
            }) => {
                self.hir.record_resolution(
                    call_span,
                    crate::hir::HirResolution::RegClock {
                        param: param.clone(),
                    },
                );
            }
            Some(_) => {}
            None => {
                if !matches!(val.timing, TimingVal::Invalid) {
                    self.emit_error(
                        "graysync_of_constant",
                        call_span,
                        "`GraySync` requires a clocked signal; constants already cross clock domains without a synchronizer.",
                    );
                }
                return MetaVal::Invalid;
            }
        }
        let sid = self.fresh_signal_id();
        let sync_path = AssignPath::signal(sid, "GraySync(...)");
        self.record_ctrl_edge(&sync_path, &x_reads);
        self.declare_register(
            sid,
            "GraySync(...)",
            call_span,
            val.ty.clone(),
            crate::types::RegResetDecision::NoReset,
        );
        self.record_ctrl_read(crate::types::CtrlRead {
            fields: Vec::new(),
            root: sync_path.root,
            guarded: false,
            is_union: false,
        });
        let mut result = LogicValInfo::rvalue(val.ty, TimingVal::Dynamic { clock: dst_clk });
        self.check_seq_read_clock(&mut result, call_span);
        MetaVal::LogicVal(result)
    }

    /// `HandshakeSync(T, src_clk, dst_clk[, stages: n])`: closed-loop toggle-handshake module
    /// with `enq: Decoupled(T, src_clk)` and `deq: Decoupled(T, dst_clk)`.
    fn builtin_handshake_sync(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.len() < 3 {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`HandshakeSync` expects `(T, src_clk, dst_clk)` and optionally `stages: n`.",
            );
            return MetaVal::Invalid;
        }
        let (_, stages_ok) = self.parse_stages_arg(
            &args[3..],
            scope,
            2,
            "HandshakeSync",
            "invalid_handshake_sync_argument",
            "`HandshakeSync` takes `(T, src_clk, dst_clk)` and optionally `stages: n`.",
        );
        let ty = self.expect_logic_type_arg(&args[0], scope);
        let src_clk = self.expect_clock_arg(&args[1], scope);
        let dst_clk = self.expect_clock_arg(&args[2], scope);
        let (Some(ty), Some(src_clk), Some(dst_clk)) = (ty, src_clk, dst_clk) else {
            return MetaVal::Invalid;
        };
        let src_ok = self.require_clock_has_reset(&src_clk, args[1].span(), "HandshakeSync");
        let dst_ok = self.require_clock_has_reset(&dst_clk, args[2].span(), "HandshakeSync");
        if !stages_ok || !src_ok || !dst_ok {
            return MetaVal::Invalid;
        }
        self.make_cdc_module_inst("HandshakeSync", ty, src_clk, dst_clk, call_span)
    }

    /// `AsyncFifo(T, depth, wr_clk, rd_clk[, stages: n])`: Gray-coded asynchronous FIFO module
    /// (`depth >= 2` power of two, `stages >= 2`).
    fn builtin_async_fifo(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.len() < 4 {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`AsyncFifo` expects `(T, depth, wr_clk, rd_clk)` and optionally `stages: n`.",
            );
            return MetaVal::Invalid;
        }
        let (_, stages_ok) = self.parse_stages_arg(
            &args[4..],
            scope,
            2,
            "AsyncFifo",
            "invalid_async_fifo_argument",
            "`AsyncFifo` takes `(T, depth, wr_clk, rd_clk)` and optionally `stages: n`.",
        );
        let ty = self.expect_logic_type_arg(&args[0], scope);
        let depth = self.expect_uint_arg(&args[1], scope);
        let wr_clk = self.expect_clock_arg(&args[2], scope);
        let rd_clk = self.expect_clock_arg(&args[3], scope);
        let depth_ok = depth.as_ref().is_some_and(|d| {
            let one = self.ctx.int_val(1);
            let two = self.ctx.int_val(2);
            let d_plus_1 = d.add(&one);
            let log_dp1 = self.clog2_with_axioms(&d_plus_1);
            let log_d_p1 = self.clog2_with_axioms(d).add(&one);
            let pow2 = d.ge(&two).and(&log_dp1.eq(&log_d_p1));
            self.require_valid(&pow2, args[1].span(), "argument_invariant_error", || {
                format!("`AsyncFifo` requires `depth` to be a power of two >= 2, got `{d}`.")
            })
        });
        let (Some(ty), Some(_), Some(wr_clk), Some(rd_clk)) = (ty, depth, wr_clk, rd_clk) else {
            return MetaVal::Invalid;
        };
        let wr_ok = self.require_clock_has_reset(&wr_clk, args[2].span(), "AsyncFifo");
        let rd_ok = self.require_clock_has_reset(&rd_clk, args[3].span(), "AsyncFifo");
        if !stages_ok || !depth_ok || !wr_ok || !rd_ok {
            return MetaVal::Invalid;
        }
        self.make_cdc_module_inst("AsyncFifo", ty, wr_clk, rd_clk, call_span)
    }

    fn builtin_reg(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if args.is_empty() {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                "`Reg` expects a value: `Reg(x)`, optionally with `cycles: n` and `reset: v` or `noreset`.",
            );
            return MetaVal::Invalid;
        }
        let mut reset_expr: Option<&Expr> = None;
        let mut noreset = false;
        let mut cycles_expr: Option<&Expr> = None;
        for a in &args[1..] {
            match a {
                Expr::NamedArg { name, value, .. }
                    if name.name == "cycles" && cycles_expr.is_none() =>
                {
                    cycles_expr = Some(value);
                }
                Expr::NamedArg { name, value, .. } if name.name == "reset" && reset_expr.is_none() => {
                    reset_expr = Some(value);
                }
                Expr::Ident(id) if id.name == "noreset" && !noreset => noreset = true,
                other => {
                    self.emit_error(
                        "invalid_reg_argument",
                        other.span(),
                        "`Reg` takes a value, then optionally `cycles: n` and `reset: v` or `noreset`.",
                    );
                }
            }
        }
        if noreset && reset_expr.is_some() {
            self.emit_error(
                "invalid_reg_argument",
                call_span,
                "A register can't have both a reset value and `noreset`.",
            );
        }
        let one = self.ctx.int_val(1);
        // With an invalid `cycles`, keep checking the rest of the call but poison the result's
        // timing so that the caller doesn't see a follow-up timing error.
        let cycles = match cycles_expr {
            None => Some(one),
            Some(e) => self.expect_uint_arg(e, scope).filter(|n| {
                self.require_valid(
                    &n.ge(&one),
                    e.span(),
                    "argument_invariant_error",
                    || format!("`Reg` requires `cycles` to be at least 1, got `{n}`."),
                )
            }),
        };
        // `Reg(...)` introduces a clock-edge register, breaking combinational dependency paths.
        let prev_comb_sink = self.logic_ctx.comb_read_sink.take();
        let (val_opt, x_reads) =
            self.collect_ctrl_reads(|this| this.expect_logic_val_arg(&args[0], scope, None));
        self.logic_ctx.comb_read_sink = prev_comb_sink;
        let Some(val) = val_opt else {
            return MetaVal::Invalid;
        };
        // `Reg(x)` registers on `x`'s clock, so `x` must have one.
        match val.timing.clock_domain() {
            Some(ClockDomain::Clock { param, .. }) => {
                if let Some(param) = param {
                    self.hir.record_resolution(
                        call_span,
                        crate::hir::HirResolution::RegClock {
                            param: param.clone(),
                        },
                    );
                }
            }
            Some(ClockDomain::Any) => {}
            None => {
                if !matches!(val.timing, TimingVal::Invalid) {
                    self.emit_error(
                        "reg_of_constant",
                        call_span,
                        "`Reg(...)` of a constant has no clock to register on. Give the value a timing on a clock first.",
                    );
                }
                return MetaVal::Invalid;
            }
        }
        // The register is anonymous: track it as its own signal for the reset rules.
        let sid = self.fresh_signal_id();
        let reg_path = AssignPath::signal(sid, "Reg(...)");
        self.record_ctrl_edge(&reg_path, &x_reads);
        let decision = if noreset {
            crate::types::RegResetDecision::NoReset
        } else if let Some(v) = reset_expr {
            self.warn_ineffective_reset(&val.timing, v.span());
            self.check_reset_value(v, &val.ty, scope)
        } else {
            self.default_reset_decision(&val.ty)
        };
        self.declare_register(sid, "Reg(...)", call_span, val.ty.clone(), decision);
        self.record_ctrl_read(crate::types::CtrlRead {
            fields: Vec::new(),
            root: reg_path.root,
            guarded: false,
            is_union: crate::regs::ty_can_carry_tag(&val.ty),
        });
        let timing = match cycles {
            Some(n) => val.timing.add_cycles(&n, &self.ctx),
            None => TimingVal::Invalid,
        };
        MetaVal::LogicVal(LogicValInfo::rvalue(val.ty, timing))
    }

    fn builtin_connect(&mut self, args: &[Expr], call_span: Span, scope: &Scope) -> MetaVal {
        if self.logic_ctx.in_logic_block {
            self.emit_error(
                "nested_logic_block",
                call_span,
                "`connect(...)` must be called at the top level of a module, not inside a `comb`/`seq` block.",
            );
        }
        if !self.check_arg_count(2, args.len(), call_span) {
            return MetaVal::Void;
        }
        let a = self.eval_expr(&args[0], scope, None);
        let b = self.eval_expr(&args[1], scope, None);

        let a_intf = match a {
            MetaVal::InterfaceInst(info) => info,
            MetaVal::Invalid => return MetaVal::Void,
            other => {
                self.emit_error(
                    "type_mismatch",
                    args[0].span(),
                    format!(
                        "Expected an interface instance in `connect`, but got `{}`.",
                        other.kind_name()
                    ),
                );
                return MetaVal::Void;
            }
        };
        let b_intf = match b {
            MetaVal::InterfaceInst(info) => info,
            MetaVal::Invalid => return MetaVal::Void,
            other => {
                self.emit_error(
                    "type_mismatch",
                    args[1].span(),
                    format!(
                        "Expected an interface instance in `connect`, but got `{}`.",
                        other.kind_name()
                    ),
                );
                return MetaVal::Void;
            }
        };

        match interface_kind_eq(
            &a_intf.kind,
            &a_intf.args,
            &b_intf.kind,
            &b_intf.args,
            &self.solver,
        ) {
            Validity::Valid => {}
            Validity::Invalid => {
                let cond = failing_cond_interface_kind_eq(
                    &a_intf.kind,
                    &a_intf.args,
                    &b_intf.kind,
                    &b_intf.args,
                    &self.solver,
                );
                self.emit_error_with_opt_counterexample(
                    "connect_type_mismatch",
                    call_span,
                    "Cannot connect interfaces of different types or parameter arguments.",
                    cond.as_ref(),
                );
                return MetaVal::Void;
            }
            Validity::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    call_span,
                    "Z3 solver could not prove the connected interfaces have equal parameters.",
                );
                return MetaVal::Void;
            }
        }

        if a_intf.effective_is_consumer() == b_intf.effective_is_consumer() {
            self.emit_error(
                "connect_same_direction",
                call_span,
                format!(
                    "Cannot connect `{}` and `{}`: both have the same effective interface direction.",
                    a_intf.inst_name, b_intf.inst_name
                ),
            );
            return MetaVal::Void;
        }

        // Each pair of connected fields must be in the same clock domain. Interface parameters
        // don't capture this on their own: a field's timing may name a clock (`Dynamic(clk)`)
        // that isn't an interface parameter.
        for field_name in &a_intf.field_order {
            let (Some(a_field), Some(b_field)) =
                (a_intf.fields.get(field_name), b_intf.fields.get(field_name))
            else {
                continue;
            };
            if let (Some(ca), Some(cb)) =
                (a_field.timing.clock_domain(), b_field.timing.clock_domain())
                && !ClockDomain::compatible(ca, cb)
            {
                self.emit_error(
                    "clock_domain_mismatch",
                    call_span,
                    format!(
                        "Cannot connect `{}.{field_name}` in clock domain `{ca}` to `{}.{field_name}` in clock domain `{cb}`.",
                        a_intf.inst_name, b_intf.inst_name
                    ),
                );
                // Still mark the fields as driven below to avoid cascading undriven warnings.
                break;
            }
        }

        // Mark all assignable fields on both sides as driven in the active module's assign tracker,
        // and record combinational dependencies between connected interface fields.
        let mut paths = Vec::new();
        for field_name in &a_intf.field_order {
            let (Some(a_field), Some(b_field)) =
                (a_intf.fields.get(field_name), b_intf.fields.get(field_name))
            else {
                continue;
            };
            let a_path = AssignPath::interface_field(
                a_intf.inst_id,
                a_intf.inst_name.clone(),
                a_field.name.clone(),
            );
            let b_path = AssignPath::interface_field(
                b_intf.inst_id,
                b_intf.inst_name.clone(),
                b_field.name.clone(),
            );
            let (dst_path, src_path, field_ty) = if a_intf.field_is_assignable(a_field) {
                (a_path, b_path, &a_field.ty)
            } else if b_intf.field_is_assignable(b_field) {
                (b_path, a_path, &b_field.ty)
            } else {
                continue;
            };
            let stamped_dst = self.stamp_path(&dst_path);
            let stamped_src = self.stamp_path(&src_path);
            paths.push(stamped_dst.clone());
            self.record_ctrl_edge(
                &stamped_dst,
                &[(
                    crate::types::CtrlRead {
                        fields: Vec::new(),
                        root: stamped_src.root.clone(),
                        guarded: false,
                        is_union: crate::regs::ty_can_carry_tag(field_ty),
                    },
                    false,
                )],
            );
            self.record_comb_dep(stamped_dst, vec![stamped_src], call_span);
        }

        if let Some(mut tracker) = self.mod_ctx.assigns.take() {
            for path in paths {
                match tracker.record(path.clone(), &self.solver) {
                    AssignOutcome::Ok => {}
                    AssignOutcome::Conflict => {
                        self.emit_error(
                            "multi_assignment",
                            call_span,
                            format!(
                                "Interface signal `{}` may have already been assigned.",
                                path.display_name()
                            ),
                        );
                    }
                    AssignOutcome::SolverUnknown => {
                        self.emit_error(
                            "solver_unknown",
                            call_span,
                            format!(
                                "Z3 solver could not prove `{}` is disjoint from prior assignments.",
                                path.display_name()
                            ),
                        );
                    }
                }
            }
            self.mod_ctx.assigns = Some(tracker);
        }

        MetaVal::Void
    }

    fn builtin_union_ctor(
        &mut self,
        union_ty: LogicTy,
        variant_name: &str,
        payload_ty: LogicTy,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(val) = self.expect_logic_val_arg(&args[0], scope, Some(&payload_ty)) else {
            return MetaVal::Invalid;
        };
        match is_assignable_to(&val.ty, &payload_ty, &self.solver) {
            Validity::Valid => {}
            Validity::Invalid => {
                let exp_str = self.format_ty(&payload_ty);
                let act_str = self.format_ty(&val.ty);
                let cond = failing_cond_assignable_to(&val.ty, &payload_ty, &self.solver);
                self.emit_error_with_opt_counterexample(
                    "type_mismatch",
                    args[0].span(),
                    format!(
                        "Variant `{variant_name}` expects payload type `{exp_str}`, but got `{act_str}`."
                    ),
                    cond.as_ref(),
                );
            }
            Validity::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    args[0].span(),
                    format!("Z3 solver could not verify payload type for variant `{variant_name}`."),
                );
            }
        }
        MetaVal::LogicVal(LogicValInfo::rvalue(union_ty, val.timing))
    }

    fn builtin_uint_method(
        &mut self,
        value: IntExpr,
        method: UIntMethodKind,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(w) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let zero = self.ctx.int_val(0);
        if !self.require_valid(&w.ge(&zero), args[0].span(), "argument_invariant_error", || {
            format!("Bit width `{w}` must be non-negative (>= 0).")
        }) {
            return MetaVal::Invalid;
        }
        // Literals can exceed `i64`, so read the numeral itself rather than `as_i64`.
        let parsed_u128 = value
            .to_smtlib()
            .parse::<u128>()
            .ok()
            .or_else(|| value.simplify().to_smtlib().parse::<u128>().ok());
        if let Some(v) = parsed_u128 {
            let req = (128 - v.leading_zeros()) as i64;
            self.warn_if_truncated(v, req, &w, call_span);
        } else {
            let fits = match w.as_i64() {
                // Exact linear bound for a concrete width.
                Some(cw) if (0..128).contains(&cw) => {
                    value.lt(&self.ctx.int_val_u128(1u128 << cw))
                }
                // `value < 2^w` is exactly `clog2(value + 1) <= w`, which stays within the
                // axiomatized `clog2` rather than introducing a symbolic power of two.
                _ => self
                    .clog2_with_axioms(&value.add(&self.ctx.int_val(1)))
                    .le(&w),
            };
            self.require_valid(
                &fits,
                call_span,
                "possible_truncated_constant",
                || format!("Value `{value}` may not fit in `{w}` bits."),
            );
        }
        let const_val = parsed_u128.map(|u| match w.as_i64() {
            Some(0) => 0,
            Some(cw) if cw > 0 && cw < 128 => u & ((1u128 << cw) - 1),
            _ => u,
        });
        let ty = match method {
            UIntMethodKind::ToBits => LogicTy::Bits(w),
            UIntMethodKind::ToInt => LogicTy::Int(w),
        };
        let mut info = LogicValInfo::rvalue(ty, TimingVal::Constant);
        info.const_val = const_val;
        MetaVal::LogicVal(info)
    }

    fn builtin_bool_method(
        &mut self,
        value: neo_z3::BoolExpr,
        method: BoolMethodKind,
        args: &[Expr],
        call_span: Span,
    ) -> MetaVal {
        match method {
            BoolMethodKind::ToBits => {
                if !self.check_arg_count(0, args.len(), call_span) {
                    return MetaVal::Invalid;
                }
                let mut info = LogicValInfo::rvalue(
                    LogicTy::Bits(self.ctx.int_val(1)),
                    TimingVal::Constant,
                );
                info.const_val = value.as_bool().map(u128::from);
                MetaVal::LogicVal(info)
            }
        }
    }

    fn builtin_logic_method(
        &mut self,
        receiver: LogicValInfo,
        method: ValueMethodKind,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        match method {
            ValueMethodKind::Operation(op) => self
                .check_operation(receiver, op, args, call_span, scope)
                .unwrap_or(MetaVal::Invalid),
            ValueMethodKind::CastTo => self.builtin_cast_to(receiver, args, call_span, scope),
            ValueMethodKind::Repeat => self.builtin_repeat(receiver, args, call_span, scope),
            ValueMethodKind::ZExtend => self.builtin_zextend(receiver, args, call_span, scope),
            ValueMethodKind::SExtend => self.builtin_sextend(receiver, args, call_span, scope),
            ValueMethodKind::AsInt => {
                if !self.check_arg_count(0, args.len(), call_span) {
                    return MetaVal::Invalid;
                }
                let ty = match &receiver.ty {
                    LogicTy::Bits(w) | LogicTy::Int(w) => LogicTy::Int(w.clone()),
                    LogicTy::Invalid => LogicTy::Invalid,
                    _ => unreachable!("asInt only bound on Bits/Int"),
                };
                MetaVal::LogicVal(LogicValInfo::rvalue(ty, receiver.timing))
            }
            ValueMethodKind::Slt
            | ValueMethodKind::Slte
            | ValueMethodKind::Sgt
            | ValueMethodKind::Sgte => self.builtin_signed_cmp(receiver, args, call_span, scope),
            ValueMethodKind::Select => self.builtin_array_select(receiver, args, call_span, scope),
            ValueMethodKind::Map => self.builtin_array_map(receiver, args, call_span, scope),
        }
    }

    fn builtin_cast_to(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(target_ty) = self.expect_logic_type_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        if matches!(receiver.ty, LogicTy::Invalid) || matches!(target_ty, LogicTy::Invalid) {
            return MetaVal::LogicVal(LogicValInfo::rvalue(target_ty, receiver.timing));
        }
        let src_w = self.compute_bit_width(&receiver.ty);
        let dst_w = self.compute_bit_width(&target_ty);
        if let (Some(sw), Some(dw)) = (src_w, dst_w) {
            let src_name = self.format_ty(&receiver.ty);
            let dst_name = self.format_ty(&target_ty);
            self.require_valid(&sw.eq(&dw), call_span, "type_mismatch", || {
                format!(
                    "Cannot `castTo`: width of `{src_name}` ({sw}) does not match width of `{dst_name}` ({dw})."
                )
            });
        }
        let mut result = LogicValInfo::rvalue(target_ty, receiver.timing);
        if matches!(result.timing, TimingVal::Constant) {
            result.const_val = receiver.const_val;
            result.tag_only = self.packed_reset_tags(&result.ty, receiver.const_val);
        }
        MetaVal::LogicVal(result)
    }

    fn builtin_repeat(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(n) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let (w, is_int) = match &receiver.ty {
            LogicTy::Bits(w) => (w.clone(), false),
            LogicTy::Int(w) => (w.clone(), true),
            LogicTy::Invalid => return MetaVal::Invalid,
            _ => unreachable!("repeat only bound on Bits/Int"),
        };
        let one = self.ctx.int_val(1);
        if !self.require_valid(
            &w.ge(&one),
            call_span,
            "argument_invariant_error",
            || format!("`repeat` requires receiver width `{w}` >= 1."),
        ) {
            return MetaVal::Invalid;
        }
        if !self.require_valid(
            &n.ge(&one),
            args[0].span(),
            "argument_invariant_error",
            || format!("`repeat` count `{n}` must be at least 1."),
        ) {
            return MetaVal::Invalid;
        }
        let res_w = w.mul(&n).simplify();
        let ty = if is_int {
            LogicTy::Int(res_w)
        } else {
            LogicTy::Bits(res_w)
        };
        MetaVal::LogicVal(LogicValInfo::rvalue(ty, receiver.timing))
    }

    fn builtin_zextend(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(w2) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let (w, is_int) = match &receiver.ty {
            LogicTy::Bits(w) => (w.clone(), false),
            LogicTy::Int(w) => (w.clone(), true),
            LogicTy::Invalid => return MetaVal::Invalid,
            _ => unreachable!("zextend only bound on Bits/Int"),
        };
        self.require_valid(
            &w2.ge(&w),
            args[0].span(),
            "argument_invariant_error",
            || format!("`zextend` target width `{w2}` must be >= source width `{w}`."),
        );
        let ty = if is_int {
            LogicTy::Int(w2)
        } else {
            LogicTy::Bits(w2)
        };
        MetaVal::LogicVal(LogicValInfo::rvalue(ty, receiver.timing))
    }

    fn builtin_sextend(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let Some(w2) = self.expect_uint_arg(&args[0], scope) else {
            return MetaVal::Invalid;
        };
        let w = match &receiver.ty {
            LogicTy::Int(w) => w.clone(),
            LogicTy::Invalid => return MetaVal::Invalid,
            _ => unreachable!("sextend only bound on Int"),
        };
        let one = self.ctx.int_val(1);
        self.require_valid(
            &w.ge(&one),
            call_span,
            "argument_invariant_error",
            || format!("`sextend` requires source width `{w}` >= 1."),
        );
        self.require_valid(
            &w2.ge(&w),
            args[0].span(),
            "argument_invariant_error",
            || format!("`sextend` target width `{w2}` must be >= source width `{w}`."),
        );
        MetaVal::LogicVal(LogicValInfo::rvalue(LogicTy::Int(w2), receiver.timing))
    }

    fn builtin_signed_cmp(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let w = match &receiver.ty {
            LogicTy::Int(w) => w.clone(),
            LogicTy::Invalid => return MetaVal::Invalid,
            _ => unreachable!("signed comparisons only bound on Int"),
        };
        let Some(other) = self.expect_logic_val_arg(&args[0], scope, Some(&receiver.ty)) else {
            return MetaVal::Invalid;
        };
        let one = self.ctx.int_val(1);
        self.require_valid(
            &w.ge(&one),
            call_span,
            "argument_invariant_error",
            || format!("Signed comparison requires width `{w}` >= 1."),
        );
        match &other.ty {
            LogicTy::Int(w2) => {
                self.require_valid(&w.eq(w2), args[0].span(), "type_mismatch", || {
                    format!(
                        "Signed comparison requires equal widths, got `Int({w})` and `Int({w2})`."
                    )
                });
            }
            LogicTy::Invalid => {}
            _ => {
                let got = self.format_ty(&other.ty);
                self.emit_error(
                    "type_mismatch",
                    args[0].span(),
                    format!("Signed comparison expects `Int({w})`, but got `{got}`."),
                );
            }
        }
        let timing = self.join_timings(&receiver.timing, &other.timing, call_span);
        MetaVal::LogicVal(LogicValInfo::rvalue(
            LogicTy::Bits(self.ctx.int_val(1)),
            timing,
        ))
    }

    fn builtin_array_select(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let (elem_ty, len) = match receiver.ty {
            LogicTy::Array { elem, len } => (*elem, len),
            LogicTy::Invalid => return MetaVal::Invalid,
            _ => unreachable!("select only bound on Array"),
        };
        let one = self.ctx.int_val(1);
        if !self.require_valid(
            &len.ge(&one),
            call_span,
            "argument_invariant_error",
            || format!("`select` requires non-empty array (length `{len}` >= 1)."),
        ) {
            return MetaVal::Invalid;
        }
        let Some(idx_val) = self.dynamic_address(&args[0], scope, &len, "select") else {
            return MetaVal::Invalid;
        };
        let timing = self.join_timings(&receiver.timing, &idx_val.timing, call_span);
        MetaVal::LogicVal(LogicValInfo::rvalue(elem_ty, timing))
    }

    fn builtin_array_map(
        &mut self,
        receiver: LogicValInfo,
        args: &[Expr],
        call_span: Span,
        scope: &Scope,
    ) -> MetaVal {
        if !self.check_arg_count(1, args.len(), call_span) {
            return MetaVal::Invalid;
        }
        let recv_path = receiver.effective_path().cloned();
        let (elem_ty, len) = match receiver.ty {
            LogicTy::Array { elem, len } => (*elem, len),
            LogicTy::Invalid => return MetaVal::Invalid,
            _ => unreachable!("map only bound on Array"),
        };
        let fn_val = match self.eval_expr(&args[0], scope, None) {
            MetaVal::LogicFn(info) => info,
            MetaVal::Invalid => return MetaVal::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    args[0].span(),
                    format!(
                        "`Array.map` expects a logic function, but got `{}`.",
                        other.kind_name()
                    ),
                );
                return MetaVal::Invalid;
            }
        };
        if !fn_val.external_assigns.is_empty() {
            self.emit_error(
                "invalid_map_function",
                args[0].span(),
                "Function passed to `Array.map` cannot perform external assignments.",
            );
        }
        if fn_val.inputs.len() != 1 {
            self.emit_error(
                "argument_count_mismatch",
                args[0].span(),
                format!(
                    "Function passed to `Array.map` must take exactly 1 input, got {}.",
                    fn_val.inputs.len()
                ),
            );
            return MetaVal::Invalid;
        }
        let Some(out_param) = fn_val.output else {
            self.emit_error(
                "missing_return",
                args[0].span(),
                "Function passed to `Array.map` must declare an output.",
            );
            return MetaVal::Invalid;
        };
        self.replay_logic_fn_external_reads(
            &fn_val.external_reads,
            Some(&out_param.timing),
            call_span,
        );
        let in_param = &fn_val.inputs[0];
        // The function's parameter takes each element's value (for the reset rules).
        if let Some(src) = recv_path {
            let fields = src.fields();
            let read = crate::types::CtrlRead {
                fields,
                root: src.root,
                guarded: false,
                is_union: crate::regs::ty_can_carry_tag(&elem_ty),
            };
            self.record_ctrl_edge(
                &AssignPath::signal(in_param.sid, &in_param.name),
                &[(read, false)],
            );
        }
        match is_assignable_to(&elem_ty, &in_param.ty, &self.solver) {
            Validity::Valid => {}
            Validity::Invalid => {
                let e_str = self.format_ty(&elem_ty);
                let p_str = self.format_ty(&in_param.ty);
                let cond = failing_cond_assignable_to(&elem_ty, &in_param.ty, &self.solver);
                self.emit_error_with_opt_counterexample(
                    "type_mismatch",
                    in_param.span,
                    format!(
                        "`Array.map` function input expects `{p_str}`, incompatible with element type `{e_str}`."
                    ),
                    cond.as_ref(),
                );
            }
            Validity::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    in_param.span,
                    "Z3 solver could not verify `Array.map` input element type.",
                );
            }
        }
        match in_param.timing.can_assign_from(&receiver.timing, &self.solver) {
            TimingAssign::Ok => {}
            TimingAssign::ClockMismatch { target, source } => {
                self.emit_error(
                    "clock_domain_mismatch",
                    in_param.span,
                    format!(
                        "`Array.map` function input expects {}, incompatible with array in {}.",
                        target.describe_domain(),
                        source.describe_domain()
                    ),
                );
            }
            TimingAssign::TimingMismatch => {
                let param_t = self.format_timing(&in_param.timing);
                let recv_t = self.format_timing(&receiver.timing);
                let cond = in_param.timing.failing_offset_cond(&receiver.timing);
                self.emit_error_with_opt_counterexample(
                    "timing_mismatch",
                    in_param.span,
                    format!(
                        "`Array.map` function input timing `{param_t}` cannot accept array timing `{recv_t}`."
                    ),
                    cond.as_ref(),
                );
            }
            TimingAssign::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    in_param.span,
                    "Z3 solver could not verify `Array.map` input timing.",
                );
            }
        }
        MetaVal::LogicVal(LogicValInfo::rvalue(
            LogicTy::Array {
                elem: Box::new(out_param.ty),
                len,
            },
            out_param.timing,
        ))
    }

    pub(crate) fn join_timings(&mut self, a: &TimingVal, b: &TimingVal, span: Span) -> TimingVal {
        match TimingVal::join(a, b, &self.solver) {
            TimingJoin::Joined(t) => t,
            TimingJoin::ClockMismatch { lhs, rhs } => {
                self.emit_error(
                    "clock_domain_mismatch",
                    span,
                    format!(
                        "Clock domain mismatch: cannot combine signals from {} and {}.",
                        lhs.describe_domain(),
                        rhs.describe_domain()
                    ),
                );
                TimingVal::Invalid
            }
            TimingJoin::Mismatch => {
                let sa = self.format_timing(a);
                let sb = self.format_timing(b);
                let cond = a.failing_offset_cond(b);
                self.emit_error_with_opt_counterexample(
                    "timing_mismatch",
                    span,
                    format!("Incompatible timings `{sa}` and `{sb}`."),
                    cond.as_ref(),
                );
                TimingVal::Invalid
            }
            TimingJoin::Unknown => {
                let sa = self.format_timing(a);
                let sb = self.format_timing(b);
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!("Z3 solver could not prove timings `{sa}` and `{sb}` compatible."),
                );
                TimingVal::Invalid
            }
        }
    }

    pub(crate) fn warn_if_truncated(&mut self, value: u128, req_bits: i64, w: &IntExpr, span: Span) {
        if req_bits == 0 {
            return;
        }
        if let Some(concrete_w) = w.as_i64() {
            if concrete_w < req_bits {
                self.diagnostics.push(Diagnostic::error(
                    "truncated_constant",
                    span,
                    format!(
                        "Constant `{value}` requires {req_bits} bit(s) and does not fit in width {concrete_w}."
                    ),
                ));
            }
        } else {
            let req = self.ctx.int_val(req_bits);
            let cond = w.ge(&req);
            match self.solver.check_validity(&cond) {
                Validity::Valid => {}
                Validity::Invalid => {
                    self.emit_error_with_counterexample(
                        "possible_truncated_constant",
                        span,
                        format!(
                            "Constant `{value}` requires {req_bits} bit(s) and may be truncated to symbolic width `{w}`."
                        ),
                        &cond,
                    );
                }
                Validity::Unknown => {
                    self.diagnostics.push(Diagnostic::error(
                        "solver_unknown",
                        span,
                        format!(
                            "Z3 solver could not prove symbolic width `{w}` is at least {req_bits} bit(s) for constant `{value}`."
                        ),
                    ));
                }
            }
        }
    }
}
