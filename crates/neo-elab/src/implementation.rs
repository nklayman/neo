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
        let [first, second, rest @ ..] = args else {
            return;
        };
        let Val::Clock(wr_c) = self.eval_expr(first, scope, None, Some(builder)) else {
            return;
        };
        let (rd_c, n_span, nval, sync, init) = match self.eval_expr(second, scope, None, Some(builder))
        {
            Val::Clock(rd_c) => {
                let [n, sync, init @ ..] = rest else {
                    return;
                };
                let Some(nval) = self.eval_uint(n, scope, Some(builder)) else {
                    return;
                };
                (Some(rd_c), n.span(), nval, sync, init)
            }
            Val::UInt(nval) => {
                let [sync, init @ ..] = rest else {
                    return;
                };
                (None, second.span(), nval, sync, init)
            }
            _ => return,
        };
        let wr_c = self.materialize_clock(&wr_c, builder);
        let clock = builder.ensure_clock_port(&wr_c.port);
        // On a gated clock, writes and synchronous reads happen only on enabled edges.
        let enable = builder.clock_enable(&wr_c);
        let Some(depth) = self.check_hw_width(nval, n_span, "Memory depth") else {
            return;
        };
        let Val::Bool(synchronous) = self.eval_expr(sync, scope, None, Some(builder)) else {
            return;
        };
        let (read_clock, read_enable) = match rd_c {
            Some(rc) if synchronous => {
                let rc = self.materialize_clock(&rc, builder);
                let rd_sig = builder.ensure_clock_port(&rc.port);
                let rd_en = builder.clock_enable(&rc);
                if rd_sig == clock && rd_en == enable {
                    (None, None)
                } else {
                    (Some(rd_sig), rd_en)
                }
            }
            _ => (None, None),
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
                first.span(),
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
            read_clock,
            read_enable,
        };
    }
}
