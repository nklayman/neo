use std::collections::HashMap;

use neo_z3::{BoolExpr, IntExpr, Validity, Z3Solver};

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
    /// existing assignment in `self`, if the overlap involved symbolic indices or bit ranges.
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

    /// Checks whether `self` contains an equivalent assignment path to `target`.
    pub fn contains_exact(&self, target: &AssignPath, solver: &Z3Solver) -> bool {
        self.paths_for_root(&target.root)
            .iter()
            .any(|p| paths_equal(p, target, solver) == Validity::Valid)
    }

    /// Checks whether two branch assignment sets assign the exact same set of targets.
    pub fn same_target_set(&self, other: &Self, solver: &Z3Solver) -> bool {
        if self.by_root.len() != other.by_root.len() {
            return false;
        }
        for p in &self.assigned {
            if !other.contains_exact(p, solver) {
                return false;
            }
        }
        for p in &other.assigned {
            if !self.contains_exact(p, solver) {
                return false;
            }
        }
        true
    }

    /// Returns whether any assignment targets `root` directly or via sub-paths.
    pub fn has_any_for_root(&self, root: &AssignRoot) -> bool {
        self.by_root.get(root).is_some_and(|v| !v.is_empty())
    }

    /// Returns whether any assignment targets `prefix` directly or a sub-path under `prefix`.
    pub fn has_any_with_prefix(&self, prefix: &AssignPath) -> bool {
        self.paths_for_root(&prefix.root).iter().any(|p| {
            if p.steps.len() < prefix.steps.len() {
                return false;
            }
            prefix
                .steps
                .iter()
                .zip(p.steps.iter())
                .all(|(a, b)| match (a, b) {
                    (AssignStep::Field(f1), AssignStep::Field(f2)) => f1 == f2,
                    (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => i1 == i2,
                    _ => false,
                })
        })
    }

    /// Returns whether `root` itself (with empty step list) has been directly assigned.
    pub fn has_full_root(&self, root: &AssignRoot) -> bool {
        self.paths_for_root(root)
            .iter()
            .any(|p| p.steps.is_empty())
    }

    /// Returns whether `prefix` (or any ancestor of `prefix`) has been assigned.
    pub fn is_path_covered(&self, prefix: &AssignPath) -> bool {
        self.paths_for_root(&prefix.root).iter().any(|p| {
            if p.steps.len() > prefix.steps.len() {
                return false;
            }
            p.steps.iter().zip(prefix.steps.iter()).all(|(a, b)| match (a, b) {
                (AssignStep::Field(f1), AssignStep::Field(f2)) => f1 == f2,
                (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => i1 == i2,
                _ => false,
            })
        })
    }

    /// Z3-aware coverage check: returns `true` iff some recorded path in `self` provably
    /// covers all of `target` (including symbolic array indices and bit-select ranges).
    pub fn covers_path(&self, target: &AssignPath, solver: &Z3Solver) -> bool {
        self.paths_for_root(&target.root)
            .iter()
            .any(|w| path_covers(w, target, solver))
    }
}

/// Z3-aware path containment check: returns `true` iff `wrapper` provably covers all of `target`.
pub fn path_covers(wrapper: &AssignPath, target: &AssignPath, solver: &Z3Solver) -> bool {
    if wrapper.root != target.root || wrapper.steps.len() > target.steps.len() {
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
                solver.check_validity(&i1.eq(i2)) == Validity::Valid
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => r2.iter().all(|(m2, l2)| {
                r1.iter().any(|(m1, l1)| {
                    solver.check_validity(&m1.ge(m2).and(&l1.le(l2))) == Validity::Valid
                })
            }),
            _ => false,
        })
}

/// Checks whether two assignment paths are provably disjoint.
///
/// - `Valid`: definitely disjoint (safe to assign both).
/// - `Invalid`: definitely or possibly overlapping (conflict).
/// - `Unknown`: Z3 could not decide disjointness.
pub fn paths_disjoint(a: &AssignPath, b: &AssignPath, solver: &Z3Solver) -> Validity {
    if a.root != b.root {
        return Validity::Valid;
    }
    let mut saw_unknown = false;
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
                match solver.check_validity(&i1.neq(i2)) {
                    Validity::Valid => return Validity::Valid,
                    Validity::Unknown => {
                        // Do not early-bail: a deeper step like `.a` vs `.b` may still prove disjointness.
                        saw_unknown = true;
                    }
                    Validity::Invalid => {
                        // Could be equal; continue checking deeper steps (e.g., `arr[i].a` vs `arr[i].b`).
                    }
                }
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                match bit_ranges_disjoint(r1, r2, solver) {
                    Validity::Valid => return Validity::Valid,
                    Validity::Unknown => return Validity::Unknown,
                    Validity::Invalid => {
                        // If both bit-selects are identical, they share the same virtual bit
                        // coordinates and deeper chained bit-selects (e.g. `x{7:4, 1:0}{5:4}`
                        // vs `x{7:4, 1:0}{3:0}`) can still prove disjointness.
                        if bit_ranges_equal(r1, r2, solver) != Validity::Valid {
                            return Validity::Invalid;
                        }
                    }
                }
            }
            _ => return Validity::Invalid,
        }
    }
    // One path is a prefix of (or identical to) the other -> overlap (or unknown if an index was undecided).
    if saw_unknown {
        Validity::Unknown
    } else {
        Validity::Invalid
    }
}

fn bit_ranges_equal(
    r1: &[(IntExpr, IntExpr)],
    r2: &[(IntExpr, IntExpr)],
    solver: &Z3Solver,
) -> Validity {
    if r1.len() != r2.len() {
        return Validity::Invalid;
    }
    let mut acc = Validity::Valid;
    for ((m1, l1), (m2, l2)) in r1.iter().zip(r2.iter()) {
        match solver.check_validity(&m1.eq(m2).and(&l1.eq(l2))) {
            Validity::Valid => {}
            Validity::Invalid => return Validity::Invalid,
            Validity::Unknown => acc = Validity::Unknown,
        }
    }
    acc
}

/// Checks whether two assignment paths refer to the exact same location.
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

fn bit_ranges_disjoint(
    r1: &[(IntExpr, IntExpr)],
    r2: &[(IntExpr, IntExpr)],
    solver: &Z3Solver,
) -> Validity {
    // Each pair is (msb, lsb) with msb >= lsb. Two ranges [l1, m1] and [l2, m2] are disjoint
    // iff m1 < l2 || m2 < l1.
    let mut acc = Validity::Valid;
    for (m1, l1) in r1 {
        for (m2, l2) in r2 {
            let cond = m1.lt(l2).or(&m2.lt(l1));
            acc = crate::types::combine_validity(acc, solver.check_validity(&cond));
            if acc == Validity::Invalid {
                return Validity::Invalid;
            }
        }
    }
    acc
}

fn bit_ranges_disjoint_failing_cond(
    r1: &[(IntExpr, IntExpr)],
    r2: &[(IntExpr, IntExpr)],
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    for (m1, l1) in r1 {
        for (m2, l2) in r2 {
            let cond = m1.lt(l2).or(&m2.lt(l1));
            if solver.check_validity(&cond) == Validity::Invalid {
                return Some(cond);
            }
        }
    }
    None
}

fn paths_disjoint_failing_cond(
    a: &AssignPath,
    b: &AssignPath,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    if a.root != b.root {
        return None;
    }
    let mut disjuncts: Vec<BoolExpr> = Vec::new();
    for (s1, s2) in a.steps.iter().zip(b.steps.iter()) {
        match (s1, s2) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) if f1 == f2 => {}
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) if i1 == i2 => {}
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                let cond = i1.neq(i2);
                if solver.check_validity(&cond) == Validity::Invalid {
                    disjuncts.push(cond);
                } else {
                    return None;
                }
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                let cond = bit_ranges_disjoint_failing_cond(r1, r2, solver)?;
                disjuncts.push(cond);
                if bit_ranges_equal(r1, r2, solver) != Validity::Valid {
                    break;
                }
            }
            _ => return None,
        }
    }
    disjuncts.into_iter().reduce(|acc, c| acc.or(&c))
}
