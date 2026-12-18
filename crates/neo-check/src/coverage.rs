//! Prove coverage of an arbitrary leaf, without enumerating a parameterized array.
use crate::assign::{AssignTracker, ConcreteStep, path_to_concrete_steps, ranges_cover_all};
use crate::checker::Checker;
use crate::types::{AssignPath, AssignRoot, AssignStep, LogicTy};
use neo_diag::{Diagnostic, Span};
use neo_z3::{BoolExpr, IntExpr, SymbolicVar, Validity};

struct Gap {
    condition: BoolExpr,
    path: AssignPath,
    unknown: bool,
}

impl Checker<'_> {
    // An outer loop fixes the current instance, both when checking a declaration
    // and when comparing branches. Only inner loops may contribute more writers.
    fn iteration_writers(
        &self,
        tracker: &AssignTracker,
        root: &AssignRoot,
    ) -> Option<AssignTracker> {
        if self.active_loop_vars.is_empty() {
            return None;
        }
        let mut scoped = AssignTracker::new();
        for writer in tracker.paths_for_root(root) {
            let mut path = writer.clone();
            path.bound_vars
                .retain(|v| !self.active_loop_vars.contains(v));
            scoped.insert_unchecked(path, &self.solver);
        }
        Some(scoped)
    }

    pub(crate) fn require_coverage(
        &mut self,
        ty: &LogicTy,
        root: AssignRoot,
        tracker: &AssignTracker,
        span: Span,
        code: &'static str,
    ) {
        let local = self.iteration_writers(tracker, &root);
        let tracker = local.as_ref().unwrap_or(tracker);
        let target = AssignPath::unconditional(root, vec![]);
        if self.loop_fills_target(ty, &target.root, tracker) {
            return;
        }
        let Some(gap) = self.find_gap(ty, &target, tracker) else {
            return;
        };
        let name = target.display_name();
        if gap.unknown {
            self.emit_error(
                "solver_unknown",
                span,
                format!("Could not prove complete assignment of `{name}`."),
            );
            return;
        }
        let partial = tracker.has_any_for_root(&target.root, &self.solver);
        let mut diag = if partial {
            Diagnostic::error(
                "incomplete_assignment",
                span,
                format!("`{name}` is partially assigned."),
            )
        } else {
            Diagnostic::error(code, span, format!("`{name}` is never assigned."))
        };
        let mut vars = self.active_symbolic_params.clone();
        for (i, step) in gap.path.steps.iter().enumerate() {
            let expr = match step {
                AssignStep::ArrayIndex(x) => x,
                AssignStep::BitSelect(r) => &r[0].0,
                _ => continue,
            };
            vars.push(SymbolicVar::Int {
                name: format!("@{i}"),
                expr: expr.clone(),
            });
        }
        let model = self
            .solver
            .counterexample(&gap.condition, &vars)
            .unwrap_or_default();
        let mut missing = name;
        for (i, step) in gap.path.steps.iter().enumerate() {
            let value = || {
                model
                    .iter()
                    .find(|(n, _)| *n == format!("@{i}"))
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_else(|| "..".to_string())
            };
            missing.push_str(&match step {
                AssignStep::Field(f) => format!(".{f}"),
                AssignStep::TupleIndex(idx) => format!(".{idx}"),
                AssignStep::ArrayIndex(_) => format!("[{}]", value()),
                AssignStep::BitSelect(_) => format!("{{{}}}", value()),
            });
        }
        if partial {
            diag.notes.push(format!("missing a driver for `{missing}`"));
        }
        let params: Vec<_> = model
            .iter()
            .filter(|(n, _)| !n.starts_with('@'))
            .map(|(n, v)| format!("`{n} = {v}`"))
            .collect();
        if !params.is_empty() {
            diag.notes
                .push(format!("for example, when {}", params.join(", ")));
        }
        self.diagnostics.push(diag);
    }

    /// Bounds and injectivity are checked independently at the assignment
    /// and loop sites. For a rectangular iteration space a single writer
    /// covering as many distinct locations as the destination is surjective.
    /// This avoids quantified nonlinear arithmetic for flat[i * n + j].
    fn loop_fills_target(&self, ty: &LogicTy, root: &AssignRoot, tracker: &AssignTracker) -> bool {
        let [p] = tracker.paths_for_root(root) else {
            return false;
        };
        if p.bound_vars.is_empty() {
            return false;
        }
        let Some(guard) = &p.guard else { return false };
        let (capacity, stride) = match (ty, p.steps.as_slice()) {
            (LogicTy::Array { len, .. }, [AssignStep::ArrayIndex(_)]) => (len, self.ctx.int_val(1)),
            (LogicTy::Bits(w) | LogicTy::Int(w), [AssignStep::BitSelect(rs)]) if rs.len() == 1 => (
                w,
                rs[0].0.sub(&rs[0].1).add(&self.ctx.int_val(1)).simplify(),
            ),
            _ => return false,
        };
        let fresh: Vec<_> = p
            .bound_vars
            .iter()
            .map(|_| self.ctx.fresh_int("independent"))
            .collect();
        let subs: Vec<_> = p.bound_vars.iter().zip(&fresh).collect();
        let independent = |v: &IntExpr| v == &v.substitute(&subs);
        if !independent(&stride)
            || self.solver.check_validity(&stride.gt(&self.ctx.int_val(0))) != Validity::Valid
        {
            return false;
        }
        let mut size = stride;
        let mut domain = self.ctx.bool_val(true);
        for v in &p.bound_vars {
            let Some((bounds, n)) = self.loop_domains.get(v) else {
                return false;
            };
            if !independent(n)
                || self.solver.check_validity(&n.ge(&self.ctx.int_val(0))) != Validity::Valid
            {
                return false;
            }
            domain = domain.and(bounds);
            size = size.mul(n);
        }
        self.solver.check_implies(&domain, guard) == Validity::Valid
            && self.solver.check_validity(&size.eq(capacity)) == Validity::Valid
    }

    fn is_concretely_covered(
        &mut self,
        ty: &LogicTy,
        root: &AssignRoot,
        prefix: &mut Vec<ConcreteStep>,
        tracker: &AssignTracker,
    ) -> bool {
        if tracker.has_concrete_exact(root, prefix) {
            return true;
        }
        match ty {
            LogicTy::Invalid => true,
            LogicTy::Struct { decl, args } => {
                let Some(fields) = self.instantiate_struct_fields(*decl, args) else {
                    return false;
                };
                for (field, fty, _) in fields {
                    prefix.push(ConcreteStep::Field(field));
                    let covered = self.is_concretely_covered(&fty, root, prefix, tracker);
                    prefix.pop();
                    if !covered {
                        return false;
                    }
                }
                true
            }
            LogicTy::Tuple(elems) => {
                for (i, elem_ty) in elems.iter().enumerate() {
                    prefix.push(ConcreteStep::TupleIndex(i as u32));
                    let covered = self.is_concretely_covered(elem_ty, root, prefix, tracker);
                    prefix.pop();
                    if !covered {
                        return false;
                    }
                }
                true
            }
            LogicTy::Array { elem, len } => {
                let Some(n) = len.as_i64() else {
                    return false;
                };
                if !(0..=65536).contains(&n) {
                    return false;
                }
                for i in 0..n {
                    prefix.push(ConcreteStep::ArrayIndex(i));
                    let covered = self.is_concretely_covered(elem, root, prefix, tracker);
                    prefix.pop();
                    if !covered {
                        return false;
                    }
                }
                true
            }
            LogicTy::Bits(w) | LogicTy::Int(w) => {
                let Some(width) = w.as_i64() else {
                    return false;
                };
                if width <= 0 {
                    return true;
                }
                let avail = tracker.concrete_bitsel_unguarded(root, prefix);
                ranges_cover_all(avail, &[(0, width - 1)])
            }
            _ => false,
        }
    }

    fn find_gap(
        &mut self,
        ty: &LogicTy,
        path: &AssignPath,
        tracker: &AssignTracker,
    ) -> Option<Gap> {
        if tracker.covers_path(path, &self.ctx, &self.solver) {
            return None;
        }
        if path.bound_vars.is_empty()
            && path
                .guard
                .as_ref()
                .is_none_or(|g| g.as_bool() == Some(true))
            && let Some(mut concrete_prefix) = path_to_concrete_steps(&path.steps)
            && self.is_concretely_covered(ty, &path.root, &mut concrete_prefix, tracker)
        {
            return None;
        }
        match ty {
            LogicTy::Invalid => None,
            LogicTy::Struct { decl, args } => self
                .instantiate_struct_fields(*decl, args)?
                .into_iter()
                .find_map(|(field, ty, _)| {
                    self.find_gap(&ty, &path.push(AssignStep::Field(field)), tracker)
                }),
            LogicTy::Tuple(elems) => elems.iter().enumerate().find_map(|(i, t)| {
                self.find_gap(t, &path.push(AssignStep::TupleIndex(i as u32)), tracker)
            }),
            LogicTy::Array { elem, len } => {
                let i = self.ctx.fresh_int("element");
                let bound = i.ge(&self.ctx.int_val(0)).and(&i.lt(len));
                let element = path
                    .push(AssignStep::ArrayIndex(i))
                    .with_context(Some(&bound), &[]);
                self.find_gap(elem, &element, tracker)
            }
            LogicTy::Bits(w) | LogicTy::Int(w) => self.bit_gap(
                path,
                tracker,
                &self.ctx.int_val(0),
                &w.sub(&self.ctx.int_val(1)),
            ),
            _ => {
                let width = self.compute_bit_width_silent(ty);
                let bound = width.map(|w| w.gt(&self.ctx.int_val(0)));
                self.leaf_gap(path.with_context(bound.as_ref(), &[]), tracker)
            }
        }
    }

    fn bit_gap(
        &self,
        path: &AssignPath,
        tracker: &AssignTracker,
        lo: &IntExpr,
        hi: &IntExpr,
    ) -> Option<Gap> {
        if path.bound_vars.is_empty()
            && path
                .guard
                .as_ref()
                .is_none_or(|g| g.as_bool() == Some(true))
            && let (Some(lo_i), Some(hi_i), Some(prefix)) =
                (lo.as_i64(), hi.as_i64(), path_to_concrete_steps(&path.steps))
            && (tracker.has_concrete_exact(&path.root, &prefix)
                || lo_i > hi_i
                || ranges_cover_all(
                    tracker.concrete_bitsel_unguarded(&path.root, &prefix),
                    &[(lo_i, hi_i)],
                ))
        {
            return None;
        }
        let bit = self.ctx.fresh_int("bit");
        let bound = bit.ge(lo).and(&bit.le(hi));
        self.leaf_gap(
            path.push(AssignStep::BitSelect(vec![(bit.clone(), bit)]))
                .with_context(Some(&bound), &[]),
            tracker,
        )
    }

    fn leaf_gap(&self, path: AssignPath, tracker: &AssignTracker) -> Option<Gap> {
        let condition = tracker.coverage_condition(&path, &self.ctx);
        let result = self.solver.check_validity(&condition);
        (result != Validity::Valid).then_some(Gap {
            condition,
            path,
            unknown: result == Validity::Unknown,
        })
    }

    /// A whole value and the union of its projections are equivalent drivers.
    pub(crate) fn branch_covers(&mut self, tracker: &AssignTracker, path: &AssignPath) -> bool {
        let local = self.iteration_writers(tracker, &path.root);
        let tracker = local.as_ref().unwrap_or(tracker);
        let mut fixed;
        let path = if local.is_some() {
            fixed = path.clone();
            fixed
                .bound_vars
                .retain(|v| !self.active_loop_vars.contains(v));
            &fixed
        } else {
            path
        };
        if tracker.covers_path(path, &self.ctx, &self.solver) {
            return true;
        }
        let Some(mut ty) = self
            .mod_ctx
            .local_types
            .get(&path.root)
            .cloned()
            .or_else(|| self.mod_ctx.sink_types.get(&path.root).cloned())
        else {
            return false;
        };
        for (i, step) in path.steps.iter().enumerate() {
            ty = match (step, ty) {
                (AssignStep::TupleIndex(j), LogicTy::Tuple(ts)) => ts[*j as usize].clone(),
                (AssignStep::ArrayIndex(_), LogicTy::Array { elem, .. }) => *elem,
                (AssignStep::Field(f), LogicTy::Struct { decl, args }) => {
                    let Some((_, field, _)) = self
                        .instantiate_struct_fields(decl, &args)
                        .and_then(|fs| fs.into_iter().find(|(n, _, _)| n == f))
                    else {
                        return false;
                    };
                    field
                }
                (AssignStep::BitSelect(rs), _) if i + 1 == path.steps.len() => {
                    let mut base = path.clone();
                    base.steps.pop();
                    return rs
                        .iter()
                        .all(|(hi, lo)| self.bit_gap(&base, tracker, lo, hi).is_none());
                }
                _ => return false,
            };
        }
        self.find_gap(&ty, path, tracker).is_none()
    }
}
