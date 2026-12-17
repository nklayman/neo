use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};

use neo_z3::{BoolExpr, IntExpr, Validity, Z3Context, Z3Solver};

/// Relationship between a derived clock and the root clock of its family (§4.2).
#[derive(Debug, Clone)]
pub enum ClockRelation {
    /// Derived via `.divide(k [, phase: p])`, ticking on root cycles `n mod divisor == phase`.
    Aligned { divisor: IntExpr, phase: IntExpr },
    /// Derived via `.gate(en)` (or dividing a gated clock), ticking on an unknown subset of
    /// root cycles.
    Gated,
}

/// Family membership metadata for a derived clock.
#[derive(Debug, Clone)]
pub struct ClockFamilyInfo {
    pub root: ClockDomain,
    pub relation: ClockRelation,
}

/// Clock domain associated with a signal's timing, or a compile-time `Clock` value.
///
/// A clock is either a *root* (a `clk: Clock` parameter or the clock of a `t: Timing`
/// parameter) or a derived clock (`c.divide(k, phase: p)`, `c.gate(en)`) belonging to a root's
/// family. Two clocks are the same domain iff they have the same `id`. Parameters whose clocks a
/// `where` clause proves equal are canonicalized when the module is bound, and repeated
/// `.divide(...)` / `.gate(...)` with identical parameters reuse one id, so `id` equality is
/// provable equality.
#[derive(Debug, Clone)]
pub enum ClockDomain {
    Clock {
        /// Identity of the clock within the current check.
        id: u32,
        /// Display name (`clk`, `t.clock`).
        name: String,
        /// Z3 identity used when clocks are compared in `where` clauses (`ta.clock == tb.clock`).
        expr: IntExpr,
        /// Parameter of the enclosing module that provides this clock (`clk` or `t`).
        param: Option<String>,
        /// Whether the clock carries a reset (`c.hasReset`): concrete for `@top` clocks,
        /// symbolic for clock parameters of other modules.
        has_reset: BoolExpr,
        /// For a derived clock (`c.divide(...)`, `c.gate(en)`), its family root and relation.
        /// `None` for a root clock (which has aligned schedule `(divisor = 1, phase = 0)`).
        family: Option<Box<ClockFamilyInfo>>,
        /// `None` for a clock's own reset; `Some(sync_id)` when a reset was attached via
        /// `c.withResetFrom(other)`.
        reset_source: Option<u32>,
    },
    /// Error-recovery wildcard used after a clock-domain error has been reported, so the same
    /// crossing isn't reported again downstream. Never produced by user code.
    Any,
}

impl PartialEq for ClockDomain {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Clock { id: a, .. }, Self::Clock { id: b, .. }) => a == b,
            (Self::Any, Self::Any) => true,
            _ => false,
        }
    }
}

impl Eq for ClockDomain {}

impl Hash for ClockDomain {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        if let Self::Clock { id, .. } = self {
            id.hash(state);
        }
    }
}

impl ClockDomain {
    /// Returns `true` if two clock domains are compatible (`Any` matches any domain; otherwise identical).
    pub fn compatible(a: &Self, b: &Self) -> bool {
        match (a, b) {
            (Self::Any, _) | (_, Self::Any) => true,
            (Self::Clock { id: id1, .. }, Self::Clock { id: id2, .. }) => id1 == id2,
        }
    }

    /// Returns `true` if two clocks share both their physical clock domain and their reset
    /// identity (`Any` matches any domain). Used for `Clock == Clock` / `Clock != Clock`
    /// compile-time equality checks so `c.withResetFrom(other) == c` is not proven true.
    pub fn same_clock_and_reset(a: &Self, b: &Self) -> bool {
        match (a, b) {
            (Self::Any, _) | (_, Self::Any) => true,
            (
                Self::Clock {
                    id: id1,
                    reset_source: rs1,
                    ..
                },
                Self::Clock {
                    id: id2,
                    reset_source: rs2,
                    ..
                },
            ) => id1 == id2 && rs1 == rs2,
        }
    }

    /// The root clock of this clock's family (itself for a root clock).
    pub fn family_root(&self) -> &Self {
        match self {
            Self::Clock {
                family: Some(info), ..
            } => &info.root,
            _ => self,
        }
    }

    /// Returns `true` if this clock is gated (directly via `.gate(en)` or divided from a gated
    /// clock), so its edges are an unknown subset of its root's edges.
    pub fn is_gated(&self) -> bool {
        matches!(
            self,
            Self::Clock {
                family: Some(info),
                ..
            } if matches!(info.relation, ClockRelation::Gated)
        )
    }

    /// Returns `(divisor, phase)` in root clock cycles if this clock is aligned in its family
    /// (`(1, 0)` for a root clock), or `None` if gated or `Any`.
    pub fn aligned_schedule(&self, ctx: &Z3Context) -> Option<(IntExpr, IntExpr)> {
        match self {
            Self::Clock { family: None, .. } => Some((ctx.int_val(1), ctx.int_val(0))),
            Self::Clock {
                family: Some(info), ..
            } => match &info.relation {
                ClockRelation::Aligned { divisor, phase } => Some((divisor.clone(), phase.clone())),
                ClockRelation::Gated => None,
            },
            Self::Any => None,
        }
    }

    /// Number of root clock cycles per single edge of this clock (`divisor` if aligned, else `1`).
    pub fn step_in_root_cycles(&self, ctx: &Z3Context) -> IntExpr {
        match self {
            Self::Clock {
                family: Some(info), ..
            } => match &info.relation {
                ClockRelation::Aligned { divisor, .. } => divisor.clone(),
                ClockRelation::Gated => ctx.int_val(1),
            },
            _ => ctx.int_val(1),
        }
    }

    /// Returns `true` if `a` and `b` are different clocks of the same family (aligned or gated).
    /// `Dynamic` values cross freely between them.
    pub fn same_family(a: &Self, b: &Self) -> bool {
        match (a.family_root(), b.family_root()) {
            (Self::Clock { id: ra, .. }, Self::Clock { id: rb, .. }) => {
                ra == rb && !Self::compatible(a, b)
            }
            _ => false,
        }
    }

    /// Returns `true` if `a` and `b` are different **aligned** clocks in the same family
    /// (neither is gated). Single-cycle values can cross between them when Z3 proves alignment.
    pub fn same_aligned_family(a: &Self, b: &Self) -> bool {
        Self::same_family(a, b) && !a.is_gated() && !b.is_gated()
    }

    /// Returns `true` if `a` and `b` share the same aligned family (including same clock).
    pub fn in_same_aligned_family(a: &Self, b: &Self) -> bool {
        Self::compatible(a, b) || Self::same_aligned_family(a, b)
    }

    /// Returns `true` if a value on clock `value` may be read in logic clocked by `clock`:
    /// the same clock, or another clock of its family. Timing rules then restrict where a
    /// value read across a gated or divided clock may go.
    pub fn readable_in(clock: &Self, value: &Self) -> bool {
        Self::compatible(clock, value) || Self::same_family(clock, value)
    }

    /// Merges two compatible clock domains, preferring a concrete domain over `Any`.
    /// When both clocks share a physical domain `id` but carry different `reset_source`s,
    /// the attached reset is dropped conservatively. Returns `None` if incompatible.
    pub fn merge(a: &Self, b: &Self) -> Option<Self> {
        match (a, b) {
            (Self::Any, other) | (other, Self::Any) => Some(other.clone()),
            (
                Self::Clock {
                    id: id1,
                    name,
                    expr,
                    param,
                    has_reset: ha,
                    family,
                    reset_source: rs1,
                },
                Self::Clock {
                    id: id2,
                    reset_source: rs2,
                    ..
                },
            ) if id1 == id2 => {
                if rs1 == rs2 || rs1.is_none() {
                    Some(a.clone())
                } else if rs2.is_none() {
                    Some(b.clone())
                } else {
                    Some(Self::Clock {
                        id: *id1,
                        name: name.clone(),
                        expr: expr.clone(),
                        param: param.clone(),
                        has_reset: ha.and(&ha.not()).simplify(),
                        family: family.clone(),
                        reset_source: None,
                    })
                }
            }
            _ => None,
        }
    }

    /// Display name of the clock (`clk`, `t.clock`).
    pub fn name(&self) -> &str {
        match self {
            Self::Clock { name, .. } => name,
            Self::Any => "<unknown clock>",
        }
    }

    /// Human-readable clock-domain phrase for diagnostics (``clock domain `fast` ``).
    pub fn describe_domain(&self) -> String {
        match self {
            Self::Clock { name, .. } => format!("clock domain `{name}`"),
            Self::Any => "an unknown clock domain".to_string(),
        }
    }

    /// Human-readable clock name phrase for diagnostics (`` `fast` ``).
    pub fn describe_clock(&self) -> String {
        match self {
            Self::Clock { name, .. } => format!("`{name}`"),
            Self::Any => "an unknown clock".to_string(),
        }
    }
}

impl fmt::Display for ClockDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Symbolic cycle-accurate timing value in Neo's timing lattice.
///
/// Lattice order: `Constant <= SingleCycle(trigger, offset, clock) <= Dynamic(clock)`.
/// `Invalid` is an error-recovery poison value compatible with all timings.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TimingVal {
    Constant,
    Dynamic {
        clock: ClockDomain,
    },
    SingleCycle {
        trigger: u32,
        offset: IntExpr,
        clock: ClockDomain,
    },
    Invalid,
}

/// Result of joining two timings in the lattice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimingJoin {
    Joined(TimingVal),
    ClockMismatch { lhs: ClockDomain, rhs: ClockDomain },
    Mismatch,
    Unknown,
}

/// Result of checking whether a target timing can be assigned from a source timing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimingAssign {
    Ok,
    ClockMismatch {
        target: ClockDomain,
        source: ClockDomain,
    },
    TimingMismatch,
    Unknown,
}

impl TimingVal {
    /// Returns the clock domain of this timing, or `None` for `Constant`/`Invalid`.
    pub fn clock_domain(&self) -> Option<&ClockDomain> {
        match self {
            Self::Constant | Self::Invalid => None,
            Self::Dynamic { clock } | Self::SingleCycle { clock, .. } => Some(clock),
        }
    }

    /// Returns a copy of this timing with its clock domain replaced (no-op for `Constant`/`Invalid`).
    pub fn with_clock(&self, clock: ClockDomain) -> Self {
        match self {
            Self::Constant => Self::Constant,
            Self::Invalid => Self::Invalid,
            Self::Dynamic { .. } => Self::Dynamic { clock },
            Self::SingleCycle {
                trigger, offset, ..
            } => Self::SingleCycle {
                trigger: *trigger,
                offset: offset.clone(),
                clock,
            },
        }
    }

    /// Formats this timing along with its clock domain for diagnostics and hover display.
    pub fn display_with_clock(&self) -> String {
        self.to_string()
    }

    /// Formats this timing using human-readable trigger names where available
    /// (falling back to `t#<id>` for unnamed triggers).
    pub fn format_with_names(&self, trigger_names: &HashMap<u32, String>) -> String {
        match self {
            Self::Constant => "const".to_string(),
            Self::Dynamic { clock } => format!("Dynamic({clock})"),
            Self::SingleCycle {
                trigger,
                offset,
                clock,
            } => {
                let base = trigger_names
                    .get(trigger)
                    .cloned()
                    .unwrap_or_else(|| format!("t#{trigger}"));
                let cycle = format_cycle_for_clock(&base, offset, clock);
                // A timing parameter's own clock is implied by its name (`t + 1` is on `t.clock`).
                match clock {
                    ClockDomain::Clock { name, .. } if *name != format!("{base}.clock") => {
                        format!("{cycle} @{name}")
                    }
                    _ => cycle,
                }
            }
            Self::Invalid => "<invalid timing>".to_string(),
        }
    }

    /// Checks symbolic equality between two timings.
    pub fn eq_with_solver(&self, other: &Self, solver: &Z3Solver) -> Validity {
        match (self, other) {
            (Self::Invalid, _) | (_, Self::Invalid) => Validity::Valid,
            (Self::Constant, Self::Constant) => Validity::Valid,
            (Self::Dynamic { clock: c1 }, Self::Dynamic { clock: c2 }) => {
                if ClockDomain::compatible(c1, c2) {
                    Validity::Valid
                } else {
                    Validity::Invalid
                }
            }
            (
                Self::SingleCycle {
                    trigger: t1,
                    offset: o1,
                    clock: c1,
                },
                Self::SingleCycle {
                    trigger: t2,
                    offset: o2,
                    clock: c2,
                },
            ) => {
                if t1 == t2 && ClockDomain::in_same_aligned_family(c1, c2) {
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
    /// - `Constant` is accepted by any timing in any clock domain.
    /// - `Constant` target accepts only `Constant`.
    /// - Non-constant signals must have compatible clock domains (else [`TimingAssign::ClockMismatch`]),
    ///   except that a `Dynamic` target accepts a value from another clock of its family.
    /// - `Dynamic` accepts any timing in a compatible clock domain.
    /// - `SingleCycle(t1, o1, c1)` accepts `Constant`, or `SingleCycle(t2, o2, c2)` when `t1 == t2`,
    ///   `c1` and `c2` are compatible, and Z3 proves `o1 == o2`. `SingleCycle <- Dynamic` is forbidden.
    pub fn can_assign_from(&self, source: &Self, solver: &Z3Solver) -> TimingAssign {
        match (self, source) {
            (Self::Invalid, _) | (_, Self::Invalid) => TimingAssign::Ok,
            (Self::Constant, Self::Constant) => TimingAssign::Ok,
            (Self::Constant, _) => TimingAssign::TimingMismatch,
            (_, Self::Constant) => TimingAssign::Ok,
            (target, src) => {
                if let (Some(tc), Some(sc)) = (target.clock_domain(), src.clock_domain()) {
                    let family_crossing_ok = match (target, src) {
                        (Self::Dynamic { .. }, _) => ClockDomain::same_family(tc, sc),
                        (Self::SingleCycle { .. }, Self::SingleCycle { .. }) => {
                            ClockDomain::same_aligned_family(tc, sc)
                        }
                        _ => false,
                    };
                    if !ClockDomain::compatible(tc, sc) && !family_crossing_ok {
                        return TimingAssign::ClockMismatch {
                            target: tc.clone(),
                            source: sc.clone(),
                        };
                    }
                }
                match (target, src) {
                    (Self::Dynamic { .. }, _) => TimingAssign::Ok,
                    (
                        Self::SingleCycle {
                            trigger: t1,
                            offset: o1,
                            clock: c1,
                        },
                        Self::SingleCycle {
                            trigger: t2,
                            offset: o2,
                            clock: c2,
                        },
                    ) => {
                        if !ClockDomain::in_same_aligned_family(c1, c2) {
                            return TimingAssign::ClockMismatch {
                                target: c1.clone(),
                                source: c2.clone(),
                            };
                        }
                        if t1 == t2 {
                            match solver.check_validity(&o1.eq(o2)) {
                                Validity::Valid => TimingAssign::Ok,
                                Validity::Invalid => TimingAssign::TimingMismatch,
                                Validity::Unknown => TimingAssign::Unknown,
                            }
                        } else {
                            TimingAssign::TimingMismatch
                        }
                    }
                    (Self::SingleCycle { .. }, Self::Dynamic { .. }) => {
                        TimingAssign::TimingMismatch
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Computes the least upper bound (LUB) of two timings in the lattice.
    ///
    /// - `Constant` is bottom (`Constant <= SingleCycle <= Dynamic`) and crosses all clock domains.
    /// - Non-constant timings from incompatible clock domains return [`TimingJoin::ClockMismatch`],
    ///   except that timings on different clocks of one family join to `Dynamic` on its root.
    /// - `Dynamic` is top within a compatible clock domain.
    /// - Two `SingleCycle` timings join iff they share compatible clocks, the same trigger,
    ///   and Z3 proves their offsets equal.
    pub fn join(a: &Self, b: &Self, solver: &Z3Solver) -> TimingJoin {
        match (a, b) {
            (Self::Invalid, _) | (_, Self::Invalid) => TimingJoin::Joined(Self::Invalid),
            (Self::Constant, other) | (other, Self::Constant) => TimingJoin::Joined(other.clone()),
            _ => {
                let (Some(ca), Some(cb)) = (a.clock_domain(), b.clock_domain()) else {
                    unreachable!()
                };
                if ClockDomain::same_family(ca, cb) {
                    if let (
                        Self::SingleCycle {
                            trigger: t1,
                            offset: o1,
                            ..
                        },
                        Self::SingleCycle {
                            trigger: t2,
                            offset: o2,
                            ..
                        },
                    ) = (a, b)
                        && ClockDomain::same_aligned_family(ca, cb)
                    {
                        if t1 != t2 {
                            return TimingJoin::Mismatch;
                        }
                        return match solver.check_validity(&o1.eq(o2)) {
                            Validity::Valid => {
                                let root = ClockDomain::merge(ca.family_root(), cb.family_root())
                                    .unwrap_or_else(|| ca.family_root().clone());
                                TimingJoin::Joined(Self::SingleCycle {
                                    trigger: *t1,
                                    offset: o1.clone(),
                                    clock: root,
                                })
                            }
                            Validity::Invalid => TimingJoin::Mismatch,
                            Validity::Unknown => TimingJoin::Unknown,
                        };
                    }
                    // Values on gated clocks (or mixed with Dynamic) change on unknown edges of
                    // the family's root, giving a `Dynamic` root-clock value.
                    let root = ClockDomain::merge(ca.family_root(), cb.family_root())
                        .unwrap_or_else(|| ca.family_root().clone());
                    return TimingJoin::Joined(Self::Dynamic { clock: root });
                }
                let Some(merged_clock) = ClockDomain::merge(ca, cb) else {
                    return TimingJoin::ClockMismatch {
                        lhs: ca.clone(),
                        rhs: cb.clone(),
                    };
                };
                match (a, b) {
                    (Self::Dynamic { .. }, _) | (_, Self::Dynamic { .. }) => {
                        TimingJoin::Joined(Self::Dynamic {
                            clock: merged_clock,
                        })
                    }
                    (
                        Self::SingleCycle {
                            trigger: t1,
                            offset: o1,
                            ..
                        },
                        Self::SingleCycle {
                            trigger: t2,
                            offset: o2,
                            ..
                        },
                    ) => {
                        if t1 != t2 {
                            return TimingJoin::Mismatch;
                        }
                        match solver.check_validity(&o1.eq(o2)) {
                            Validity::Valid => TimingJoin::Joined(Self::SingleCycle {
                                trigger: *t1,
                                offset: o1.clone(),
                                clock: merged_clock,
                            }),
                            Validity::Invalid => TimingJoin::Mismatch,
                            Validity::Unknown => TimingJoin::Unknown,
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Returns the symbolic cycle-offset equality condition `o1 == o2` when both timings are
    /// `SingleCycle` sharing the same trigger (used to extract counterexamples on mismatch).
    pub fn failing_offset_cond(&self, other: &Self) -> Option<BoolExpr> {
        match (self, other) {
            (
                Self::SingleCycle {
                    trigger: t1,
                    offset: o1,
                    ..
                },
                Self::SingleCycle {
                    trigger: t2,
                    offset: o2,
                    ..
                },
            ) if t1 == t2 => Some(o1.eq(o2)),
            _ => None,
        }
    }

    /// Advances timing by `n` cycles of its clock (`n * clock.step_in_root_cycles` root cycles
    /// for `SingleCycle`).
    pub fn add_cycles(&self, n: &IntExpr, ctx: &Z3Context) -> Self {
        match self {
            Self::Constant => Self::Constant,
            Self::Dynamic { clock } => Self::Dynamic {
                clock: clock.clone(),
            },
            Self::Invalid => Self::Invalid,
            Self::SingleCycle {
                trigger,
                offset,
                clock,
            } => {
                let step = clock.step_in_root_cycles(ctx);
                let delta = if step.as_i64() == Some(1) {
                    n.clone()
                } else {
                    n.mul(&step).simplify()
                };
                Self::SingleCycle {
                    trigger: *trigger,
                    offset: offset.add(&delta).simplify(),
                    clock: clock.clone(),
                }
            }
        }
    }
}

fn format_timing_offset_i64(base: &str, n: i64) -> String {
    if n == 0 {
        base.to_string()
    } else if n < 0 {
        format!("{base} - {}", n.unsigned_abs())
    } else {
        format!("{base} + {n}")
    }
}

/// Formats a cycle offset relative to `clock`, dividing concrete multiples of `clock`'s
/// divisor so derived-clock steps render in `clock` cycles rather than root cycles.
pub(crate) fn format_cycle_for_clock(base: &str, offset: &IntExpr, clock: &ClockDomain) -> String {
    match clock {
        ClockDomain::Clock {
            family: Some(info), ..
        } => match &info.relation {
            ClockRelation::Aligned { divisor, .. } => {
                if let (Some(k), Some(o)) = (divisor.as_i64(), offset.as_i64())
                    && k > 1
                    && o % k == 0
                {
                    format_timing_offset_i64(base, o / k)
                } else {
                    format_timing_offset(base, offset)
                }
            }
            ClockRelation::Gated => format_timing_offset(base, offset),
        },
        _ => format_timing_offset(base, offset),
    }
}

/// Formats a trigger base name combined with a symbolic cycle offset,
/// omitting `+ 0` and rendering negative offsets using `-`.
pub fn format_timing_offset(base: &str, offset: &IntExpr) -> String {
    if let Some(n) = offset.as_i64() {
        return format_timing_offset_i64(base, n);
    }
    let rendered = offset.to_string();
    if let Some(rest) = rendered.strip_prefix('-') {
        format!("{base} - {rest}")
    } else {
        format!("{base} + {rendered}")
    }
}

impl fmt::Display for TimingVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Constant => write!(f, "const"),
            Self::Dynamic { clock } => write!(f, "Dynamic({clock})"),
            Self::SingleCycle {
                trigger,
                offset,
                clock,
            } => {
                let cycle = format_timing_offset(&format!("t#{trigger}"), offset);
                write!(f, "{cycle} @{clock}")
            }
            Self::Invalid => write!(f, "<invalid timing>"),
        }
    }
}
