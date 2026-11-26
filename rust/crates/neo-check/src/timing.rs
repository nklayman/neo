use std::fmt;

use neo_z3::{IntExpr, Validity, Z3Solver};

/// Symbolic cycle-accurate timing value in Neo's timing lattice.
///
/// Lattice order: `Constant <= SingleCycle(trigger, offset) <= Dynamic`.
/// `Invalid` is an error-recovery poison value compatible with all timings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimingVal {
    Constant,
    Dynamic,
    SingleCycle { trigger: u32, offset: IntExpr },
    Invalid,
}

/// Result of joining two timings in the lattice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimingJoin {
    Joined(TimingVal),
    Mismatch,
    Unknown,
}

impl TimingVal {
    /// Checks symbolic equality between two timings.
    pub fn eq_with_solver(&self, other: &Self, solver: &Z3Solver) -> Validity {
        match (self, other) {
            (Self::Invalid, _) | (_, Self::Invalid) => Validity::Valid,
            (Self::Constant, Self::Constant) => Validity::Valid,
            (Self::Dynamic, Self::Dynamic) => Validity::Valid,
            (
                Self::SingleCycle {
                    trigger: t1,
                    offset: o1,
                },
                Self::SingleCycle {
                    trigger: t2,
                    offset: o2,
                },
            ) => {
                if t1 == t2 {
                    solver.check_validity(&o1.eq(o2))
                } else {
                    Validity::Invalid
                }
            }
            _ => Validity::Invalid,
        }
    }

    /// Checks whether a signal with `target` (`self`) timing can be assigned from `source`.
    ///
    /// Rules:
    /// - `Invalid` accepts and is accepted by anything (suppresses cascades).
    /// - `Dynamic` accepts any timing.
    /// - `Constant` accepts only `Constant`.
    /// - `SingleCycle(t1, o1)` accepts `Constant`, or `SingleCycle(t2, o2)` when `t1 == t2`
    ///   and Z3 proves `o1 == o2`. `SingleCycle <- Dynamic` is forbidden.
    pub fn can_assign_from(&self, source: &Self, solver: &Z3Solver) -> Validity {
        match (self, source) {
            (Self::Invalid, _) | (_, Self::Invalid) => Validity::Valid,
            (Self::Dynamic, _) => Validity::Valid,
            (Self::Constant, Self::Constant) => Validity::Valid,
            (Self::Constant, _) => Validity::Invalid,
            (Self::SingleCycle { .. }, Self::Constant) => Validity::Valid,
            (
                Self::SingleCycle {
                    trigger: t1,
                    offset: o1,
                },
                Self::SingleCycle {
                    trigger: t2,
                    offset: o2,
                },
            ) => {
                if t1 == t2 {
                    solver.check_validity(&o1.eq(o2))
                } else {
                    Validity::Invalid
                }
            }
            (Self::SingleCycle { .. }, Self::Dynamic) => Validity::Invalid,
        }
    }

    /// Computes the least upper bound (LUB) of two timings in the lattice.
    ///
    /// - `Constant` is bottom (`Constant <= SingleCycle <= Dynamic`).
    /// - `Dynamic` is top.
    /// - Two `SingleCycle` timings join iff they share the same trigger and Z3 proves
    ///   their offsets equal.
    pub fn join(a: &Self, b: &Self, solver: &Z3Solver) -> TimingJoin {
        match (a, b) {
            (Self::Invalid, _) | (_, Self::Invalid) => TimingJoin::Joined(Self::Invalid),
            (Self::Constant, other) | (other, Self::Constant) => TimingJoin::Joined(other.clone()),
            (Self::Dynamic, _) | (_, Self::Dynamic) => TimingJoin::Joined(Self::Dynamic),
            (
                Self::SingleCycle {
                    trigger: t1,
                    offset: o1,
                },
                Self::SingleCycle {
                    trigger: t2,
                    offset: o2,
                },
            ) => {
                if t1 != t2 {
                    return TimingJoin::Mismatch;
                }
                match solver.check_validity(&o1.eq(o2)) {
                    Validity::Valid => TimingJoin::Joined(Self::SingleCycle {
                        trigger: *t1,
                        offset: o1.clone(),
                    }),
                    Validity::Invalid => TimingJoin::Mismatch,
                    Validity::Unknown => TimingJoin::Unknown,
                }
            }
        }
    }

    /// Advances timing by `n` cycles (`Constant -> Constant`, `Dynamic -> Dynamic`,
    /// `SingleCycle(t, o) -> SingleCycle(t, o + n)`).
    pub fn add_cycles(&self, n: &IntExpr) -> Self {
        match self {
            Self::Constant => Self::Constant,
            Self::Dynamic => Self::Dynamic,
            Self::Invalid => Self::Invalid,
            Self::SingleCycle { trigger, offset } => Self::SingleCycle {
                trigger: *trigger,
                offset: offset.add(n).simplify(),
            },
        }
    }
}

impl fmt::Display for TimingVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Constant => write!(f, "const"),
            Self::Dynamic => write!(f, "(*)"),
            Self::SingleCycle { trigger, offset } => {
                if let Some(0) = offset.as_i64() {
                    write!(f, "t#{trigger}")
                } else {
                    write!(f, "t#{trigger} + {offset}")
                }
            }
            Self::Invalid => write!(f, "<invalid timing>"),
        }
    }
}
