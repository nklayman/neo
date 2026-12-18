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

/// Concrete, quantifier-free projection step used to index assignments in [`AssignTracker`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ConcreteStep {
    Field(String),
    TupleIndex(u32),
    ArrayIndex(i64),
}

enum ConcreteKind {
    Whole,
    Exact(Vec<ConcreteStep>),
    BitSel {
        prefix: Vec<ConcreteStep>,
        ranges: Vec<(i64, i64)>,
    },
    Symbolic,
}

pub(crate) fn path_to_concrete_steps(steps: &[AssignStep]) -> Option<Vec<ConcreteStep>> {
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        match step {
            AssignStep::Field(f) => out.push(ConcreteStep::Field(f.clone())),
            AssignStep::TupleIndex(i) => out.push(ConcreteStep::TupleIndex(*i)),
            AssignStep::ArrayIndex(idx) => out.push(ConcreteStep::ArrayIndex(idx.as_i64()?)),
            AssignStep::BitSelect(_) => return None,
        }
    }
    Some(out)
}

fn path_is_unguarded(path: &AssignPath) -> bool {
    path.bound_vars.is_empty()
        && path
            .guard
            .as_ref()
            .is_none_or(|g| g.as_bool() == Some(true))
}

fn classify_path_steps(path: &AssignPath) -> ConcreteKind {
    if !path.bound_vars.is_empty() {
        return ConcreteKind::Symbolic;
    }
    if path.steps.is_empty() {
        return ConcreteKind::Whole;
    }
    let mut prefix = Vec::with_capacity(path.steps.len());
    for (i, step) in path.steps.iter().enumerate() {
        match step {
            AssignStep::Field(f) => prefix.push(ConcreteStep::Field(f.clone())),
            AssignStep::TupleIndex(idx) => prefix.push(ConcreteStep::TupleIndex(*idx)),
            AssignStep::ArrayIndex(idx) => {
                let Some(v) = idx.as_i64() else {
                    return ConcreteKind::Symbolic;
                };
                prefix.push(ConcreteStep::ArrayIndex(v));
            }
            AssignStep::BitSelect(r) => {
                if i + 1 != path.steps.len() {
                    return ConcreteKind::Symbolic;
                }
                let mut ranges = Vec::with_capacity(r.len());
                for (m, l) in r {
                    let (Some(mi), Some(li)) = (m.as_i64(), l.as_i64()) else {
                        return ConcreteKind::Symbolic;
                    };
                    ranges.push((mi, li));
                }
                return ConcreteKind::BitSel { prefix, ranges };
            }
        }
    }
    ConcreteKind::Exact(prefix)
}

#[derive(Debug, Clone, Default)]
struct RootBucket {
    paths: Vec<AssignPath>,
    whole_unguarded: Option<usize>,
    whole_entries: Vec<usize>,
    concrete_exact: HashMap<Vec<ConcreteStep>, Vec<usize>>,
    concrete_exact_unguarded: HashMap<Vec<ConcreteStep>, usize>,
    concrete_prefixes: HashSet<Vec<ConcreteStep>>,
    concrete_bitsel: HashMap<Vec<ConcreteStep>, Vec<usize>>,
    concrete_bitsel_unguarded: HashMap<Vec<ConcreteStep>, Vec<(i64, i64)>>,
    symbolic_indices: Vec<usize>,
}

impl RootBucket {
    fn push(&mut self, path: AssignPath) {
        let idx = self.paths.len();
        let unguarded = path_is_unguarded(&path);
        match classify_path_steps(&path) {
            ConcreteKind::Whole => {
                if unguarded {
                    self.whole_unguarded.get_or_insert(idx);
                }
                self.whole_entries.push(idx);
            }
            ConcreteKind::Exact(key) => {
                for len in 1..key.len() {
                    self.concrete_prefixes.insert(key[..len].to_vec());
                }
                if unguarded {
                    self.concrete_exact_unguarded
                        .entry(key.clone())
                        .or_insert(idx);
                }
                self.concrete_exact.entry(key).or_default().push(idx);
            }
            ConcreteKind::BitSel { prefix, ranges } => {
                for len in 1..=prefix.len() {
                    self.concrete_prefixes.insert(prefix[..len].to_vec());
                }
                if unguarded {
                    self.concrete_bitsel_unguarded
                        .entry(prefix.clone())
                        .or_default()
                        .extend(ranges);
                }
                self.concrete_bitsel.entry(prefix).or_default().push(idx);
            }
            ConcreteKind::Symbolic => {
                self.symbolic_indices.push(idx);
            }
        }
        self.paths.push(path);
    }

    fn covers_unguarded_concrete(&self, steps: &[AssignStep]) -> bool {
        if self.whole_unguarded.is_some() {
            return true;
        }
        if steps.is_empty() {
            return false;
        }
        if let Some(key) = path_to_concrete_steps(steps) {
            for len in 1..=key.len() {
                if self.concrete_exact_unguarded.contains_key(&key[..len]) {
                    return true;
                }
            }
            return false;
        }
        if let Some((AssignStep::BitSelect(target_ranges), prefix_steps)) = steps.split_last()
            && let Some(prefix) = path_to_concrete_steps(prefix_steps)
        {
            for len in 1..=prefix.len() {
                if self.concrete_exact_unguarded.contains_key(&prefix[..len]) {
                    return true;
                }
            }
            if let Some(avail) = self.concrete_bitsel_unguarded.get(&prefix) {
                let mut target_concrete = Vec::with_capacity(target_ranges.len());
                for (m, l) in target_ranges {
                    let (Some(mi), Some(li)) = (m.as_i64(), l.as_i64()) else {
                        return false;
                    };
                    if li > mi {
                        return false;
                    }
                    target_concrete.push((li, mi));
                }
                return ranges_cover_all(avail, &target_concrete);
            }
        }
        false
    }
}

pub(crate) fn ranges_cover_all(avail: &[(i64, i64)], needed: &[(i64, i64)]) -> bool {
    if avail.is_empty() {
        return false;
    }
    let mut intervals: Vec<(i64, i64)> = avail
        .iter()
        .map(|&(m, l)| (l.min(m), m.max(l)))
        .collect();
    intervals.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some((_, cur_hi)) = merged.last_mut()
            && lo <= cur_hi.saturating_add(1)
        {
            *cur_hi = (*cur_hi).max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    needed.iter().all(|&(t_lo, t_hi)| {
        let pos = merged.partition_point(|&(lo, _)| lo <= t_lo);
        pos > 0 && merged[pos - 1].1 >= t_hi
    })
}

/// Tracks hierarchical hardware assignments within a module or logic block,
/// indexed by [`AssignRoot`] and concrete step keys for fast conflict/coverage queries.
#[derive(Debug, Clone, Default)]
pub struct AssignTracker {
    assigned: Vec<AssignPath>,
    by_root: HashMap<AssignRoot, RootBucket>,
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
        self.assigned
            .iter()
            .any(|p| is_guard_satisfiable(p.guard.as_ref(), solver))
    }

    pub(crate) fn paths_for_root(&self, root: &AssignRoot) -> &[AssignPath] {
        self.by_root.get(root).map_or(&[], |b| b.paths.as_slice())
    }

    pub(crate) fn has_concrete_exact(&self, root: &AssignRoot, key: &[ConcreteStep]) -> bool {
        let Some(bucket) = self.by_root.get(root) else {
            return false;
        };
        if bucket.whole_unguarded.is_some() {
            return true;
        }
        (1..=key.len()).any(|len| bucket.concrete_exact_unguarded.contains_key(&key[..len]))
    }

    pub(crate) fn concrete_bitsel_unguarded(
        &self,
        root: &AssignRoot,
        prefix: &[ConcreteStep],
    ) -> &[(i64, i64)] {
        self.by_root
            .get(root)
            .and_then(|b| b.concrete_bitsel_unguarded.get(prefix))
            .map_or(&[], Vec::as_slice)
    }

    /// Checks whether `path` overlaps any already-recorded assignment without recording it.
    pub fn check_conflict(&self, path: &AssignPath, solver: &Z3Solver) -> AssignOutcome {
        let Some(bucket) = self.by_root.get(&path.root) else {
            return AssignOutcome::Ok;
        };
        let mut saw_unknown = false;
        let check_indices = |indices: &[usize], saw_unknown: &mut bool| -> Option<AssignOutcome> {
            for &idx in indices {
                match paths_disjoint(&bucket.paths[idx], path, solver) {
                    Validity::Valid => {}
                    Validity::Invalid => return Some(AssignOutcome::Conflict),
                    Validity::Unknown => *saw_unknown = true,
                }
            }
            None
        };

        match classify_path_steps(path) {
            ConcreteKind::Exact(key) if !bucket.concrete_prefixes.contains(&key) => {
                if let Some(res) = check_indices(&bucket.whole_entries, &mut saw_unknown) {
                    return res;
                }
                for len in 1..=key.len() {
                    if let Some(idxs) = bucket.concrete_exact.get(&key[..len])
                        && let Some(res) = check_indices(idxs, &mut saw_unknown)
                    {
                        return res;
                    }
                }
                for len in 0..=key.len() {
                    if let Some(idxs) = bucket.concrete_bitsel.get(&key[..len])
                        && let Some(res) = check_indices(idxs, &mut saw_unknown)
                    {
                        return res;
                    }
                }
                if let Some(res) = check_indices(&bucket.symbolic_indices, &mut saw_unknown) {
                    return res;
                }
            }
            ConcreteKind::BitSel { prefix, .. } if !bucket.concrete_prefixes.contains(&prefix) => {
                if let Some(res) = check_indices(&bucket.whole_entries, &mut saw_unknown) {
                    return res;
                }
                for len in 1..=prefix.len() {
                    if let Some(idxs) = bucket.concrete_exact.get(&prefix[..len])
                        && let Some(res) = check_indices(idxs, &mut saw_unknown)
                    {
                        return res;
                    }
                }
                for len in 0..=prefix.len() {
                    if let Some(idxs) = bucket.concrete_bitsel.get(&prefix[..len])
                        && let Some(res) = check_indices(idxs, &mut saw_unknown)
                    {
                        return res;
                    }
                }
                if let Some(res) = check_indices(&bucket.symbolic_indices, &mut saw_unknown) {
                    return res;
                }
            }
            _ => {
                for existing in &bucket.paths {
                    match paths_disjoint(existing, path, solver) {
                        Validity::Valid => {}
                        Validity::Invalid => return AssignOutcome::Conflict,
                        Validity::Unknown => saw_unknown = true,
                    }
                }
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

    /// Removes all assignments targeting any local signal ID in `signal_ids` in a single pass.
    pub fn remove_signal_roots(&mut self, signal_ids: &HashSet<u32>) {
        if signal_ids.is_empty() {
            return;
        }
        self.assigned.retain(|p| {
            !matches!(p.root, AssignRoot::Signal { id, .. } if signal_ids.contains(&id))
        });
        self.by_root.retain(|root, _| {
            !matches!(root, AssignRoot::Signal { id, .. } if signal_ids.contains(&id))
        });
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
        let Some(bucket) = self.by_root.get(&target.root) else {
            return false;
        };
        let matches_path = |p: &AssignPath| {
            if paths_equal(p, target, solver) != Validity::Valid {
                return false;
            }
            match (&p.guard, &target.guard) {
                (None, None) => true,
                (Some(g1), Some(g2)) => {
                    g1 == g2 || solver.check_validity(&g1.eq(g2)) == Validity::Valid
                }
                (None, Some(g)) | (Some(g), None) => {
                    g.as_bool() == Some(true) || solver.check_validity(g) == Validity::Valid
                }
            }
        };
        match classify_path_steps(target) {
            ConcreteKind::Whole => {
                bucket
                    .whole_entries
                    .iter()
                    .any(|&i| matches_path(&bucket.paths[i]))
                    || bucket
                        .symbolic_indices
                        .iter()
                        .any(|&i| matches_path(&bucket.paths[i]))
            }
            ConcreteKind::Exact(key) => {
                bucket
                    .concrete_exact
                    .get(&key)
                    .is_some_and(|idxs| idxs.iter().any(|&i| matches_path(&bucket.paths[i])))
                    || bucket
                        .symbolic_indices
                        .iter()
                        .any(|&i| matches_path(&bucket.paths[i]))
            }
            ConcreteKind::BitSel { prefix, .. } => {
                bucket
                    .concrete_bitsel
                    .get(&prefix)
                    .is_some_and(|idxs| idxs.iter().any(|&i| matches_path(&bucket.paths[i])))
                    || bucket
                        .symbolic_indices
                        .iter()
                        .any(|&i| matches_path(&bucket.paths[i]))
            }
            ConcreteKind::Symbolic => bucket.paths.iter().any(matches_path),
        }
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
        self.paths_for_root(root)
            .iter()
            .any(|p| is_guard_satisfiable(p.guard.as_ref(), solver))
    }

    /// Returns whether any satisfiable assignment targets a strict sub-path under `prefix`
    /// (such as an array element `arr[i]` or bit-slice `x{hi:lo}`).
    pub fn has_any_strict_subpath(&self, prefix: &AssignPath, solver: &Z3Solver) -> bool {
        self.paths_for_root(&prefix.root).iter().any(|p| {
            p.steps.len() > prefix.steps.len()
                && is_field_tuple_prefix(&prefix.steps, &p.steps)
                && is_guard_satisfiable(p.guard.as_ref(), solver)
        })
    }

    fn is_steps_covered(
        &self,
        root: &AssignRoot,
        steps: &[AssignStep],
        solver: &Z3Solver,
    ) -> bool {
        let mut guards: Vec<&BoolExpr> = Vec::new();
        for p in self.paths_for_root(root) {
            if is_field_tuple_prefix(&p.steps, steps) {
                match &p.guard {
                    None => return true,
                    Some(g) => guards.push(g),
                }
            }
        }
        guards
            .into_iter()
            .cloned()
            .reduce(|acc, g| acc.or(&g))
            .is_some_and(|disj| solver.check_validity(&disj) == Validity::Valid)
    }

    /// Returns whether `root` itself (with empty step list) has been directly assigned.
    pub fn has_full_root(&self, root: &AssignRoot, solver: &Z3Solver) -> bool {
        self.is_steps_covered(root, &[], solver)
    }

    /// Returns whether `prefix` (or any ancestor of `prefix`) is completely covered across all
    /// compile-time parameter values (used for undriven-sink checks).
    pub fn is_path_covered(&self, prefix: &AssignPath, solver: &Z3Solver) -> bool {
        self.is_steps_covered(&prefix.root, &prefix.steps, solver)
    }

    /// Z3-aware coverage check: returns `true` iff the recorded paths in `self` provably
    /// cover all instances of `target` (handling symbolic array indices, bit-select ranges,
    /// path guards, and quantified loop variables).
    pub fn covers_path(&self, target: &AssignPath, ctx: &Z3Context, solver: &Z3Solver) -> bool {
        let Some(bucket) = self.by_root.get(&target.root) else {
            return !is_guard_satisfiable(target.guard.as_ref(), solver);
        };

        if target.bound_vars.is_empty() && bucket.covers_unguarded_concrete(&target.steps) {
            return true;
        }

        // Fast check: if target's guard is unsatisfiable (e.g. empty loop `0..0`), it is vacuously covered.
        if !is_guard_satisfiable(target.guard.as_ref(), solver) {
            return true;
        }

        let candidates = &bucket.paths;
        if candidates.is_empty() {
            return false;
        }

        let single_covers = |w: &AssignPath| {
            let Some(cover_cond) = path_covers_expr(w, target, ctx) else {
                return false;
            };
            let rhs = conjoin_opt_guard(w.guard.as_ref(), cover_cond);
            check_with_opt_guard(target.guard.as_ref(), &rhs, solver) == Validity::Valid
        };

        // Fast path 1: quantifier-free single-wrapper coverage (exact or alpha-matched loop vars).
        for w in candidates {
            if w.bound_vars.is_empty() {
                if single_covers(w) {
                    return true;
                }
            } else if w.bound_vars.len() == target.bound_vars.len() {
                let subs: Vec<(&IntExpr, &IntExpr)> = w
                    .bound_vars
                    .iter()
                    .zip(target.bound_vars.iter())
                    .collect();
                let w_alpha = w.substitute(&subs);
                if single_covers(&w_alpha) {
                    return true;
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
                    disjuncts.push(conjoin_opt_guard(w.guard.as_ref(), cover_cond));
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
                    let body = conjoin_opt_guard(w_fresh.guard.as_ref(), cover_cond);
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

fn is_guard_satisfiable(guard: Option<&BoolExpr>, solver: &Z3Solver) -> bool {
    guard.is_none_or(|g| match g.as_bool() {
        Some(true) => true,
        Some(false) => false,
        None => solver.check_validity(&g.not()) != Validity::Valid,
    })
}

fn is_field_tuple_prefix(short: &[AssignStep], long: &[AssignStep]) -> bool {
    short.len() <= long.len()
        && short.iter().zip(long.iter()).all(|(a, b)| match (a, b) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) => f1 == f2,
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => i1 == i2,
            _ => false,
        })
}

fn conjoin_opt_guard(guard: Option<&BoolExpr>, cond: BoolExpr) -> BoolExpr {
    match guard {
        Some(g) => g.and(&cond),
        None => cond,
    }
}

fn check_with_opt_guard(
    guard: Option<&BoolExpr>,
    cond: &BoolExpr,
    solver: &Z3Solver,
) -> Validity {
    match guard {
        Some(g) => solver.check_implies(g, cond),
        None => solver.check_validity(cond),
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
    if let Some(ref wg) = wrapper.guard
        && wg.as_bool() != Some(true)
        && check_with_opt_guard(target.guard.as_ref(), wg, solver) != Validity::Valid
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
                if i1 == i2 {
                    return true;
                }
                if let (Some(v1), Some(v2)) = (i1.as_i64(), i2.as_i64()) {
                    if v1 == v2 {
                        return true;
                    }
                    if target.guard.is_none() {
                        return false;
                    }
                }
                check_with_opt_guard(target.guard.as_ref(), &i1.eq(i2), solver) == Validity::Valid
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => r2.iter().all(|(m2, l2)| {
                let c2 = m2.as_i64().zip(l2.as_i64());
                r1.iter().any(|(m1, l1)| {
                    if let (Some((cm1, cl1)), Some((cm2, cl2))) = (m1.as_i64().zip(l1.as_i64()), c2)
                    {
                        if cm1 >= cm2 && cl1 <= cl2 {
                            return true;
                        }
                        if target.guard.is_none() {
                            return false;
                        }
                    }
                    check_with_opt_guard(
                        target.guard.as_ref(),
                        &m1.ge(m2).and(&l1.le(l2)),
                        solver,
                    ) == Validity::Valid
                })
            }),
            _ => false,
        })
}

fn combine_guards(a: Option<&BoolExpr>, b: Option<&BoolExpr>) -> Option<BoolExpr> {
    let a = a.filter(|g| g.as_bool() != Some(true));
    let b = b.filter(|g| g.as_bool() != Some(true));
    match (a, b) {
        (None, None) => None,
        (Some(g), None) | (None, Some(g)) => Some(g.clone()),
        (Some(ga), Some(gb)) => Some(ga.and(gb)),
    }
}

fn const_bit_ranges(r: &[(IntExpr, IntExpr)]) -> Option<Vec<(i64, i64)>> {
    let mut out = Vec::with_capacity(r.len());
    for (m, l) in r {
        out.push((m.as_i64()?, l.as_i64()?));
    }
    Some(out)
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
                if i1 == i2 {
                    continue;
                }
                if let (Some(v1), Some(v2)) = (i1.as_i64(), i2.as_i64()) {
                    if v1 != v2 {
                        return Validity::Valid;
                    }
                    continue;
                }
                let cond = i1.neq(i2);
                match check_with_opt_guard(combined_guard.as_ref(), &cond, solver) {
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
                if let (Some(c1), Some(c2)) = (const_bit_ranges(r1), const_bit_ranges(r2)) {
                    let disjoint = c1
                        .iter()
                        .all(|&(m1, l1)| c2.iter().all(|&(m2, l2)| m1 < l2 || m2 < l1));
                    if disjoint {
                        return Validity::Valid;
                    }
                    if c1 == c2 {
                        // Identical virtual bit coordinates: deeper chained bit-selects can still
                        // prove disjointness.
                        continue;
                    }
                    break;
                }
                let Some(cond) = bit_ranges_disjoint_expr(r1, r2) else {
                    return Validity::Valid;
                };
                match check_with_opt_guard(combined_guard.as_ref(), &cond, solver) {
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
        match check_with_opt_guard(combined_guard.as_ref(), &combined, solver) {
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
    let mut acc = Validity::Valid;
    for ((m1, l1), (m2, l2)) in r1.iter().zip(r2.iter()) {
        if m1 == m2 && l1 == l2 {
            continue;
        }
        if let (Some(cm1), Some(cl1), Some(cm2), Some(cl2)) =
            (m1.as_i64(), l1.as_i64(), m2.as_i64(), l2.as_i64())
        {
            if cm1 == cm2 && cl1 == cl2 {
                continue;
            }
            return Validity::Invalid;
        }
        match check_with_opt_guard(guard, &m1.eq(m2).and(&l1.eq(l2)), solver) {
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
                if i1 == i2 {
                    Validity::Valid
                } else if let (Some(v1), Some(v2)) = (i1.as_i64(), i2.as_i64()) {
                    if v1 == v2 {
                        Validity::Valid
                    } else {
                        Validity::Invalid
                    }
                } else {
                    solver.check_validity(&i1.eq(i2))
                }
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                if r1.len() != r2.len() {
                    Validity::Invalid
                } else {
                    let mut r_acc = Validity::Valid;
                    for ((m1, l1), (m2, l2)) in r1.iter().zip(r2.iter()) {
                        if m1 == m2 && l1 == l2 {
                            continue;
                        }
                        if let (Some(cm1), Some(cl1), Some(cm2), Some(cl2)) =
                            (m1.as_i64(), l1.as_i64(), m2.as_i64(), l2.as_i64())
                        {
                            if cm1 == cm2 && cl1 == cl2 {
                                continue;
                            }
                            r_acc = Validity::Invalid;
                            break;
                        }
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
    for (m1, l1) in r1 {
        for (m2, l2) in r2 {
            let cond = m1.lt(l2).or(&m2.lt(l1));
            if check_with_opt_guard(guard, &cond, solver) == Validity::Invalid {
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
    let mut disjuncts: Vec<BoolExpr> = Vec::new();
    for (s1, s2) in a.steps.iter().zip(b.steps.iter()) {
        match (s1, s2) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) if f1 == f2 => {}
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) if i1 == i2 => {}
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                let cond = i1.neq(i2);
                if check_with_opt_guard(combined_guard.as_ref(), &cond, solver)
                    == Validity::Invalid
                {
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
