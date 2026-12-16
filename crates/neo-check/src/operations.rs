//! Width and timing rules for hardware operations.
use crate::context::DecisionKind;
use crate::{checker::Checker, scope::Scope, types::*};
use neo_diag::Span;
use neo_syntax::{Expr, operations::Operation};
use neo_z3::Validity;

impl Checker<'_> {
    pub(crate) fn check_operation(
        &mut self,
        receiver: LogicValInfo,
        op: Operation,
        args: &[Expr],
        span: Span,
        scope: &Scope,
    ) -> Option<MetaVal> {
        use Operation::*;
        let (name, params, _) = op.signature();
        if !self.check_arg_count(params.len(), args.len(), span) {
            return None;
        }
        let one = self.ctx.int_val(1);
        let mut timing = receiver.timing.clone();
        let ty = match &receiver.ty {
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                if !matches!(op, OneHot | Truncate | PopCount) {
                    self.require_valid(&w.ge(&one), span, "argument_invariant_error", || {
                        format!("`{name}` requires a nonempty operand.")
                    });
                }
                match op {
                    PopCount => LogicTy::Int(self.clog2_with_axioms(&w.add(&one))),
                    FirstOne => LogicTy::Bits(w.clone()),
                    PriorityEncode => {
                        LogicTy::Option(Box::new(LogicTy::Bits(self.clog2_with_axioms(w))))
                    }
                    OneHot => {
                        let n = self.expect_uint_arg(&args[0], scope)?;
                        self.require_valid(&n.ge(&one), span, "argument_invariant_error", || {
                            "oneHot requires positive length.".into()
                        });
                        let width = self.clog2_with_axioms(&n);
                        self.require_valid(&w.eq(&width), span, "type_mismatch", || {
                            format!("oneHot requires an index of width `{width}`.")
                        });
                        LogicTy::Bits(n)
                    }
                    Truncate => {
                        let n = self.expect_uint_arg(&args[0], scope)?;
                        self.require_valid(&n.le(w), span, "argument_invariant_error", || {
                            "truncate cannot increase width.".into()
                        });
                        if matches!(receiver.ty, LogicTy::Int(_)) {
                            LogicTy::Int(n)
                        } else {
                            LogicTy::Bits(n)
                        }
                    }
                    SelectBit | SelectSlice => {
                        let addr = self.dynamic_address(&args[0], scope, w, name)?;
                        timing = self.join_timings(&timing, &addr.timing, span);
                        let n = if op == SelectBit {
                            one
                        } else {
                            self.expect_uint_arg(&args[1], scope)?
                        };
                        self.require_valid(
                            &n.gt(&self.ctx.int_val(0)).and(&n.le(w)),
                            span,
                            "argument_invariant_error",
                            || "Slice width must be positive and fit the operand.".into(),
                        );
                        LogicTy::Bits(n)
                    }
                    WideAdd | FullMul | SDiv | SRem => {
                        let rhs = self.expect_logic_val_arg(&args[0], scope, Some(&receiver.ty))?;
                        self.check_logic_assignable(&rhs.ty, &receiver.ty, span);
                        timing = self.join_timings(&timing, &rhs.timing, span);
                        if matches!(op, SDiv | SRem) && rhs.const_val == Some(0) {
                            self.emit_error(
                                "division_by_zero",
                                args[0].span(),
                                "Constant zero divisor.",
                            );
                        }
                        LogicTy::Int(match op {
                            WideAdd => w.add(&one),
                            FullMul => w.add(w),
                            _ => w.clone(),
                        })
                    }
                    _ => unreachable!(),
                }
            }
            LogicTy::Array { elem, len } => match op {
                SelectOneHot => {
                    self.require_valid(&len.ge(&one), span, "argument_invariant_error", || {
                        "selectOneHot requires a nonempty array.".into()
                    });
                    let hint = LogicTy::Bits(len.clone());
                    let (mask, reads) = self.collect_ctrl_reads(|c| {
                        c.expect_logic_val_arg(&args[0], scope, Some(&hint))
                    });
                    self.record_decision(&reads, DecisionKind::Address, args[0].span());
                    let mask = mask?;
                    self.check_logic_assignable(&mask.ty, &hint, span);
                    timing = self.join_timings(&timing, &mask.timing, span);
                    (**elem).clone()
                }
                Zip => {
                    let rhs = self.expect_logic_val_arg(&args[0], scope, None)?;
                    let LogicTy::Array {
                        elem: other,
                        len: n,
                    } = rhs.ty
                    else {
                        self.emit_error("type_mismatch", span, "zip expects another array.");
                        return None;
                    };
                    self.require_valid(&len.eq(&n), span, "type_mismatch", || {
                        "zip expects arrays of equal length.".into()
                    });
                    timing = self.join_timings(&timing, &rhs.timing, span);
                    LogicTy::Array {
                        elem: Box::new(LogicTy::Tuple(vec![(**elem).clone(), *other])),
                        len: len.clone(),
                    }
                }
                Reduce | Fold | MapIndexed => {
                    if op != Fold {
                        self.require_valid(&len.ge(&one), span, "argument_invariant_error", || {
                            format!("{name} requires a nonempty array.")
                        });
                    }
                    let MetaVal::LogicFn(f) = self.eval_expr(args.last()?, scope, None) else {
                        self.emit_error("type_mismatch", span, "Expected a logic function.");
                        return None;
                    };
                    let ([a, b], Some(out)) = (f.inputs.as_slice(), f.output.as_ref()) else {
                        self.emit_error(
                            "invalid_map_function",
                            span,
                            "Expected a binary logic function with an output.",
                        );
                        return None;
                    };
                    if !f.external_assigns.is_empty() {
                        self.emit_error(
                            "invalid_map_function",
                            span,
                            "A collection operation cannot drive captured signals.",
                        );
                    }
                    self.replay_logic_fn_external_reads(&f.external_reads, Some(&out.timing), span);
                    let acc = match op {
                        Fold => {
                            let (init, mut reads) = self.collect_ctrl_reads(|this| {
                                this.expect_logic_val_arg(&args[0], scope, Some(&a.ty))
                            });
                            let init = init?;
                            // The first invocation consumes init. Subsequent invocations
                            // may branch on the previous result, including captured reads.
                            if self.solver.check_validity(&len.lt(&one)) != Validity::Valid {
                                if self.solver.check_validity(&len.le(&one)) != Validity::Valid {
                                    reads.push((
                                        CtrlRead {
                                            root: AssignPath::signal(out.sid, &out.name).root,
                                            fields: Vec::new(),
                                            guarded: false,
                                            is_union: crate::regs::ty_can_carry_tag(&out.ty),
                                        },
                                        false,
                                    ));
                                }
                                self.record_ctrl_edge(&AssignPath::signal(a.sid, &a.name), &reads);
                            }
                            self.check_logic_assignable(&init.ty, &a.ty, span);
                            self.check_timing_assignable(&a.timing, &init.timing, span);
                            timing = self.join_timings(&timing, &init.timing, span);
                            a.ty.clone()
                        }
                        MapIndexed => LogicTy::Bits(self.clog2_with_axioms(len)),
                        _ => (**elem).clone(),
                    };
                    self.check_logic_assignable(&acc, &a.ty, span);
                    self.check_logic_assignable(elem, &b.ty, span);
                    self.check_timing_assignable(&b.timing, &receiver.timing, span);
                    if op == Reduce {
                        self.check_timing_assignable(&a.timing, &receiver.timing, span);
                    }
                    let params = if op == Reduce {
                        &f.inputs[..]
                    } else {
                        &f.inputs[1..]
                    };
                    if let Some(src) = receiver.effective_path() {
                        for param in params {
                            self.record_ctrl_edge(
                                &AssignPath::signal(param.sid, &param.name),
                                &[(
                                    CtrlRead {
                                        fields: src.fields(),
                                        root: src.root.clone(),
                                        guarded: false,
                                        is_union: crate::regs::ty_can_carry_tag(elem),
                                    },
                                    false,
                                )],
                            );
                        }
                    }
                    if op == Reduce {
                        let out_read = CtrlRead {
                            root: AssignPath::signal(out.sid, &out.name).root,
                            fields: Vec::new(),
                            guarded: false,
                            is_union: crate::regs::ty_can_carry_tag(&out.ty),
                        };
                        let two = self.ctx.int_val(2);
                        if self.solver.check_validity(&len.le(&two)) != Validity::Valid {
                            self.record_ctrl_edge(
                                &AssignPath::signal(a.sid, &a.name),
                                &[(out_read.clone(), false)],
                            );
                        }
                        let three = self.ctx.int_val(3);
                        if self.solver.check_validity(&len.le(&three)) != Validity::Valid {
                            self.record_ctrl_edge(
                                &AssignPath::signal(b.sid, &b.name),
                                &[(out_read, false)],
                            );
                        }
                    }
                    if op == MapIndexed {
                        timing = out.timing.clone();
                        LogicTy::Array {
                            elem: Box::new(out.ty.clone()),
                            len: len.clone(),
                        }
                    } else {
                        self.check_logic_assignable(&out.ty, &acc, span);
                        self.check_timing_assignable(&a.timing, &out.timing, span);
                        if op == Reduce {
                            self.check_timing_assignable(&b.timing, &out.timing, span);
                        }
                        timing = self.join_timings(&timing, &out.timing, span);
                        acc
                    }
                }
                _ => unreachable!(),
            },
            _ => return None,
        };
        Some(MetaVal::LogicVal(LogicValInfo::rvalue(ty, timing)))
    }
}
