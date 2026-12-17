//! Register reset values (design/clocks-and-resets.md §6.2–§6.3, §6.5).
//!
//! A register's reset is a list of constant slice assignments. An explicit `= v` resets the
//! whole register, except that a payload-less union variant (such as `.Invalid`) resets only the
//! union's tag, applied field by field through struct literals. With no reset value and no
//! `noreset`, the tag of every union with a `@reset` variant (and of every `Option`) not inside
//! another union's payload is reset to that variant.

use neo_diag::Span;
use neo_ir::{BitConst, Expr, LValue, SignalId, Stmt};
use neo_syntax::{Expr as AstExpr, RegReset, TopLevelItem};

use crate::builder::ModuleBuilder;
use crate::value::{ElabClock, ElabType, Scope};
use crate::Elaborator;

/// Longest register chain one `Reg(x, cycles: n)` can create.
const MAX_REG_CYCLES: u32 = 4096;
/// Longest flop chain one `Synchronize(x, clk, stages: n)` can create.
const MAX_SYNC_STAGES: u32 = 4096;

impl Elaborator<'_> {
    /// Reset statements for register `sig` of type `ty`, or none if its clock has no reset.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reg_reset_stmts(
        &mut self,
        sig: SignalId,
        ty: &ElabType,
        clock: &ElabClock,
        reset: &RegReset,
        span: Span,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) -> Vec<Stmt> {
        if clock.reset.is_none() || ty.width() == 0 {
            return Vec::new();
        }
        let slices = match reset {
            RegReset::NoReset(_) => return Vec::new(),
            RegReset::Default => {
                let mut out = Vec::new();
                self.default_reset_slices(ty, 0, &mut out);
                out
            }
            RegReset::Value(v) => {
                let is_untyped_zero =
                    matches!(v, AstExpr::Number { value: 0, width: None, .. });
                let value = if is_untyped_zero {
                    BitConst::zero(ty.width())
                } else {
                    let Some(hw) = self.eval_hw(v, scope, Some(ty), Some(builder)) else {
                        return Vec::new();
                    };
                    let Some(bits) = builder.eval_const_expr(&hw.expr) else {
                        self.emit_error(
                            "elab_reset_not_constant",
                            span,
                            "Reset value did not evaluate to a constant.",
                        );
                        return Vec::new();
                    };
                    bits
                };
                if value.width != ty.width() || value.bits.len() != ty.width() as usize {
                    self.emit_error(
                        "elab_type_error",
                        span,
                        format!(
                            "Reset value width ({}) does not match register width ({}).",
                            value.width,
                            ty.width()
                        ),
                    );
                    return Vec::new();
                }
                let mut mask = Vec::new();
                if is_untyped_zero {
                    mask.push((0, ty.width()));
                } else {
                    self.reset_mask_for_value(&value, ty, 0, &mut mask);
                    mask = merge_adjacent_ranges(mask);
                }
                mask.into_iter()
                    .map(|(lo, w)| (lo, slice_bits(&value, lo, w)))
                    .collect()
            }
        };
        let total = ty.width();
        slices
            .into_iter()
            .filter(|(_, bits)| bits.width > 0)
            .map(|(lo, bits)| Stmt::Assign {
                lhs: if lo == 0 && bits.width == total {
                    LValue::Whole { signal: sig }
                } else {
                    LValue::Slice {
                        signal: sig,
                        lo,
                        width: bits.width,
                    }
                },
                rhs: Expr::Const(bits),
            })
            .collect()
    }

    /// Number of registers in a `Reg(x, cycles: n)` chain, given its arguments after `x`.
    #[inline(never)]
    pub(crate) fn reg_cycles(
        &mut self,
        extra_args: &[AstExpr],
        span: Span,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) -> Option<u32> {
        let Some(expr) = extra_args.iter().find_map(|a| match a {
            AstExpr::NamedArg { name, value, .. } if name.name == "cycles" => Some(value),
            _ => None,
        }) else {
            return Some(1);
        };
        let n = self.eval_uint(expr, scope, Some(builder))?;
        match u32::try_from(n) {
            Ok(n) if (1..=MAX_REG_CYCLES).contains(&n) => Some(n),
            _ => {
                self.emit_error(
                    "elab_invalid_reg_cycles",
                    span,
                    format!("`Reg` cycles must be between 1 and {MAX_REG_CYCLES}, got `{n}`."),
                );
                None
            }
        }
    }

    /// Number of flop stages in a CDC synchronizer chain.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cross_stages(
        &mut self,
        extra_args: &[AstExpr],
        span: Span,
        scope: &Scope,
        builder: &mut ModuleBuilder,
        min_stages: u32,
        default_stages: u32,
        name: &str,
    ) -> Option<u32> {
        let Some(expr) = extra_args.iter().find_map(|a| match a {
            AstExpr::NamedArg { name, value, .. } if name.name == "stages" => Some(value),
            _ => None,
        }) else {
            return Some(default_stages);
        };
        let n = self.eval_uint(expr, scope, Some(builder))?;
        match u32::try_from(n) {
            Ok(n) if (min_stages..=MAX_SYNC_STAGES).contains(&n) => Some(n),
            _ => {
                self.emit_error(
                    "elab_invalid_sync_stages",
                    span,
                    format!(
                        "`{name}` stages must be between {min_stages} and {MAX_SYNC_STAGES}, got `{n}`."
                    ),
                );
                None
            }
        }
    }

    /// Number of flop stages in a `Synchronize(x, clk, stages: n)` chain (default 2).
    #[inline(never)]
    pub(crate) fn sync_stages(
        &mut self,
        extra_args: &[AstExpr],
        span: Span,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) -> Option<u32> {
        self.cross_stages(extra_args, span, scope, builder, 2, 2, "Synchronize")
    }

    /// Records the reset of an anonymous `Reg(x, reset: v)` / `Reg(x, noreset)` / `Reg(x)`
    /// register given its arguments after `x`.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_anon_reg_reset(
        &mut self,
        sig: SignalId,
        ty: &ElabType,
        clock: &ElabClock,
        extra_args: &[AstExpr],
        span: Span,
        scope: &Scope,
        builder: &mut ModuleBuilder,
    ) {
        let mut reset = RegReset::Default;
        for a in extra_args {
            match a {
                AstExpr::NamedArg { name, value, .. } if name.name == "reset" => {
                    reset = RegReset::Value((**value).clone());
                }
                AstExpr::Ident(id) if id.name == "noreset" => {
                    reset = RegReset::NoReset(id.span);
                }
                _ => {}
            }
        }
        let stmts = self.reg_reset_stmts(sig, ty, clock, &reset, span, scope, builder);
        builder.set_reg_reset(sig, clock, stmts);
    }

    /// Name of the `@reset` variant of union type `ty`: `Invalid` for `Option`.
    fn reset_variant(&self, ty: &ElabType) -> Option<String> {
        let ElabType::Union { file_id, .. } = ty else {
            return None;
        };
        match file_id {
            None => Some("Invalid".to_string()),
            Some((file, item)) => match self.get_item(*file, *item) {
                TopLevelItem::Union(d) => d
                    .variants
                    .iter()
                    .find(|v| v.reset_attr.is_some())
                    .map(|v| v.name.name.clone()),
                _ => None,
            },
        }
    }

    /// Default reset slices of `ty` placed at bit `lo` (§6.3).
    fn default_reset_slices(&self, ty: &ElabType, lo: u32, out: &mut Vec<(u32, BitConst)>) {
        visit_reset_leaves(ty, lo, &mut |leaf, leaf_lo| {
            if let ElabType::Union {
                tag_width,
                variants,
                ..
            } = leaf
            {
                let Some(name) = self.reset_variant(leaf) else {
                    return;
                };
                if let Some((_, tag, _)) = variants.iter().find(|(n, _, _)| *n == name) {
                    out.push((leaf_lo, BitConst::from_u64(*tag, *tag_width)));
                }
            }
        });
    }

    /// Bit ranges `(lo, width)` that an explicit reset value `value` of type `ty` resets (§6.2):
    /// only the tag for a payload-less union variant, applied recursively through structs, tuples,
    /// and arrays, and the whole value otherwise.
    fn reset_mask_for_value(
        &self,
        value: &BitConst,
        ty: &ElabType,
        lo: u32,
        out: &mut Vec<(u32, u32)>,
    ) {
        visit_reset_leaves(ty, lo, &mut |leaf, leaf_lo| match leaf {
            ElabType::Union {
                tag_width,
                variants,
                ..
            } => {
                let tag_bits = slice_bits(value, leaf_lo, *tag_width);
                let is_payloadless = tag_bits.as_u128().is_some_and(|tag| {
                    variants
                        .iter()
                        .any(|(_, vtag, payload)| u128::from(*vtag) == tag && payload.is_none())
                });
                if is_payloadless {
                    out.push((leaf_lo, *tag_width));
                } else {
                    out.push((leaf_lo, leaf.width()));
                }
            }
            ElabType::Bits(_) | ElabType::Int(_) | ElabType::Enum { .. } => {
                out.push((leaf_lo, leaf.width()));
            }
            ElabType::Struct { .. } | ElabType::Tuple(_) | ElabType::Array { .. } => {
                unreachable!("visit_reset_leaves visits only non-composite leaves")
            }
        });
    }
}

fn visit_reset_leaves(ty: &ElabType, lo: u32, f: &mut impl FnMut(&ElabType, u32)) {
    match ty {
        ElabType::Struct { fields, .. } => {
            let mut off = lo;
            for (_, fty) in fields {
                visit_reset_leaves(fty, off, f);
                off += fty.width();
            }
        }
        ElabType::Tuple(elems) => {
            let mut off = lo;
            for ety in elems {
                visit_reset_leaves(ety, off, f);
                off += ety.width();
            }
        }
        ElabType::Array { element, length } => {
            let ew = element.width();
            for i in 0..*length {
                visit_reset_leaves(element, lo + i * ew, f);
            }
        }
        ElabType::Union { .. }
        | ElabType::Bits(_)
        | ElabType::Int(_)
        | ElabType::Enum { .. } => f(ty, lo),
    }
}

/// Coalesces adjacent `(lo, width)` ranges into contiguous intervals.
fn merge_adjacent_ranges(ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    let mut sorted: Vec<(u32, u32)> = ranges.into_iter().filter(|&(_, w)| w > 0).collect();
    sorted.sort_by_key(|&(lo, _)| lo);
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(sorted.len());
    for (lo, w) in sorted {
        if let Some(last) = merged.last_mut()
            && last.0 + last.1 >= lo
        {
            let hi = (last.0 + last.1).max(lo + w);
            last.1 = hi - last.0;
        } else {
            merged.push((lo, w));
        }
    }
    merged
}

/// Bits `[lo, lo + w)` of `c` (MSB-first string).
fn slice_bits(c: &BitConst, lo: u32, w: u32) -> BitConst {
    let n = c.bits.len() as u32;
    debug_assert!(lo.checked_add(w).is_some_and(|hi| hi <= n));
    let from = (n - (lo + w)) as usize;
    let to = (n - lo) as usize;
    BitConst {
        width: w,
        bits: c.bits[from..to].to_string(),
    }
}
