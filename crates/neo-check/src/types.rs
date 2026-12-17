use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;

use neo_diag::{FileId, Span};
use neo_syntax::{Expr, Ident};
use neo_z3::{BoolExpr, IntExpr, Validity, Z3Context, Z3Solver};

use crate::scope::Scope;
use crate::timing::{ClockDomain, TimingVal};

/// Opaque identifier for a top-level declaration in a checked program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeclId(pub u32);

/// Classification of a top-level declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclKind {
    Binding,
    Enum,
    Struct,
    Union,
    Interface,
    Module,
}

/// Entry stored in [`DeclStore`] pointing back into the program's AST.
#[derive(Debug, Clone)]
pub struct DeclEntry {
    pub id: DeclId,
    pub file_id: FileId,
    pub item_index: usize,
    pub kind: DeclKind,
    pub name: String,
    pub is_public: bool,
    pub span: Span,
    pub name_span: Span,
}

/// Registry of all top-level declarations across all files in a program.
#[derive(Debug, Default)]
pub struct DeclStore {
    entries: Vec<DeclEntry>,
}

impl DeclStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, mut entry: DeclEntry) -> DeclId {
        let id = DeclId(self.entries.len() as u32);
        entry.id = id;
        self.entries.push(entry);
        id
    }

    pub fn get(&self, id: DeclId) -> &DeclEntry {
        &self.entries[id.0 as usize]
    }
}

/// Concrete or symbolic argument passed to a parameterized `struct`, `union`, `interface`, or `module`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeArg {
    UInt(IntExpr),
    Bool(BoolExpr),
    LogicType(LogicTy),
    Timing(TimingVal),
    Clock(ClockDomain),
    Invalid,
}

/// Hardware logic type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LogicTy {
    Bits(IntExpr),
    Int(IntExpr),
    Enum(DeclId),
    Struct { decl: DeclId, args: Vec<TypeArg> },
    Union { decl: DeclId, args: Vec<TypeArg> },
    Option(Box<LogicTy>),
    Tuple(Vec<LogicTy>),
    Array { elem: Box<LogicTy>, len: IntExpr },
    Generic(u32),
    Invalid,
}

/// Root identifier of an assignable hardware location.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AssignRoot {
    /// A module port or local `logic` signal identified by its declaration span and unique id.
    Signal { id: u32, name: String },
    /// A port on an instantiated submodule (`sub.port`).
    SubmodulePort {
        inst_id: u32,
        inst_name: String,
        port: String,
    },
    /// A field on an interface instance (`intf.field` or `sub.intf.field`).
    InterfaceField {
        inst_id: u32,
        inst_name: String,
        field: String,
    },
}

/// Single projection step in a hierarchical assignment path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AssignStep {
    Field(String),
    TupleIndex(u32),
    ArrayIndex(IntExpr),
    BitSelect(Vec<(IntExpr, IntExpr)>),
}

/// Hierarchical path identifying a target hardware location for assignability tracking.
#[derive(Debug, Clone)]
pub struct AssignPath {
    pub root: AssignRoot,
    pub steps: Vec<AssignStep>,
    /// Optional compile-time path condition under which this location is accessed
    /// (enclosing `for` loop bounds and symbolic `if` conditions). `None` means unconditional.
    pub guard: Option<BoolExpr>,
    /// Symbolic loop variables bound by enclosing `for` loops for this path.
    pub bound_vars: Vec<IntExpr>,
    /// Optional source span where this target was assigned (used for diagnostics).
    pub span: Option<Span>,
}

impl PartialEq for AssignPath {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.steps == other.steps
            && self.guard == other.guard
            && self.bound_vars == other.bound_vars
    }
}

impl Eq for AssignPath {}

impl std::hash::Hash for AssignPath {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.root.hash(state);
        self.steps.hash(state);
        self.guard.hash(state);
        self.bound_vars.hash(state);
    }
}

impl AssignPath {
    pub fn signal(id: u32, name: impl Into<String>) -> Self {
        Self {
            root: AssignRoot::Signal {
                id,
                name: name.into(),
            },
            steps: Vec::new(),
            guard: None,
            bound_vars: Vec::new(),
            span: None,
        }
    }

    pub fn submodule_port(inst_id: u32, inst_name: impl Into<String>, port: impl Into<String>) -> Self {
        Self {
            root: AssignRoot::SubmodulePort {
                inst_id,
                inst_name: inst_name.into(),
                port: port.into(),
            },
            steps: Vec::new(),
            guard: None,
            bound_vars: Vec::new(),
            span: None,
        }
    }

    pub fn interface_field(
        inst_id: u32,
        inst_name: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self {
            root: AssignRoot::InterfaceField {
                inst_id,
                inst_name: inst_name.into(),
                field: field.into(),
            },
            steps: Vec::new(),
            guard: None,
            bound_vars: Vec::new(),
            span: None,
        }
    }

    pub fn unconditional(root: AssignRoot, steps: Vec<AssignStep>) -> Self {
        Self {
            root,
            steps,
            guard: None,
            bound_vars: Vec::new(),
            span: None,
        }
    }

    pub fn with_span(mut self, span: Span) -> Self {
        self.span = Some(span);
        self
    }

    pub fn push(&self, step: AssignStep) -> Self {
        let mut next = self.clone();
        next.steps.push(step);
        next
    }

    /// Returns a copy of `self` with `extra_guard` conjoined and `extra_bound_vars` attached.
    pub fn with_context(&self, extra_guard: Option<&BoolExpr>, extra_bound_vars: &[IntExpr]) -> Self {
        let mut next = self.clone();
        if let Some(eg) = extra_guard {
            next.guard = Some(match next.guard {
                Some(ref existing) => eg.and(existing),
                None => eg.clone(),
            });
        }
        if !extra_bound_vars.is_empty() {
            let mut merged = Vec::with_capacity(extra_bound_vars.len() + next.bound_vars.len());
            for v in extra_bound_vars {
                if !merged.contains(v) {
                    merged.push(v.clone());
                }
            }
            for v in next.bound_vars {
                if !merged.contains(&v) {
                    merged.push(v);
                }
            }
            next.bound_vars = merged;
        }
        next
    }

    /// Simultaneously substitutes symbolic integer variables in all steps, guard, and bound vars.
    pub fn substitute(&self, subs: &[(&IntExpr, &IntExpr)]) -> Self {
        if subs.is_empty() {
            return self.clone();
        }
        let steps = self
            .steps
            .iter()
            .map(|step| match step {
                AssignStep::Field(f) => AssignStep::Field(f.clone()),
                AssignStep::TupleIndex(i) => AssignStep::TupleIndex(*i),
                AssignStep::ArrayIndex(idx) => AssignStep::ArrayIndex(idx.substitute(subs)),
                AssignStep::BitSelect(ranges) => AssignStep::BitSelect(
                    ranges
                        .iter()
                        .map(|(m, l)| (m.substitute(subs), l.substitute(subs)))
                        .collect(),
                ),
            })
            .collect();
        let guard = self.guard.as_ref().map(|g| g.substitute(subs));
        let bound_vars = self.bound_vars.iter().map(|v| v.substitute(subs)).collect();
        Self {
            root: self.root.clone(),
            steps,
            guard,
            bound_vars,
            span: self.span,
        }
    }

    pub(crate) fn fields(&self) -> Vec<String> {
        self.steps
            .iter()
            .filter_map(|s| match s {
                AssignStep::Field(f) => Some(f.clone()),
                AssignStep::TupleIndex(i) => Some(i.to_string()),
                _ => None,
            })
            .collect()
    }

    pub fn display_name(&self) -> String {
        let mut s = match &self.root {
            AssignRoot::Signal { name, .. } => name.clone(),
            AssignRoot::SubmodulePort {
                inst_name, port, ..
            } => format!("{inst_name}.{port}"),
            AssignRoot::InterfaceField {
                inst_name, field, ..
            } => format!("{inst_name}.{field}"),
        };
        for step in &self.steps {
            match step {
                AssignStep::Field(f) => {
                    s.push('.');
                    s.push_str(f);
                }
                AssignStep::TupleIndex(i) => {
                    s.push('.');
                    s.push_str(&i.to_string());
                }
                AssignStep::ArrayIndex(idx) => {
                    s.push('[');
                    s.push_str(&idx.to_string());
                    s.push(']');
                }
                AssignStep::BitSelect(_) => {
                    s.push_str("{..}");
                }
            }
        }
        s
    }
}

/// Paths to payload-less variants within a constant. Most values have none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagPaths(Option<Rc<HashSet<Vec<String>>>>);

impl TagPaths {
    pub(crate) fn root() -> Self {
        Self(Some(Rc::new(HashSet::from([Vec::new()]))))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    // A raw read of an aggregate also exposes every payload below it.
    pub(crate) fn exposes_payload(&self, fields: &[String]) -> bool {
        self.paths().any(|path| path.starts_with(fields))
    }

    fn insert(&mut self, path: Vec<String>) {
        Rc::make_mut(self.0.get_or_insert_with(Rc::default)).insert(path);
    }

    fn paths(&self) -> impl Iterator<Item = &Vec<String>> {
        self.0.as_deref().into_iter().flatten()
    }

    pub(crate) fn add_field(&mut self, name: &str, tags: &Self) {
        for path in tags.paths() {
            let mut nested = vec![name.to_owned()];
            nested.extend_from_slice(path);
            self.insert(nested);
        }
    }

    pub(crate) fn field(&self, name: &str) -> Self {
        let mut tags = Self::default();
        for path in self.paths() {
            if let Some((first, rest)) = path.split_first()
                && first == name
            {
                tags.insert(rest.to_vec());
            }
        }
        tags
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        for path in other.paths() {
            self.insert(path.clone());
        }
    }
}

/// Runtime hardware value information tracked at compile time.
#[derive(Debug, Clone)]
pub struct LogicValInfo {
    pub ty: LogicTy,
    pub timing: TimingVal,
    /// Present iff this expression refers to an assignable hardware location.
    pub assign_path: Option<AssignPath>,
    /// Symbolic identity path for read-only hardware values (inputs, submodule outputs,
    /// non-assignable interface fields) used for `LogicFn` capture tracking and cycle detection.
    pub read_path: Option<AssignPath>,
    /// True if this value is a local `logic` declared inside a `seq` block (Q9: combinational wire).
    pub is_seq_local: bool,
    /// Bit ranges in source order, retaining direction for chained projections.
    pub(crate) bit_order: Option<Rc<Vec<(IntExpr, IntExpr)>>>,
    /// True when produced by accessing a payload-less union/option variant so `U.A()` is also accepted.
    pub is_zero_payload_variant_ctor: bool,
    /// Paths of payload-less variants in this constant. An explicit reset to
    /// one of these variants initializes its tag but leaves its payload alone.
    pub(crate) tag_only: TagPaths,
    /// Known compile-time bit-pattern value (for enum variants, sized constants, bit-strings, etc.).
    pub const_val: Option<u128>,
    /// For a `match` payload binding: the hardware reads of the matched value. Reading the
    /// binding is a read of the matched payload, guarded by the match on its tag (§6.4).
    pub payload_reads: Option<Rc<Vec<CtrlRead>>>,
}

/// A hardware read tracked for the reset rules (§6.4 of the clocks spec): which root was read,
/// whether it was read through a `match` payload binding, and whether the value read was a
/// union (so a decision on its tag only depends on the tag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtrlRead {
    pub fields: Vec<String>,
    pub root: AssignRoot,
    pub guarded: bool,
    pub is_union: bool,
}

/// How a register is reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegResetDecision {
    /// `= v` (or `Reg(x, reset: v)`).
    Value,
    /// Only the tags are reset at these field paths. Other fields reset fully.
    ExplicitTags(TagPaths),
    /// `noreset`.
    NoReset,
    /// No annotation; the `@reset` variants of the type's unions are reset. `whole` is true when
    /// the register's type itself is such a union, so its whole observable value is reset.
    DefaultTags { whole: bool },
    /// No annotation and no `@reset` variants: the register is not reset.
    None,
}

/// A register declared in the module being checked.
#[derive(Debug, Clone)]
pub struct RegisterInfo {
    pub name: String,
    pub span: Span,
    pub ty: LogicTy,
    pub reset: RegResetDecision,
}

impl LogicValInfo {
    pub fn rvalue(ty: LogicTy, timing: TimingVal) -> Self {
        Self {
            ty,
            timing,
            assign_path: None,
            read_path: None,
            is_seq_local: false,
            bit_order: None,
            is_zero_payload_variant_ctor: false,
            tag_only: TagPaths::default(),
            const_val: None,
            payload_reads: None,
        }
    }

    pub(crate) fn with_tags(mut self, tags: TagPaths) -> Self {
        self.tag_only = tags;
        self
    }

    pub fn rvalue_with_path(ty: LogicTy, timing: TimingVal, path: AssignPath) -> Self {
        Self {
            ty,
            timing,
            assign_path: None,
            read_path: Some(path),
            is_seq_local: false,
            bit_order: None,
            is_zero_payload_variant_ctor: false,
            tag_only: TagPaths::default(),
            const_val: None,
            payload_reads: None,
        }
    }

    pub fn rvalue_const(ty: LogicTy, const_val: u128) -> Self {
        Self {
            ty,
            timing: TimingVal::Constant,
            assign_path: None,
            read_path: None,
            is_seq_local: false,
            bit_order: None,
            is_zero_payload_variant_ctor: false,
            tag_only: TagPaths::default(),
            const_val: Some(const_val),
            payload_reads: None,
        }
    }

    pub fn assignable(ty: LogicTy, timing: TimingVal, path: AssignPath) -> Self {
        Self {
            ty,
            timing,
            assign_path: Some(path),
            read_path: None,
            is_seq_local: false,
            bit_order: None,
            is_zero_payload_variant_ctor: false,
            tag_only: TagPaths::default(),
            const_val: None,
            payload_reads: None,
        }
    }

    pub fn zero_payload_variant(ty: LogicTy) -> Self {
        Self {
            ty,
            timing: TimingVal::Constant,
            assign_path: None,
            read_path: None,
            is_seq_local: false,
            bit_order: None,
            is_zero_payload_variant_ctor: true,
            tag_only: TagPaths::root(),
            const_val: None,
            payload_reads: None,
        }
    }

    /// Returns the symbolic hardware path of this value whether assignable or read-only.
    pub fn effective_path(&self) -> Option<&AssignPath> {
        self.assign_path.as_ref().or(self.read_path.as_ref())
    }
}

/// Built-in methods on `LogicVal` receivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueMethodKind {
    Operation(neo_syntax::operations::Operation),
    CastTo,
    Repeat,
    ZExtend,
    SExtend,
    AsInt,
    Slt,
    Slte,
    Sgt,
    Sgte,
    Select,
    Map,
}

/// Built-in methods on `UInt` receivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UIntMethodKind {
    ToBits,
    ToInt,
}

/// Built-in methods on `Bool` receivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolMethodKind {
    ToBits,
}

/// Built-in functions and bound method receivers.
#[derive(Debug, Clone)]
pub enum BuiltinKind {
    Bits,
    Int,
    Array,
    Option,
    Decoupled,
    Tuple,
    Clog2,
    Timing,
    Dynamic,
    Reg,
    Synchronize,
    UnsafeCross,
    GraySync,
    HandshakeSync,
    AsyncFifo,
    Connect,
    /// `c.divide`: derives a divided aligned clock from `c` (§4.2 of the clocks spec).
    ClockDivide {
        clock: ClockDomain,
    },
    /// `t.on`: views a single-cycle instant on another aligned clock in the same family (§4.3).
    TimingOn {
        timing: TimingVal,
    },
    /// `c.gate`: derives a gated clock from `c` (§4.2 of the clocks spec).
    ClockGate {
        clock: ClockDomain,
    },
    /// `c.withResetFrom`: attaches another clock's reset through a reset synchronizer (§5.3).
    ClockWithResetFrom {
        clock: ClockDomain,
    },
    LogicValMethod {
        receiver: Box<LogicValInfo>,
        method: ValueMethodKind,
    },
    UIntMethod {
        value: IntExpr,
        method: UIntMethodKind,
    },
    BoolMethod {
        value: BoolExpr,
        method: BoolMethodKind,
    },
    UnionVariantCtor {
        union_ty: LogicTy,
        variant_name: String,
        payload_ty: LogicTy,
    },
}

/// Nominal identity of an interface (user-declared or built-in `Decoupled(T)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceKind {
    User(DeclId),
    Decoupled(Box<LogicTy>),
}

/// Instantiated interface field metadata.
#[derive(Debug, Clone)]
pub struct InterfaceFieldInfo {
    pub name: String,
    pub is_output: bool,
    pub ty: LogicTy,
    pub timing: TimingVal,
    pub span: Span,
}

/// An un-instantiated interface type reference (e.g., `Intf(t)` or `Decoupled(Int(8))`).
#[derive(Debug, Clone)]
pub struct InterfaceRefInfo {
    pub kind: InterfaceKind,
    pub args: Vec<TypeArg>,
    pub fields: HashMap<String, InterfaceFieldInfo>,
    pub field_order: Vec<String>,
}

/// An interface port instance on the current module or a submodule.
#[derive(Debug, Clone)]
pub struct InterfaceInstInfo {
    pub kind: InterfaceKind,
    pub args: Vec<TypeArg>,
    pub inst_id: u32,
    pub inst_name: String,
    /// `true` if declared `consumes`, `false` if declared `provides`.
    pub is_consumer: bool,
    /// `true` if accessed through a submodule instance (`sub.intf`), `false` if on current module.
    pub from_submodule: bool,
    pub fields: HashMap<String, InterfaceFieldInfo>,
    pub field_order: Vec<String>,
    pub def_span: Span,
}

impl InterfaceInstInfo {
    /// Effective consumer perspective inside the current module.
    ///
    /// Flipping `is_consumer` for submodule interfaces gives the exact direction from the
    /// current module's point of view, making both `connect(prov.a, cons.a)` and passthrough
    /// `connect(sub.a, a)` have opposite effective directions.
    pub fn effective_is_consumer(&self) -> bool {
        self.is_consumer ^ self.from_submodule
    }

    /// Whether the given interface field is assignable from inside the current module.
    pub fn field_is_assignable(&self, field: &InterfaceFieldInfo) -> bool {
        field.is_output ^ self.effective_is_consumer()
    }
}

/// Instantiated port metadata on a submodule instance.
#[derive(Debug, Clone)]
pub struct PortInfo {
    pub name: String,
    pub is_output: bool,
    pub ty: LogicTy,
    pub timing: TimingVal,
    pub def_span: Span,
}

/// Origin of a module instantiation (a declared module or a built-in CDC module).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleOrigin {
    Decl(DeclId),
    Builtin(&'static str),
}

/// Instantiated submodule (`mod foo = Bar(...)` or built-in CDC module).
#[derive(Debug, Clone)]
pub struct ModuleInstInfo {
    pub origin: ModuleOrigin,
    pub args: Vec<TypeArg>,
    pub inst_id: u32,
    pub inst_name: String,
    pub ports: HashMap<String, PortInfo>,
    pub port_order: Vec<String>,
    pub clock_outputs: HashMap<String, (crate::timing::ClockDomain, neo_diag::Span)>,
    pub clock_output_order: Vec<String>,
    pub interfaces: HashMap<String, InterfaceInstInfo>,
    pub interface_order: Vec<String>,
    /// Output-to-input paths after substituting this instance's parameters.
    pub(crate) comb_feedthroughs: Vec<(String, String)>,
    pub def_span: Span,
}

/// Compile-time lambda `(a, b) => expr`.
#[derive(Debug, Clone)]
pub struct LambdaInfo {
    pub params: Vec<Ident>,
    pub body: Box<Expr>,
    pub captured_scope: Scope,
    pub def_span: Span,
}

/// Parameter metadata for a hardware logic function `#(...)`.
#[derive(Debug, Clone)]
pub struct LogicFnParam {
    pub name: String,
    pub is_output: bool,
    pub ty: LogicTy,
    pub timing: TimingVal,
    pub span: Span,
    /// Signal id of this parameter or result inside the function body.
    pub sid: u32,
}

/// Recorded external assignment inside a `LogicFn` body, deferred to call sites so the
/// caller's `comb` vs `seq` (+1 cycle & clock domain) semantics are enforced accurately.
#[derive(Debug, Clone)]
pub struct ExternalAssignTiming {
    pub path: AssignPath,
    pub target_timing: TimingVal,
    pub target_is_seq_local: bool,
    pub source_timing: TimingVal,
    pub span: Span,
}

/// Recorded external hardware read inside a `LogicFn` body, replayed at call sites for
/// CDC clock-domain checks, `comb` read-before-write tracking, and cycle detection.
#[derive(Debug, Clone)]
pub struct ExternalReadInfo {
    pub path: AssignPath,
    pub is_assignable: bool,
    pub timing: TimingVal,
    pub span: Span,
}

/// Active capture state while checking the body of a `LogicFn`.
#[derive(Debug, Clone)]
pub struct LogicFnCaptureState {
    pub min_local_sid: u32,
    pub assigns: Vec<ExternalAssignTiming>,
    pub reads: Vec<ExternalReadInfo>,
}

/// Checked hardware logic function `#[caps](inputs) [-> output] => body`.
#[derive(Debug, Clone)]
pub struct LogicFnInfo {
    pub inputs: Vec<LogicFnParam>,
    pub output: Option<LogicFnParam>,
    pub external_assigns: Vec<AssignPath>,
    pub external_assign_timings: Vec<ExternalAssignTiming>,
    pub external_reads: Vec<ExternalReadInfo>,
    pub def_span: Span,
}

/// Compile-time integer range (`start..end` or `start..=end`).
#[derive(Debug, Clone)]
pub struct RangeInfo {
    pub start: IntExpr,
    pub end: IntExpr,
    pub inclusive: bool,
}

/// Compile-time value in Neo's two-level type system.
#[derive(Debug, Clone)]
pub enum MetaVal {
    UInt(IntExpr),
    Bool(BoolExpr),
    Range(RangeInfo),
    LogicType(LogicTy),
    Timing(TimingVal),
    /// A compile-time clock (`clk: Clock` parameter, `t.clock`).
    Clock(ClockDomain),
    LogicVal(LogicValInfo),
    BuiltinFn(BuiltinKind),
    DeclRef(DeclId),
    Lambda(LambdaInfo),
    ModuleInst(ModuleInstInfo),
    InterfaceRef(InterfaceRefInfo),
    InterfaceInst(InterfaceInstInfo),
    LogicFn(LogicFnInfo),
    Void,
    Invalid,
}

impl MetaVal {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::UInt(_) => "UInt",
            Self::Bool(_) => "Bool",
            Self::Range(_) => "Range",
            Self::LogicType(_) => "LogicType",
            Self::Timing(_) => "Timing",
            Self::Clock(_) => "Clock",
            Self::LogicVal(_) => "LogicVal",
            Self::BuiltinFn(_) => "Function",
            Self::DeclRef(_) => "Declaration",
            Self::Lambda(_) => "Lambda",
            Self::ModuleInst(_) => "ModuleInstance",
            Self::InterfaceRef(_) => "Interface",
            Self::InterfaceInst(_) => "InterfaceInstance",
            Self::LogicFn(_) => "LogicFunction",
            Self::Void => "Void",
            Self::Invalid => "<invalid>",
        }
    }
}

/// Combines two [`Validity`] results with logical AND (`Invalid` dominates `Unknown`).
pub fn combine_validity(a: Validity, b: Validity) -> Validity {
    match (a, b) {
        (Validity::Invalid, _) | (_, Validity::Invalid) => Validity::Invalid,
        (Validity::Unknown, _) | (_, Validity::Unknown) => Validity::Unknown,
        (Validity::Valid, Validity::Valid) => Validity::Valid,
    }
}

/// Symbolic equality of two [`TypeArg`] values.
pub fn type_arg_eq(a: &TypeArg, b: &TypeArg, solver: &Z3Solver) -> Validity {
    match (a, b) {
        (TypeArg::Invalid, _) | (_, TypeArg::Invalid) => Validity::Valid,
        (TypeArg::UInt(x), TypeArg::UInt(y)) => solver.check_validity(&x.eq(y)),
        (TypeArg::Bool(x), TypeArg::Bool(y)) => solver.check_validity(&x.eq(y)),
        (TypeArg::LogicType(x), TypeArg::LogicType(y)) => logic_ty_eq(x, y, solver),
        (TypeArg::Timing(x), TypeArg::Timing(y)) => x.eq_with_solver(y, solver),
        (TypeArg::Clock(x), TypeArg::Clock(y)) => {
            if ClockDomain::compatible(x, y) {
                Validity::Valid
            } else {
                Validity::Invalid
            }
        }
        _ => Validity::Invalid,
    }
}

/// Symbolic equality of two [`LogicTy`] values.
pub fn logic_ty_eq(a: &LogicTy, b: &LogicTy, solver: &Z3Solver) -> Validity {
    match (a, b) {
        (LogicTy::Invalid, _) | (_, LogicTy::Invalid) => Validity::Valid,
        (LogicTy::Bits(w1), LogicTy::Bits(w2)) => solver.check_validity(&w1.eq(w2)),
        (LogicTy::Int(w1), LogicTy::Int(w2)) => solver.check_validity(&w1.eq(w2)),
        (LogicTy::Enum(d1), LogicTy::Enum(d2)) => {
            if d1 == d2 {
                Validity::Valid
            } else {
                Validity::Invalid
            }
        }
        (LogicTy::Generic(g1), LogicTy::Generic(g2)) => {
            if g1 == g2 {
                Validity::Valid
            } else {
                Validity::Invalid
            }
        }
        (LogicTy::Option(t1), LogicTy::Option(t2)) => logic_ty_eq(t1, t2, solver),
        (LogicTy::Tuple(v1), LogicTy::Tuple(v2)) => {
            if v1.len() != v2.len() {
                return Validity::Invalid;
            }
            let mut acc = Validity::Valid;
            for (e1, e2) in v1.iter().zip(v2.iter()) {
                acc = combine_validity(acc, logic_ty_eq(e1, e2, solver));
                if acc == Validity::Invalid {
                    return Validity::Invalid;
                }
            }
            acc
        }
        (LogicTy::Array { elem: e1, len: l1 }, LogicTy::Array { elem: e2, len: l2 }) => {
            let eq_elem = logic_ty_eq(e1, e2, solver);
            if eq_elem == Validity::Invalid {
                return Validity::Invalid;
            }
            combine_validity(eq_elem, solver.check_validity(&l1.eq(l2)))
        }
        (
            LogicTy::Struct { decl: d1, args: a1 },
            LogicTy::Struct { decl: d2, args: a2 },
        )
        | (
            LogicTy::Union { decl: d1, args: a1 },
            LogicTy::Union { decl: d2, args: a2 },
        ) => {
            if d1 != d2 || a1.len() != a2.len() {
                return Validity::Invalid;
            }
            let mut acc = Validity::Valid;
            for (x, y) in a1.iter().zip(a2.iter()) {
                acc = combine_validity(acc, type_arg_eq(x, y, solver));
                if acc == Validity::Invalid {
                    return Validity::Invalid;
                }
            }
            acc
        }
        _ => Validity::Invalid,
    }
}

/// Directional assignability check `src <: dst`.
///
/// - `Int(w) <: Bits(w)` (Q4).
/// - Structural on `Array`, `Tuple`, `Option`.
/// - Nominal on `Enum`, `Struct`, `Union`.
/// - `Invalid` is compatible with everything to suppress error cascades.
pub fn is_assignable_to(src: &LogicTy, dst: &LogicTy, solver: &Z3Solver) -> Validity {
    match (src, dst) {
        (LogicTy::Invalid, _) | (_, LogicTy::Invalid) => Validity::Valid,
        (LogicTy::Int(w_src), LogicTy::Bits(w_dst)) => solver.check_validity(&w_src.eq(w_dst)),
        (LogicTy::Bits(w_src), LogicTy::Bits(w_dst)) => solver.check_validity(&w_src.eq(w_dst)),
        (LogicTy::Int(w_src), LogicTy::Int(w_dst)) => solver.check_validity(&w_src.eq(w_dst)),
        (LogicTy::Option(t1), LogicTy::Option(t2)) => is_assignable_to(t1, t2, solver),
        (LogicTy::Tuple(v1), LogicTy::Tuple(v2)) => {
            if v1.len() != v2.len() {
                return Validity::Invalid;
            }
            let mut acc = Validity::Valid;
            for (e1, e2) in v1.iter().zip(v2.iter()) {
                acc = combine_validity(acc, is_assignable_to(e1, e2, solver));
                if acc == Validity::Invalid {
                    return Validity::Invalid;
                }
            }
            acc
        }
        (LogicTy::Array { elem: e1, len: l1 }, LogicTy::Array { elem: e2, len: l2 }) => {
            let sub_elem = is_assignable_to(e1, e2, solver);
            if sub_elem == Validity::Invalid {
                return Validity::Invalid;
            }
            combine_validity(sub_elem, solver.check_validity(&l1.eq(l2)))
        }
        _ => logic_ty_eq(src, dst, solver),
    }
}

/// Joins two branch logic types (e.g., `Int(w)` and `Bits(w)` join to `Bits(w)`).
pub fn join_logic_ty(a: &LogicTy, b: &LogicTy, solver: &Z3Solver) -> Result<LogicTy, Validity> {
    if matches!(a, LogicTy::Invalid) {
        return Ok(b.clone());
    }
    if matches!(b, LogicTy::Invalid) {
        return Ok(a.clone());
    }
    match logic_ty_eq(a, b, solver) {
        Validity::Valid => return Ok(a.clone()),
        Validity::Unknown => return Err(Validity::Unknown),
        Validity::Invalid => {}
    }
    match is_assignable_to(a, b, solver) {
        Validity::Valid => return Ok(b.clone()),
        Validity::Unknown => return Err(Validity::Unknown),
        Validity::Invalid => {}
    }
    match is_assignable_to(b, a, solver) {
        Validity::Valid => Ok(a.clone()),
        Validity::Unknown => Err(Validity::Unknown),
        Validity::Invalid => Err(Validity::Invalid),
    }
}

/// Checks whether two interface references/instances have the same nominal interface & args.
pub fn interface_kind_eq(
    k1: &InterfaceKind,
    a1: &[TypeArg],
    k2: &InterfaceKind,
    a2: &[TypeArg],
    solver: &Z3Solver,
) -> Validity {
    match (k1, k2) {
        (InterfaceKind::Decoupled(t1), InterfaceKind::Decoupled(t2)) => logic_ty_eq(t1, t2, solver),
        (InterfaceKind::User(d1), InterfaceKind::User(d2)) => {
            if d1 != d2 || a1.len() != a2.len() {
                return Validity::Invalid;
            }
            let mut acc = Validity::Valid;
            for (x, y) in a1.iter().zip(a2.iter()) {
                acc = combine_validity(acc, type_arg_eq(x, y, solver));
                if acc == Validity::Invalid {
                    return Validity::Invalid;
                }
            }
            acc
        }
        _ => Validity::Invalid,
    }
}

/// Returns the first Z3 condition that caused [`type_arg_eq`] to return `Invalid`, if any.
pub fn failing_cond_type_arg_eq(
    a: &TypeArg,
    b: &TypeArg,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    match (a, b) {
        (TypeArg::UInt(x), TypeArg::UInt(y)) => {
            let cond = x.eq(y);
            (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
        }
        (TypeArg::Bool(x), TypeArg::Bool(y)) => {
            let cond = x.eq(y);
            (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
        }
        (TypeArg::LogicType(x), TypeArg::LogicType(y)) => failing_cond_logic_ty_eq(x, y, solver),
        (TypeArg::Timing(x), TypeArg::Timing(y)) => {
            let cond = x.failing_offset_cond(y)?;
            (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
        }
        _ => None,
    }
}

/// Returns the first Z3 condition that caused [`logic_ty_eq`] to return `Invalid`, if any.
pub fn failing_cond_logic_ty_eq(
    a: &LogicTy,
    b: &LogicTy,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    match (a, b) {
        (LogicTy::Bits(w1), LogicTy::Bits(w2)) | (LogicTy::Int(w1), LogicTy::Int(w2)) => {
            let cond = w1.eq(w2);
            (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
        }
        (LogicTy::Option(t1), LogicTy::Option(t2)) => failing_cond_logic_ty_eq(t1, t2, solver),
        (LogicTy::Tuple(v1), LogicTy::Tuple(v2)) if v1.len() == v2.len() => v1
            .iter()
            .zip(v2.iter())
            .find_map(|(e1, e2)| failing_cond_logic_ty_eq(e1, e2, solver)),
        (LogicTy::Array { elem: e1, len: l1 }, LogicTy::Array { elem: e2, len: l2 }) => {
            failing_cond_logic_ty_eq(e1, e2, solver).or_else(|| {
                let cond = l1.eq(l2);
                (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
            })
        }
        (LogicTy::Struct { decl: d1, args: a1 }, LogicTy::Struct { decl: d2, args: a2 })
        | (LogicTy::Union { decl: d1, args: a1 }, LogicTy::Union { decl: d2, args: a2 })
            if d1 == d2 && a1.len() == a2.len() =>
        {
            a1.iter()
                .zip(a2.iter())
                .find_map(|(x, y)| failing_cond_type_arg_eq(x, y, solver))
        }
        _ => None,
    }
}

/// Returns the first Z3 condition that caused [`is_assignable_to`] to return `Invalid`, if any.
pub fn failing_cond_assignable_to(
    src: &LogicTy,
    dst: &LogicTy,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    match (src, dst) {
        (LogicTy::Int(w_src), LogicTy::Bits(w_dst))
        | (LogicTy::Bits(w_src), LogicTy::Bits(w_dst))
        | (LogicTy::Int(w_src), LogicTy::Int(w_dst)) => {
            let cond = w_src.eq(w_dst);
            (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
        }
        (LogicTy::Option(t1), LogicTy::Option(t2)) => failing_cond_assignable_to(t1, t2, solver),
        (LogicTy::Tuple(v1), LogicTy::Tuple(v2)) if v1.len() == v2.len() => v1
            .iter()
            .zip(v2.iter())
            .find_map(|(e1, e2)| failing_cond_assignable_to(e1, e2, solver)),
        (LogicTy::Array { elem: e1, len: l1 }, LogicTy::Array { elem: e2, len: l2 }) => {
            failing_cond_assignable_to(e1, e2, solver).or_else(|| {
                let cond = l1.eq(l2);
                (solver.check_validity(&cond) == Validity::Invalid).then_some(cond)
            })
        }
        _ => failing_cond_logic_ty_eq(src, dst, solver),
    }
}

/// Returns the first Z3 condition that caused [`join_logic_ty`] to return `Err(Validity::Invalid)`.
pub fn failing_cond_join_logic_ty(
    a: &LogicTy,
    b: &LogicTy,
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    failing_cond_assignable_to(a, b, solver)
        .or_else(|| failing_cond_assignable_to(b, a, solver))
}

/// Returns the first Z3 condition that caused [`interface_kind_eq`] to return `Invalid`, if any.
pub fn failing_cond_interface_kind_eq(
    k1: &InterfaceKind,
    a1: &[TypeArg],
    k2: &InterfaceKind,
    a2: &[TypeArg],
    solver: &Z3Solver,
) -> Option<BoolExpr> {
    match (k1, k2) {
        (InterfaceKind::Decoupled(t1), InterfaceKind::Decoupled(t2)) => {
            failing_cond_logic_ty_eq(t1, t2, solver)
        }
        (InterfaceKind::User(d1), InterfaceKind::User(d2)) if d1 == d2 && a1.len() == a2.len() => {
            a1.iter()
                .zip(a2.iter())
                .find_map(|(x, y)| failing_cond_type_arg_eq(x, y, solver))
        }
        _ => None,
    }
}

/// Helper trait implemented by the checker to compute symbolic bit widths of nominal types.
pub trait TypeWidthResolver {
    fn enum_bit_width(&self, decl: DeclId) -> i64;
    fn struct_field_types(&mut self, decl: DeclId, args: &[TypeArg]) -> Option<Vec<LogicTy>>;
    fn union_variant_payloads(&mut self, decl: DeclId, args: &[TypeArg]) -> Option<Vec<Option<LogicTy>>>;
    /// Optional source parameter name for `LogicTy::Generic(id)` (e.g. `"T"`).
    fn generic_type_name(&self, _id: u32) -> Option<&str> {
        None
    }
}

/// Returns the unique Z3 symbolic bit-width constant for `LogicTy::Generic(id)`.
///
/// Uses `<name>.width!<id>` so distinct generic parameters remain unique in Z3 while
/// pretty-printing cleanly as `<name>.width` (e.g. `T.width`) in diagnostics and hovers.
pub fn generic_width_expr(ctx: &Z3Context, id: u32, name: Option<&str>) -> IntExpr {
    let sym = match name {
        Some(n) => format!("{n}.width!{id}"),
        None => format!("T#{id}.width!{id}"),
    };
    ctx.int_const(&sym)
}

/// Computes the symbolic bit width of `ty`, guarding against recursive nominal types.
pub fn bit_width(
    ty: &LogicTy,
    resolver: &mut dyn TypeWidthResolver,
    ctx: &Z3Context,
) -> Option<IntExpr> {
    let mut visiting = HashSet::new();
    bit_width_inner(ty, resolver, ctx, &mut visiting)
}

fn bit_width_inner(
    ty: &LogicTy,
    resolver: &mut dyn TypeWidthResolver,
    ctx: &Z3Context,
    visiting: &mut HashSet<DeclId>,
) -> Option<IntExpr> {
    match ty {
        LogicTy::Bits(w) | LogicTy::Int(w) => Some(w.clone()),
        LogicTy::Enum(decl) => Some(ctx.int_val(resolver.enum_bit_width(*decl))),
        LogicTy::Struct { decl, args } => {
            if !visiting.insert(*decl) {
                return None;
            }
            let fields = resolver.struct_field_types(*decl, args)?;
            let mut total = ctx.int_val(0);
            for field_ty in &fields {
                let fw = bit_width_inner(field_ty, resolver, ctx, visiting)?;
                total = total.add(&fw).simplify();
            }
            visiting.remove(decl);
            Some(total)
        }
        LogicTy::Union { decl, args } => {
            if !visiting.insert(*decl) {
                return None;
            }
            let payloads = resolver.union_variant_payloads(*decl, args)?;
            let count = payloads.len() as i64;
            let tag_w = if count <= 1 {
                0
            } else {
                (64 - ((count - 1) as u64).leading_zeros()) as i64
            };
            let mut max_payload = ctx.int_val(0);
            for p_ty in payloads.iter().flatten() {
                let pw = bit_width_inner(p_ty, resolver, ctx, visiting)?;
                max_payload = max_payload.ge(&pw).ite_int(&max_payload, &pw).simplify();
            }
            visiting.remove(decl);
            Some(ctx.int_val(tag_w).add(&max_payload).simplify())
        }
        LogicTy::Option(inner) => {
            let iw = bit_width_inner(inner, resolver, ctx, visiting)?;
            Some(ctx.int_val(1).add(&iw).simplify())
        }
        LogicTy::Tuple(elems) => {
            let mut total = ctx.int_val(0);
            for elem in elems {
                let ew = bit_width_inner(elem, resolver, ctx, visiting)?;
                total = total.add(&ew).simplify();
            }
            Some(total)
        }
        LogicTy::Array { elem, len } => {
            let ew = bit_width_inner(elem, resolver, ctx, visiting)?;
            Some(len.mul(&ew).simplify())
        }
        LogicTy::Generic(id) => Some(generic_width_expr(ctx, *id, resolver.generic_type_name(*id))),
        LogicTy::Invalid => None,
    }
}

/// Formats a [`LogicTy`] for diagnostics using declaration names from [`DeclStore`].
pub fn format_logic_ty(ty: &LogicTy, decls: &DeclStore) -> String {
    let empty = HashMap::new();
    format_logic_ty_with_names(ty, decls, &empty, &empty)
}

/// Formats a [`LogicTy`] for diagnostics and hovers using declaration, generic, and timing names.
pub fn format_logic_ty_with_names(
    ty: &LogicTy,
    decls: &DeclStore,
    generic_names: &HashMap<u32, String>,
    trigger_names: &HashMap<u32, String>,
) -> String {
    match ty {
        LogicTy::Bits(w) => format!("Bits({w})"),
        LogicTy::Int(w) => format!("Int({w})"),
        LogicTy::Enum(d) => decls.get(*d).name.clone(),
        LogicTy::Struct { decl, args } | LogicTy::Union { decl, args } => {
            let name = &decls.get(*decl).name;
            if args.is_empty() {
                name.clone()
            } else {
                let rendered: Vec<String> = args
                    .iter()
                    .map(|a| format_type_arg_with_names(a, decls, generic_names, trigger_names))
                    .collect();
                format!("{name}({})", rendered.join(", "))
            }
        }
        LogicTy::Option(inner) => format!(
            "Option({})",
            format_logic_ty_with_names(inner, decls, generic_names, trigger_names)
        ),
        LogicTy::Tuple(elems) => {
            let rendered: Vec<String> = elems
                .iter()
                .map(|e| format_logic_ty_with_names(e, decls, generic_names, trigger_names))
                .collect();
            format!("Tuple({})", rendered.join(", "))
        }
        LogicTy::Array { elem, len } => format!(
            "Array({}, {len})",
            format_logic_ty_with_names(elem, decls, generic_names, trigger_names)
        ),
        LogicTy::Generic(id) => generic_names
            .get(id)
            .cloned()
            .unwrap_or_else(|| format!("T#{id}")),
        LogicTy::Invalid => "<invalid>".to_string(),
    }
}

pub fn format_type_arg(arg: &TypeArg, decls: &DeclStore) -> String {
    let empty = HashMap::new();
    format_type_arg_with_names(arg, decls, &empty, &empty)
}

pub fn format_type_arg_with_names(
    arg: &TypeArg,
    decls: &DeclStore,
    generic_names: &HashMap<u32, String>,
    trigger_names: &HashMap<u32, String>,
) -> String {
    match arg {
        TypeArg::UInt(n) => n.to_string(),
        TypeArg::Bool(b) => b.to_string(),
        TypeArg::LogicType(t) => format_logic_ty_with_names(t, decls, generic_names, trigger_names),
        TypeArg::Timing(t) => t.format_with_names(trigger_names),
        TypeArg::Clock(c) => c.name().to_string(),
        TypeArg::Invalid => "<invalid>".to_string(),
    }
}

impl fmt::Display for LogicTy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bits(w) => write!(f, "Bits({w})"),
            Self::Int(w) => write!(f, "Int({w})"),
            Self::Enum(d) => write!(f, "enum#{}", d.0),
            Self::Struct { decl, .. } => write!(f, "struct#{}", decl.0),
            Self::Union { decl, .. } => write!(f, "union#{}", decl.0),
            Self::Option(inner) => write!(f, "Option({inner})"),
            Self::Tuple(elems) => {
                write!(f, "Tuple(")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, ")")
            }
            Self::Array { elem, len } => write!(f, "Array({elem}, {len})"),
            Self::Generic(id) => write!(f, "T#{id}"),
            Self::Invalid => write!(f, "<invalid>"),
        }
    }
}

impl LogicTy {
    pub(crate) fn receiver(&self) -> Option<neo_syntax::operations::Receiver> {
        use neo_syntax::operations::Receiver;
        match self {
            Self::Bits(_) => Some(Receiver::Bits),
            Self::Int(_) => Some(Receiver::Int),
            Self::Array { .. } => Some(Receiver::Array),
            _ => None,
        }
    }
}
