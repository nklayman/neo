//! Lower operations into portable fixed-width IR shared by all emitters.
use crate::{
    Elaborator,
    builder::ModuleBuilder,
    eval::{array_elem_expr, clog2_u128, make_concat, make_slice},
    value::{ElabType as Ty, HwExpr, Scope, Val},
};
use neo_diag::Span;
use neo_ir::{BinaryOp as Bin, BitConst, Expr, HwType, LValue, Stmt};
use neo_syntax::{Expr as Ast, operations::Operation};

fn literal(n: u32, w: u32) -> Expr {
    Expr::Const(BitConst::from_u64(n.into(), w))
}
fn binary(op: Bin, lhs: Expr, rhs: Expr) -> Expr {
    let width = lhs.width();
    Expr::Binary {
        op,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
        width,
    }
}
fn mux(cond: Expr, a: Expr, b: Expr) -> Expr {
    Expr::Mux {
        width: a.width(),
        cond: Box::new(cond),
        then_val: Box::new(a),
        else_val: Box::new(b),
    }
}
fn extend(x: Expr, w: u32) -> Expr {
    if x.width() == 0 {
        literal(0, w)
    } else if x.width() == w {
        x
    } else {
        Expr::ZeroExtend {
            operand: Box::new(x),
            width: w,
        }
    }
}
fn bit(x: &Expr, i: u32) -> Expr {
    make_slice(x.clone(), i, i)
}
fn neg(x: Expr) -> Expr {
    binary(Bin::Sub, literal(0, x.width()), x)
}
fn magnitude(x: Expr) -> Expr {
    if x.width() == 0 {
        return x;
    }
    mux(bit(&x, x.width() - 1), neg(x.clone()), x)
}
/// Pick the lower half if it contains a request. Testing the slice directly
/// keeps both children single-use, so the expression tree has linear size.
fn priority(x: &Expr, lo: u32, end: u32, width: u32) -> Expr {
    if lo >= end {
        return literal(0, width + 1);
    }
    if end - lo == 1 {
        return mux(
            bit(x, lo),
            make_concat(vec![literal(lo, width), literal(1, 1)]),
            literal(0, width + 1),
        );
    }
    let mid = lo + (end - lo) / 2;
    let lower_valid = Expr::Unary {
        op: neo_ir::UnaryOp::RedOr,
        operand: Box::new(make_slice(x.clone(), mid - 1, lo)),
        width: 1,
    };
    mux(
        lower_valid,
        priority(x, lo, mid, width),
        priority(x, mid, end, width),
    )
}

fn balanced(
    mut xs: Vec<Expr>,
    mut combine: impl FnMut(Expr, Expr) -> Option<Expr>,
) -> Option<Expr> {
    while xs.len() > 1 {
        let mut next = Vec::with_capacity(xs.len().div_ceil(2));
        let mut iter = xs.into_iter();
        while let Some(a) = iter.next() {
            next.push(if let Some(b) = iter.next() {
                combine(a, b)?
            } else {
                a
            });
        }
        xs = next;
    }
    xs.pop()
}

fn bind_temp(b: &mut ModuleBuilder, prefix: &str, expr: Expr) -> Expr {
    if matches!(expr, Expr::Signal { .. } | Expr::Const(_)) {
        return expr;
    }
    let w = expr.width();
    if w == 0 {
        return expr;
    }
    let sig = b.add_temp_wire(prefix, HwType::Int { width: w });
    if let Some(timing) = b.expr_timing(&expr) {
        b.set_signal_timing(sig, timing);
    }
    if let Some(port) = b.expr_clock_port(&expr) {
        b.set_signal_clock(sig, &port);
        let clk = b.expr_clock(&expr, &port, &port);
        b.set_signal_gate(sig, Some(&clk));
    }
    if b.has_inline_comb() {
        b.add_inline_comb_default_zero(sig, w);
        b.push_inline_comb_stmts(vec![Stmt::Assign {
            lhs: LValue::Whole { signal: sig },
            rhs: expr,
        }]);
    } else {
        b.push_assign(LValue::Whole { signal: sig }, expr);
    }
    Expr::Signal { id: sig, width: w }
}

impl Elaborator<'_> {
    pub(crate) fn lower_operation(
        &mut self,
        receiver: HwExpr,
        op: Operation,
        args: &[Ast],
        span: Span,
        scope: &Scope,
        mut builder: Option<&mut ModuleBuilder>,
    ) -> Option<Val> {
        use Operation::*;
        let x = receiver.expr;
        let w = x.width();
        let uint = |this: &mut Self, i: usize, b: Option<&mut ModuleBuilder>| {
            let n = this.eval_uint(&args[i], scope, b)?;
            this.check_hw_width(n, span, "Operation")
        };
        let (expr, ty) = match op {
            PopCount => {
                let width = clog2_u128(u128::from(w) + 1) as u32;
                let terms = (0..w).map(|i| extend(bit(&x, i), width)).collect();
                (
                    balanced(terms, |a, b| Some(binary(Bin::Add, a, b)))
                        .unwrap_or_else(|| literal(0, width)),
                    Ty::Int(width),
                )
            }
            FirstOne => (binary(Bin::BitAnd, x.clone(), neg(x)), Ty::Bits(w)),
            PriorityEncode => {
                if w == 0 {
                    (literal(0, 1), Ty::option(Ty::Bits(0)))
                } else {
                    let width = clog2_u128(w.into()) as u32;
                    let encoder = priority(&x, 0, w, width);
                    (encoder, Ty::option(Ty::Bits(width)))
                }
            }
            OneHot => {
                let n = uint(self, 0, builder)?;
                let expr = if n == 1 {
                    literal(1, 1)
                } else {
                    binary(Bin::Shl, literal(1, n), x)
                };
                (expr, Ty::Bits(n))
            }
            Truncate => {
                let n = uint(self, 0, builder)?;
                (
                    if n == 0 {
                        literal(0, 0)
                    } else {
                        make_slice(x, n - 1, 0)
                    },
                    if matches!(receiver.ty, Ty::Int(_)) {
                        Ty::Int(n)
                    } else {
                        Ty::Bits(n)
                    },
                )
            }
            SelectBit | SelectSlice => {
                let n = if op == SelectBit {
                    1
                } else {
                    uint(self, 1, builder.as_deref_mut())?
                };
                if n == 0 {
                    (literal(0, 0), Ty::Bits(0))
                } else if n > w {
                    self.emit_error(
                        "elab_invalid_arg",
                        span,
                        format!("Slice width `{n}` exceeds operand width `{w}`."),
                    );
                    return None;
                } else {
                    let idx = self
                        .eval_hw(
                            &args[0],
                            scope,
                            Some(&Ty::Bits(clog2_u128(w.into()) as u32)),
                            builder,
                        )?
                        .expr;
                    // Right shift zero pads the part beyond the high end.
                    let shifted = if w == 1 { x } else { binary(Bin::LShr, x, idx) };
                    (make_slice(shifted, n - 1, 0), Ty::Bits(n))
                }
            }
            WideAdd | FullMul => {
                let y = self
                    .eval_hw(&args[0], scope, Some(&receiver.ty), builder)?
                    .expr;
                let n = self.check_hw_width_u32(
                    w.checked_add(if op == WideAdd { 1 } else { w }),
                    span,
                    "Widening arithmetic",
                )?;
                (
                    binary(
                        if op == WideAdd { Bin::Add } else { Bin::Mul },
                        extend(x, n),
                        extend(y, n),
                    ),
                    Ty::Int(n),
                )
            }
            SDiv | SRem => {
                let y = self
                    .eval_hw(&args[0], scope, Some(&receiver.ty), builder.as_deref_mut())?
                    .expr;
                if crate::eval::eval_const_bits(&y).and_then(|c| c.as_u128()) == Some(0) {
                    self.emit_error("division_by_zero", span, "Constant zero divisor.");
                    return None;
                }
                if w == 0 {
                    return Some(Val::HwExpr(HwExpr::rvalue(
                        literal(0, 0),
                        Ty::Int(0),
                    )));
                }
                let prefix = if op == SDiv { "_sdiv_" } else { "_srem_" };
                let (x, y) = if let Some(b) = builder.as_deref_mut() {
                    (bind_temp(b, prefix, x), bind_temp(b, prefix, y))
                } else {
                    (x, y)
                };
                let sign = if op == SDiv {
                    binary(Bin::BitXor, bit(&x, w - 1), bit(&y, w - 1))
                } else {
                    bit(&x, w - 1)
                };
                let mag = binary(
                    if op == SDiv { Bin::Div } else { Bin::Rem },
                    magnitude(x),
                    magnitude(y),
                );
                let mag = if let Some(b) = builder {
                    bind_temp(b, prefix, mag)
                } else {
                    mag
                };
                (mux(sign, neg(mag.clone()), mag), Ty::Int(w))
            }
            SelectOneHot | Zip | Reduce | Fold | MapIndexed => {
                let Ty::Array { element, length } = receiver.ty else {
                    return None;
                };
                let at = |i| array_elem_expr(&x, &element, i);
                match op {
                    SelectOneHot => {
                        let mask = self
                            .eval_hw(&args[0], scope, Some(&Ty::Bits(length)), builder)?
                            .expr;
                        let terms = (0..length)
                            .map(|i| mux(bit(&mask, i), at(i), literal(0, element.width())))
                            .collect();
                        (
                            balanced(terms, |a, b| Some(binary(Bin::BitOr, a, b)))?,
                            *element,
                        )
                    }
                    Zip => {
                        let other = self.eval_hw(&args[0], scope, None, builder)?;
                        let Ty::Array { element: rhs, .. } = other.ty else {
                            return None;
                        };
                        let parts = (0..length)
                            .rev()
                            .map(|i| {
                                make_concat(vec![array_elem_expr(&other.expr, &rhs, i), at(i)])
                            })
                            .collect();
                        (
                            make_concat(parts),
                            Ty::Array {
                                length,
                                element: Box::new(Ty::Tuple(vec![*element, *rhs])),
                            },
                        )
                    }
                    _ => {
                        let b = builder?;
                        let Val::LogicFn(f) = self.eval_expr(args.last()?, scope, None, Some(b))
                        else {
                            return None;
                        };
                        let out = f.output.as_ref()?.1.clone();
                        let init = if op == Fold {
                            Some(
                                self.eval_hw(&args[0], scope, Some(&f.inputs[0].1), Some(b))?
                                    .expr,
                            )
                        } else {
                            None
                        };
                        let mut combine = |a: Expr, c: Expr| {
                            let mut call = f.captured_scope.child();
                            for ((name, ty), arg) in f.inputs.iter().zip([a, c]) {
                                call.insert(
                                    name.clone(),
                                    Val::HwExpr(HwExpr::rvalue(arg, ty.clone())),
                                );
                            }
                            let Val::HwExpr(v) = self.lower_function_body(&f, &call, span, Some(b))
                            else {
                                return None;
                            };
                            Some(v.expr)
                        };
                        match op {
                            MapIndexed => {
                                let width = clog2_u128(length.into()) as u32;
                                let parts = (0..length)
                                    .rev()
                                    .map(|i| combine(literal(i, width), at(i)))
                                    .collect::<Option<Vec<_>>>()?;
                                (
                                    make_concat(parts),
                                    Ty::Array {
                                        length,
                                        element: Box::new(out),
                                    },
                                )
                            }
                            Fold => (
                                (0..length).map(at).try_fold(init?, combine)?,
                                f.inputs[0].1.clone(),
                            ),
                            _ => (balanced((0..length).map(at).collect(), combine)?, *element),
                        }
                    }
                }
            }
        };
        Some(Val::HwExpr(HwExpr::rvalue(expr, ty)))
    }
}
