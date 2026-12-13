use std::collections::{HashMap, HashSet};

use neo_z3::{BoolExpr, IntExpr, Validity, Z3Context, Z3Solver};

use crate::types::{AssignPath, AssignRoot, AssignStep};

/// Result of attempting to record an assignment to an [`AssignPath`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOutcome {
    /// Target was not previously assigned and is now recorded.
    Ok,
    /// Target (or an overlapping parent/child path) was already assigned.
    Conflict,
    /// Z3 could not prove two symbolic array indices or bit ranges disjoint.
    SolverUnknown,
}

/// Tracks hierarchical hardware assignments within a module or logic block,
/// indexed by [`AssignRoot`] for O(1) root filtering.
#[derive(Debug, Clone, Default)]
pub struct AssignTracker {
    assigned: Vec<AssignPath>,
    by_root: HashMap<AssignRoot, Vec<AssignPath>>,
}

impl AssignTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn assigned_paths(&self) -> &[AssignPath] {
        &self.assigned
    }

    pub fn is_empty(&self) -> bool {
        self.assigned.is_empty()
    }

    /// Returns true if this tracker has at least one path whose guard is satisfiable.
    pub fn has_any_satisfiable(&self, solver: &Z3Solver) -> bool {
        self.assigned.iter().any(|p| {
            p.guard
                .as_ref()
                .is_none_or(|g| solver.check_validity(&g.not()) != Validity::Valid)
        })
    }

    fn paths_for_root(&self, root: &AssignRoot) -> &[AssignPath] {
        self.by_root.get(root).map_or(&[], Vec::as_slice)
    }

    /// Checks whether `path` overlaps any already-recorded assignment without recording it.
    pub fn check_conflict(&self, path: &AssignPath, solver: &Z3Solver) -> AssignOutcome {
        let mut saw_unknown = false;
        for existing in self.paths_for_root(&path.root) {
            match paths_disjoint(existing, path, solver) {
                Validity::Valid => {}
                Validity::Invalid => return AssignOutcome::Conflict,
                Validity::Unknown => saw_unknown = true,
            }
        }
        if saw_unknown {
            AssignOutcome::SolverUnknown
        } else {
            AssignOutcome::Ok
        }
    }

    /// Returns the symbolic disjointness condition that failed when `path` conflicts with an
    /// existing assignment in `self`, if the overlap involved symbolic indices, bit ranges, or guards.
    pub fn conflict_condition(&self, path: &AssignPath, solver: &Z3Solver) -> Option<BoolExpr> {
        for existing in self.paths_for_root(&path.root) {
            if paths_disjoint(existing, path, solver) == Validity::Invalid {
                return paths_disjoint_failing_cond(existing, path, solver);
            }
        }
        None
    }

    /// Records `path` as assigned, returning [`AssignOutcome::Conflict`] or
    /// [`AssignOutcome::SolverUnknown`] if it may overlap a previous assignment.
    pub fn record(&mut self, path: AssignPath, solver: &Z3Solver) -> AssignOutcome {
        let outcome = self.check_conflict(&path, solver);
        if outcome == AssignOutcome::Ok {
            self.by_root
                .entry(path.root.clone())
                .or_default()
                .push(path.clone());
            self.assigned.push(path);
        }
        outcome
    }

    /// Inserts `path` without conflict checking (used when merging branch unions).
    pub fn insert_unchecked(&mut self, path: AssignPath, solver: &Z3Solver) {
        if !self.contains_exact(&path, solver) {
            self.by_root
                .entry(path.root.clone())
                .or_default()
                .push(path.clone());
            self.assigned.push(path);
        }
    }

    /// Removes all assignments targeting a specific local signal root.
    pub fn remove_signal_root(&mut self, signal_id: u32) {
        self.assigned.retain(|p| {
            !matches!(p.root, AssignRoot::Signal { id, .. } if id == signal_id)
        });
        self.by_root
            .retain(|root, _| !matches!(root, AssignRoot::Signal { id, .. } if *id == signal_id));
    }

    /// Removes all assignments targeting any root in `roots` (used when exiting a scoped block
    /// such as a module-level `for` loop or `if` branch).
    pub fn remove_roots(&mut self, roots: &HashSet<AssignRoot>) {
        if roots.is_empty() {
            return;
        }
        self.assigned.retain(|p| !roots.contains(&p.root));
        self.by_root.retain(|root, _| !roots.contains(root));
    }

    /// Checks whether `self` contains an equivalent assignment path (same steps and guard) to `target`.
    pub fn contains_exact(&self, target: &AssignPath, solver: &Z3Solver) -> bool {
        self.paths_for_root(&target.root).iter().any(|p| {
            if paths_equal(p, target, solver) != Validity::Valid {
                return false;
            }
            match (&p.guard, &target.guard) {
                (None, None) => true,
                (Some(g1), Some(g2)) => {
                    g1 == g2 || solver.check_validity(&g1.eq(g2)) == Validity::Valid
                }
                (None, Some(g)) | (Some(g), None) => {
                    solver.check_validity(g) == Validity::Valid
                }
            }
        })
    }

    /// Checks whether two branch assignment sets assign the exact same set of targets,
    /// accounting for guarded assignments and quantified loop variables.
    pub fn same_target_set(&self, other: &Self, ctx: &Z3Context, solver: &Z3Solver) -> bool {
        for p in &self.assigned {
            if !other.covers_path(p, ctx, solver) {
                return false;
            }
        }
        for p in &other.assigned {
            if !self.covers_path(p, ctx, solver) {
                return false;
            }
        }
        true
    }

    /// Returns whether any satisfiable assignment targets `root` directly or via sub-paths.
    pub fn has_any_for_root(&self, root: &AssignRoot, solver: &Z3Solver) -> bool {
        self.paths_for_root(root).iter().any(|p| {
            p.guard
                .as_ref()
                .is_none_or(|g| solver.check_validity(&g.not()) != Validity::Valid)
        })
    }

    /// Returns whether any satisfiable assignment targets a strict sub-path under `prefix`
    /// (such as an array element `arr[i]` or bit-slice `x{hi:lo}`).
    pub fn has_any_strict_subpath(&self, prefix: &AssignPath, solver: &Z3Solver) -> bool {
        self.paths_for_root(&prefix.root).iter().any(|p| {
            if p.steps.len() <= prefix.steps.len() {
                return false;
            }
            let steps_match = prefix
                .steps
                .iter()
                .zip(p.steps.iter())
                .all(|(a, b)| match (a, b) {
                    (AssignStep::Field(f1), AssignStep::Field(f2)) => f1 == f2,
                    (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => i1 == i2,
                    _ => false,
                });
            if !steps_match {
                return false;
            }
            p.guard
                .as_ref()
                .is_none_or(|g| solver.check_validity(&g.not()) != Validity::Valid)
        })
    }

    /// Returns whether `root` itself (with empty step list) has been directly assigned.
    pub fn has_full_root(&self, root: &AssignRoot, solver: &Z3Solver) -> bool {
        let mut guards: Vec<&BoolExpr> = Vec::new();
        for p in self.paths_for_root(root) {
            if p.steps.is_empty() {
                match &p.guard {
                    None => return true,
                    Some(g) => guards.push(g),
                }
            }
        }
        if let Some(disj) = guards
            .into_iter()
            .cloned()
            .reduce(|acc, g| acc.or(&g))
        {
            solver.check_validity(&disj) == Validity::Valid
        } else {
            false
        }
    }

    /// Returns whether `prefix` (or any ancestor of `prefix`) is completely covered across all
    /// compile-time parameter values (used for undriven-sink checks).
    pub fn is_path_covered(&self, prefix: &AssignPath, solver: &Z3Solver) -> bool {
        let mut guards: Vec<&BoolExpr> = Vec::new();
        for p in self.paths_for_root(&prefix.root) {
            if p.steps.len() > prefix.steps.len() {
                continue;
            }
            let is_ancestor = p
                .steps
                .iter()
                .zip(prefix.steps.iter())
                .all(|(a, b)| match (a, b) {
                    (AssignStep::Field(f1), AssignStep::Field(f2)) => f1 == f2,
                    (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => i1 == i2,
                    _ => false,
                });
            if is_ancestor {
                match &p.guard {
                    None => return true,
                    Some(g) => guards.push(g),
                }
            }
        }
        if let Some(disj) = guards
            .into_iter()
            .cloned()
            .reduce(|acc, g| acc.or(&g))
        {
            solver.check_validity(&disj) == Validity::Valid
        } else {
            false
        }
    }

    /// Z3-aware coverage check: returns `true` iff the recorded paths in `self` provably
    /// cover all instances of `target` (handling symbolic array indices, bit-select ranges,
    /// path guards, and quantified loop variables).
    pub fn covers_path(&self, target: &AssignPath, ctx: &Z3Context, solver: &Z3Solver) -> bool {
        let candidates = self.paths_for_root(&target.root);
        let tg = target.guard.clone().unwrap_or_else(|| ctx.bool_val(true));

        // Fast check: if target's guard is unsatisfiable (e.g. empty loop `0..0`), it is vacuously covered.
        if let Some(ref g) = target.guard
            && solver.check_validity(&g.not()) == Validity::Valid
        {
            return true;
        }

        if candidates.is_empty() {
            return false;
        }

        // Fast path 1: quantifier-free single-wrapper coverage (exact or alpha-matched loop vars).
        for w in candidates {
            if w.bound_vars.is_empty() {
                if let Some(cover_cond) = path_covers_expr(w, target, ctx) {
                    let rhs = match &w.guard {
                        Some(wg) => wg.and(&cover_cond),
                        None => cover_cond,
                    };
                    if solver.check_implies(&tg, &rhs) == Validity::Valid {
                        return true;
                    }
                }
            } else if w.bound_vars.len() == target.bound_vars.len() {
                let subs: Vec<(&IntExpr, &IntExpr)> = w
                    .bound_vars
                    .iter()
                    .zip(target.bound_vars.iter())
                    .collect();
                let w_alpha = w.substitute(&subs);
                if let Some(cover_cond) = path_covers_expr(&w_alpha, target, ctx) {
                    let rhs = match &w_alpha.guard {
                        Some(wg) => wg.and(&cover_cond),
                        None => cover_cond,
                    };
                    if solver.check_implies(&tg, &rhs) == Validity::Valid {
                        return true;
                    }
                }
            }
        }

        solver.check_validity(&self.coverage_condition(target, ctx)) == Validity::Valid
    }

    /// A particular selected leaf must have at least one writer in the applicable
    /// configuration. Keep the formula so callers can report an uncovered index.
    pub(crate) fn coverage_condition(&self, target: &AssignPath, ctx: &Z3Context) -> BoolExpr {
        let candidates = self.paths_for_root(&target.root);
        let tg = target.guard.clone().unwrap_or_else(|| ctx.bool_val(true));
        // General fallback: disjunction over all candidates, existentially quantifying each
        // candidate's bound loop variables (freshly renamed so they never clash with `target`).
        let mut disjuncts: Vec<BoolExpr> = Vec::new();
        for w in candidates {
            if w.bound_vars.is_empty() {
                if let Some(cover_cond) = path_covers_expr(w, target, ctx) {
                    let term = match &w.guard {
                        Some(wg) => wg.and(&cover_cond),
                        None => cover_cond,
                    };
                    disjuncts.push(term);
                }
            } else {
                let fresh: Vec<IntExpr> = w
                    .bound_vars
                    .iter()
                    .enumerate()
                    .map(|(k, _)| ctx.fresh_int(&format!("__cov_{k}")))
                    .collect();
                let subs: Vec<(&IntExpr, &IntExpr)> =
                    w.bound_vars.iter().zip(fresh.iter()).collect();
                let w_fresh = w.substitute(&subs);
                if let Some(cover_cond) = path_covers_expr(&w_fresh, target, ctx) {
                    let body = match &w_fresh.guard {
                        Some(wg) => wg.and(&cover_cond),
                        None => cover_cond,
                    };
                    let fresh_refs: Vec<&IntExpr> = fresh.iter().collect();
                    disjuncts.push(ctx.exists_ints(&fresh_refs, &body));
                }
            }
        }

        let covered = disjuncts
            .into_iter()
            .reduce(|acc, d| acc.or(&d))
            .unwrap_or_else(|| ctx.bool_val(false));
        tg.implies(&covered)
    }
}

/// Builds a symbolic Boolean condition that holds iff `wrapper`'s steps cover `target`'s steps.
/// Returns `None` if the structural path prefixes (`root`, `Field`, `TupleIndex`, step kinds) are incompatible.
pub fn path_covers_expr(
    wrapper: &AssignPath,
    target: &AssignPath,
    ctx: &Z3Context,
) -> Option<BoolExpr> {
    if wrapper.root != target.root || wrapper.steps.len() > target.steps.len() {
        return None;
    }
    let mut conjuncts: Vec<BoolExpr> = Vec::new();
    for (ws, ts) in wrapper.steps.iter().zip(target.steps.iter()) {
        match (ws, ts) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) => {
                if f1 != f2 {
                    return None;
                }
            }
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => {
                if i1 != i2 {
                    return None;
                }
            }
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                conjuncts.push(i1.eq(i2));
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                for (m2, l2) in r2 {
                    let covered_r2 = r1
                        .iter()
                        .map(|(m1, l1)| m1.ge(m2).and(&l1.le(l2)))
                        .reduce(|acc, c| acc.or(&c))?;
                    conjuncts.push(covered_r2);
                }
            }
            _ => return None,
        }
    }
    Some(
        conjuncts
            .into_iter()
            .reduce(|acc, c| acc.and(&c))
            .unwrap_or_else(|| ctx.bool_val(true)),
    )
}

/// Z3-aware path containment check for a single `wrapper` path without quantifiers.
pub fn path_covers(wrapper: &AssignPath, target: &AssignPath, solver: &Z3Solver) -> bool {
    if wrapper.root != target.root || wrapper.steps.len() > target.steps.len() {
        return false;
    }
    let check = |cond: &BoolExpr| match &target.guard {
        Some(tg) => solver.check_implies(tg, cond),
        None => solver.check_validity(cond),
    };
    if let Some(ref wg) = wrapper.guard
        && check(wg) != Validity::Valid
    {
        return false;
    }
    wrapper
        .steps
        .iter()
        .zip(target.steps.iter())
        .all(|(ws, ts)| match (ws, ts) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) => f1 == f2,
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => i1 == i2,
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                check(&i1.eq(i2)) == Validity::Valid
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => r2.iter().all(|(m2, l2)| {
                r1.iter()
                    .any(|(m1, l1)| check(&m1.ge(m2).and(&l1.le(l2))) == Validity::Valid)
            }),
            _ => false,
        })
}

fn combine_guards(a: Option<&BoolExpr>, b: Option<&BoolExpr>) -> Option<BoolExpr> {
    match (a, b) {
        (None, None) => None,
        (Some(g), None) | (None, Some(g)) => Some(g.clone()),
        (Some(ga), Some(gb)) => Some(ga.and(gb)),
    }
}

/// Checks whether two assignment paths are provably disjoint (accounting for guards).
///
/// - `Valid`: definitely disjoint (safe to assign both).
/// - `Invalid`: definitely or possibly overlapping (conflict).
/// - `Unknown`: Z3 could not decide disjointness.
pub fn paths_disjoint(a: &AssignPath, b: &AssignPath, solver: &Z3Solver) -> Validity {
    if a.root != b.root {
        return Validity::Valid;
    }
    let combined_guard = combine_guards(a.guard.as_ref(), b.guard.as_ref());
    let check = |cond: &BoolExpr| match combined_guard {
        Some(ref g) => solver.check_implies(g, cond),
        None => solver.check_validity(cond),
    };

    let mut saw_unknown = false;
    let mut disjuncts: Vec<BoolExpr> = Vec::new();
    for (s1, s2) in a.steps.iter().zip(b.steps.iter()) {
        match (s1, s2) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) => {
                if f1 != f2 {
                    return Validity::Valid;
                }
            }
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => {
                if i1 != i2 {
                    return Validity::Valid;
                }
            }
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                let cond = i1.neq(i2);
                match check(&cond) {
                    Validity::Valid => return Validity::Valid,
                    Validity::Unknown => {
                        // Do not early-bail: a deeper step like `.a` vs `.b` may still prove disjointness.
                        saw_unknown = true;
                    }
                    Validity::Invalid => {
                        // Could be equal; continue checking deeper steps (e.g., `arr[i].a` vs `arr[i].b`).
                    }
                }
                disjuncts.push(cond);
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                let Some(cond) = bit_ranges_disjoint_expr(r1, r2) else {
                    return Validity::Valid;
                };
                match check(&cond) {
                    Validity::Valid => return Validity::Valid,
                    Validity::Unknown => {
                        saw_unknown = true;
                        disjuncts.push(cond);
                        break;
                    }
                    Validity::Invalid => {
                        disjuncts.push(cond);
                        // If both bit-selects are identical, they share the same virtual bit
                        // coordinates and deeper chained bit-selects (e.g. `x{7:4, 1:0}{5:4}`
                        // vs `x{7:4, 1:0}{3:0}`) can still prove disjointness.
                        if bit_ranges_equal(r1, r2, combined_guard.as_ref(), solver)
                            != Validity::Valid
                        {
                            break;
                        }
                    }
                }
            }
            _ => break,
        }
    }

    // If multiple symbolic steps exist (e.g. 2D array `arr[i][j]`), their disjunction may hold
    // even when neither step alone is implied.
    if disjuncts.len() > 1
        && let Some(combined) = disjuncts.into_iter().reduce(|acc, c| acc.or(&c))
    {
        match check(&combined) {
            Validity::Valid => return Validity::Valid,
            Validity::Unknown => return Validity::Unknown,
            Validity::Invalid => return Validity::Invalid,
        }
    }

    // One path is a prefix of (or identical to) the other: disjoint iff guards are mutually exclusive.
    if let Some(ref g) = combined_guard {
        match solver.check_validity(&g.not()) {
            Validity::Valid => return Validity::Valid,
            Validity::Unknown => return Validity::Unknown,
            Validity::Invalid => {}
        }
    }

    if saw_unknown {
        Validity::Unknown
    } else {
        Validity::Invalid
    }
}

fn bit_ranges_equal(
    r1: &[(IntExpr, IntExpr)],
    r2: &[(IntExpr, IntExpr)],
    guard: Option<&BoolExpr>,
    solver: &Z3Solver,
) -> Validity {
    if r1.len() != r2.len() {
        return Validity::Invalid;
    }
    let check = |cond: &BoolExpr| match guard {
        Some(g) => solver.check_implies(g, cond),
        None => solver.check_validity(cond),
    };
    let mut acc = Validity::Valid;
    for ((m1, l1), (m2, l2)) in r1.iter().zip(r2.iter()) {
        match check(&m1.eq(m2).and(&l1.eq(l2))) {
            Validity::Valid => {}
            Validity::Invalid => return Validity::Invalid,
            Validity::Unknown => acc = Validity::Unknown,
        }
    }
    acc
}

/// Checks whether two assignment paths refer to the exact same location (steps only).
pub fn paths_equal(a: &AssignPath, b: &AssignPath, solver: &Z3Solver) -> Validity {
    if a.root != b.root || a.steps.len() != b.steps.len() {
        return Validity::Invalid;
    }
    let mut acc = Validity::Valid;
    for (s1, s2) in a.steps.iter().zip(b.steps.iter()) {
        let eq = match (s1, s2) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) => {
                if f1 == f2 {
                    Validity::Valid
                } else {
                    Validity::Invalid
                }
            }
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => {
                if i1 == i2 {
                    Validity::Valid
                } else {
                    Validity::Invalid
                }
            }
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                solver.check_validity(&i1.eq(i2))
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                if r1.len() != r2.len() {
                    Validity::Invalid
                } else {
                    let mut r_acc = Validity::Valid;
                    for ((m1, l1), (m2, l2)) in r1.iter().zip(r2.iter()) {
                        let cond = m1.eq(m2).and(&l1.eq(l2));
                        r_acc = crate::types::combine_validity(r_acc, solver.check_validity(&cond));
                        if r_acc == Validity::Invalid {
                            break;
                        }
                    }
                    r_acc
                }
            }
            _ => Validity::Invalid,
        };
        acc = crate::types::combine_validity(acc, eq);
        if acc == Validity::Invalid {
            return Validity::Invalid;
        }
    }
    acc
}

fn bit_ranges_disjoint_expr(
    r1: &[(IntExpr, IntExpr)],
    r2: &[(IntExpr, IntExpr)],
) -> Option<BoolExpr> {
    // Each pair is (msb, lsb) with msb >= lsb. Two ranges [l1, m1] and [l2, m2] are disjoint
    // iff m1 < l2 || m2 < l1.
    let mut conjuncts = Vec::new();
    for (m1, l1) in r1 {
        for (m2, l2) in r2 {
            conjuncts.push(m1.lt(l2).or(&m2.lt(l1)));
        }
    }
    conjuncts.into_iter().reduce(|acc, c| acc.and(&c))
}

fn bit_ranges_disjoint_failing_cond(
    r1: &[(IntExpr, IntExpr)],
    r2: &[(IntExpr, IntExpr)],
    guard: Option<&BoolExpr>,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    let check = |cond: &BoolExpr| match guard {
        Some(g) => solver.check_implies(g, cond),
        None => solver.check_validity(cond),
    };
    for (m1, l1) in r1 {
        for (m2, l2) in r2 {
            let cond = m1.lt(l2).or(&m2.lt(l1));
            if check(&cond) == Validity::Invalid {
                return Some(cond);
            }
        }
    }
    None
}

pub fn paths_disjoint_failing_cond(
    a: &AssignPath,
    b: &AssignPath,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    if a.root != b.root {
        return None;
    }
    let combined_guard = combine_guards(a.guard.as_ref(), b.guard.as_ref());
    let check = |cond: &BoolExpr| match combined_guard {
        Some(ref g) => solver.check_implies(g, cond),
        None => solver.check_validity(cond),
    };
    let mut disjuncts: Vec<BoolExpr> = Vec::new();
    for (s1, s2) in a.steps.iter().zip(b.steps.iter()) {
        match (s1, s2) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) if f1 == f2 => {}
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) if i1 == i2 => {}
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                let cond = i1.neq(i2);
                if check(&cond) == Validity::Invalid {
                    disjuncts.push(cond);
                } else {
                    return None;
                }
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                let cond = bit_ranges_disjoint_failing_cond(r1, r2, combined_guard.as_ref(), solver)?;
                disjuncts.push(cond);
                if bit_ranges_equal(r1, r2, combined_guard.as_ref(), solver) != Validity::Valid {
                    break;
                }
            }
            _ => break,
        }
    }
    let step_cond = disjuncts.into_iter().reduce(|acc, c| acc.or(&c));
    match (combined_guard, step_cond) {
        (Some(g), Some(sc)) => Some(g.implies(&sc)),
        (Some(g), None) => Some(g.not()),
        (None, Some(sc)) => Some(sc),
        (None, None) => None,
    }
}
