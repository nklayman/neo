use crate::{
    Elaborator,
    builder::ModuleBuilder,
    value::{ElabType, Scope, Val},
};
use neo_ir::{BitConst, Implementation};
use neo_syntax::Expr;

impl Elaborator<'_> {
    pub(crate) fn lower_implementation(
        &mut self,
        kind: &str,
        args: &[Expr],
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        if kind == "external" {
            for arg in args {
                if let Val::Clock(c) = self.eval_expr(arg, scope, None, Some(builder)) {
                    let c = self.materialize_clock(&c, builder);
                    if c.gated {
                        self.emit_error(
                            "elab_gated_clock_unsupported",
                            arg.span(),
                            "External modules can't run on a gated clock yet. Pass the ungated clock and an enable instead.",
                        );
                    }
                    builder.ensure_clock_port(&c.port);
                }
            }
            builder.implementation = Implementation::External;
            return;
        }
        let [clk, n, sync, init @ ..] = args else {
            return;
        };
        let Val::Clock(c) = self.eval_expr(clk, scope, None, Some(builder)) else {
            return;
        };
        let c = self.materialize_clock(&c, builder);
        let clock = builder.ensure_clock_port(&c.port);
        // On a gated clock, writes and synchronous reads happen only on enabled edges.
        let enable = builder.clock_enable(&c);
        let Some(nval) = self.eval_uint(n, scope, Some(builder)) else {
            return;
        };
        let Some(depth) = self.check_hw_width(nval, n.span(), "Memory depth") else {
            return;
        };
        let Val::Bool(synchronous) = self.eval_expr(sync, scope, None, Some(builder)) else {
            return;
        };
        let port = |name: &str| {
            let Val::HwExpr(x) = scope.lookup(name)? else {
                return None;
            };
            let ElabType::Array { length, element } = &x.ty else {
                return None;
            };
            Some((*length, element.width()))
        };
        let (Some((reads, width)), Some((writes, _))) = (port("rdata"), port("wdata")) else {
            self.emit_error(
                "elab_invalid_memory",
                clk.span(),
                "Missing memory data port.",
            );
            return;
        };
        let initial = if let [v] = init {
            if matches!(
                v,
                Expr::Number {
                    value: 0,
                    width: None,
                    ..
                }
            ) {
                Some(BitConst::zero(width))
            } else {
                let Some(value) = self
                    .eval_hw(v, scope, Some(&ElabType::Bits(width)), Some(builder))
                    .and_then(|hw| builder.eval_const_expr(&hw.expr))
                else {
                    self.emit_error(
                        "elab_invalid_memory",
                        v.span(),
                        "Memory init requires a constant.",
                    );
                    return;
                };
                Some(value)
            }
        } else {
            None
        };
        builder.implementation = Implementation::Memory {
            clock,
            depth,
            width,
            reads,
            writes,
            synchronous,
            initial,
            enable,
        };
    }
}
