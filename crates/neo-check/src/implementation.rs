//! Typed intrinsic implementations are complete module bodies, never
//! waivers on an individual signal or a partially driven RTL module.
use crate::{
    checker::Checker,
    context::DecisionKind,
    scope::Scope,
    timing::{ClockDomain, TimingVal},
    types::*,
};
use neo_syntax::{Expr, ModuleDecl, ModuleIo};

impl Checker<'_> {
    pub(crate) fn check_implementation(
        &mut self,
        decl: &ModuleDecl,
        kind: &str,
        args: &[Expr],
        scope: &Scope,
    ) {
        let span = decl.body.span;
        if decl
            .io
            .iter()
            .any(|io| matches!(io, ModuleIo::Port { reg: Some(_), .. }))
        {
            self.emit_error(
                "invalid_implementation",
                span,
                "Intrinsic outputs must be plain ports.",
            );
        }
        if kind == "external" {
            if decl.is_top
                || decl
                    .params
                    .params
                    .iter()
                    .any(|p| !matches!(p.ty.name.as_str(), "Timing" | "Clock"))
            {
                self.emit_error("invalid_external",span,"External modules must be children with a fixed port layout. Only Timing and Clock parameters are supported.");
            }
            for arg in args {
                self.expect_clock_arg(arg, scope);
            }
        } else {
            self.check_memory(decl, args, scope);
        }
        self.mod_ctx.clear_sinks();
    }

    fn check_memory(&mut self, decl: &ModuleDecl, args: &[Expr], scope: &Scope) {
        let span = decl.body.span;
        let [first, second, rest @ ..] = args else {
            self.emit_error(
                "invalid_memory",
                span,
                "Expected memory(clk, depth, synchronous[, initial_word]) or memory(wr_clk, rd_clk, depth, synchronous[, initial_word]).",
            );
            return;
        };
        let Some(wr_clk) = self.expect_clock_arg(first, scope) else {
            return;
        };
        let (rd_clk, depth, sync, init) = match self.eval_expr(second, scope, None) {
            MetaVal::Clock(rd_clk) => {
                let [depth_expr, sync_expr, init @ ..] = rest else {
                    self.emit_error(
                        "invalid_memory",
                        span,
                        "Expected memory(wr_clk, rd_clk, depth, synchronous[, initial_word]).",
                    );
                    return;
                };
                let Some(depth) = self.expect_uint_arg(depth_expr, scope) else {
                    return;
                };
                (rd_clk, depth, sync_expr, init)
            }
            MetaVal::UInt(depth) => {
                let [sync_expr, init @ ..] = rest else {
                    self.emit_error(
                        "invalid_memory",
                        span,
                        "Expected memory(clk, depth, synchronous[, initial_word]).",
                    );
                    return;
                };
                (wr_clk.clone(), depth, sync_expr, init)
            }
            MetaVal::Invalid => return,
            other => {
                self.emit_error(
                    "type_mismatch",
                    second.span(),
                    format!(
                        "Expected a read `Clock` or `UInt` memory depth, got `{}`.",
                        other.kind_name()
                    ),
                );
                return;
            }
        };
        let MetaVal::Bool(_) = self.eval_expr(sync, scope, None) else {
            self.emit_error(
                "invalid_memory",
                span,
                "Expected a Bool read latency selector.",
            );
            return;
        };
        let one = self.ctx.int_val(1);
        let byte = self.ctx.int_val(8);
        if !self.require_valid(&depth.ge(&one), span, "invalid_memory", || {
            "Memory depth must be positive.".into()
        }) {
            return;
        }
        let mut ports = std::collections::HashMap::new();
        for io in &decl.io {
            if matches!(io, ModuleIo::Let { .. }) {
                continue;
            }
            let ModuleIo::Port {
                name, is_output, ..
            } = io
            else {
                self.emit_error("invalid_memory", span, "Expected memory ports.");
                return;
            };
            let pname = name.name.as_str();
            let Some(MetaVal::LogicVal(v)) = scope.lookup(pname).map(|b| &b.val) else {
                return;
            };
            let LogicTy::Array { elem, len } = &v.ty else {
                self.emit_error("invalid_memory", name.span, "Memory ports must be arrays.");
                return;
            };
            let LogicTy::Bits(w) = elem.as_ref() else {
                self.emit_error(
                    "invalid_memory",
                    name.span,
                    "Memory ports must be arrays of Bits.",
                );
                return;
            };
            let expected_clk = match pname {
                "raddr" | "rdata" => &rd_clk,
                _ => &wr_clk,
            };
            if *is_output != (pname == "rdata")
                || !matches!(&v.timing, TimingVal::Dynamic { clock } if ClockDomain::compatible(clock, expected_clk))
            {
                self.emit_error(
                    "invalid_memory",
                    name.span,
                    "Memory write ports (`waddr`, `wdata`, `wmask`) require `Dynamic` timing on the write clock, and read ports (`raddr`, `rdata`) require `Dynamic` timing on the read clock. Only `rdata` is an output.",
                );
            }
            if let Some(p) = v.effective_path() {
                if matches!(pname, "raddr" | "waddr" | "wmask") {
                    self.record_decision(
                        &[(
                            CtrlRead {
                                root: p.root.clone(),
                                fields: vec![],
                                guarded: false,
                                is_union: false,
                            },
                            false,
                        )],
                        DecisionKind::Address,
                        name.span,
                    );
                }
                ports.insert(pname, (len.clone(), w.clone()));
            }
        }
        if ports.len() != 5
            || !["raddr", "rdata", "waddr", "wdata", "wmask"]
                .iter()
                .all(|k| ports.contains_key(k))
        {
            self.emit_error(
                "invalid_memory",
                span,
                "Expected raddr, rdata, waddr, wdata and wmask ports.",
            );
            return;
        }
        let (r, w) = &ports["rdata"];
        let (p, _) = &ports["wdata"];
        let aw = self.clog2_with_axioms(&depth);
        let valid = r
            .ge(&one)
            .and(&p.ge(&one))
            .and(&w.ge(&byte))
            .and(&w.modulo(&byte).eq(&self.ctx.int_val(0)))
            .and(&ports["raddr"].0.eq(r))
            .and(&ports["raddr"].1.eq(&aw))
            .and(&ports["waddr"].0.eq(p))
            .and(&ports["waddr"].1.eq(&aw))
            .and(&ports["wdata"].1.eq(w))
            .and(&ports["wmask"].0.eq(p))
            .and(&ports["wmask"].1.eq(&w.div(&byte)));
        self.require_valid(&valid, span, "invalid_memory", || {
            "Check memory port counts, address and word widths, and byte enables.".into()
        });
        if let [v] = init {
            self.check_reset_value(v, &LogicTy::Bits(w.clone()), scope);
        } else if !init.is_empty() {
            self.emit_error(
                "invalid_memory",
                span,
                "Expected at most one initialization word.",
            );
        }
    }
}
