use std::collections::HashMap;

use neo_diag::FileId;
use neo_ir::{
    EnumVariant as IrEnumVariant, Expr, HwType, LValue, ModuleId, SignalId,
    StructField as IrStructField, UnionVariant as IrUnionVariant,
};
use neo_syntax::{Expr as AstExpr, Ident};

/// Maximum allowed packed bit width for any concrete hardware type or expression (1 Mbit).
pub(crate) const MAX_HW_WIDTH: u32 = 1 << 20;

/// Concrete hardware type with full elaboration metadata (origin struct/union/enum info for
/// getters, match, and specialization deduplication).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ElabType {
    Bits(u32),
    Int(u32),
    Enum {
        file_id: FileId,
        item_idx: usize,
        name: String,
        width: u32,
        variants: Vec<(String, u64)>,
    },
    Struct {
        file_id: FileId,
        item_idx: usize,
        name: String,
        args: Vec<ConcreteArg>,
        fields: Vec<(String, ElabType)>,
    },
    Tuple(Vec<ElabType>),
    Union {
        file_id: Option<(FileId, usize)>,
        name: String,
        tag_width: u32,
        data_width: u32,
        variants: Vec<(String, u64, Option<ElabType>)>,
    },
    Array {
        element: Box<ElabType>,
        length: u32,
    },
}

impl ElabType {
    /// Returns the checked total packed bit width (LSB-first packing), returning `None` if
    /// width arithmetic overflows `u32` or exceeds [`MAX_HW_WIDTH`].
    pub fn checked_width(&self) -> Option<u32> {
        let w = match self {
            Self::Bits(w) | Self::Int(w) | Self::Enum { width: w, .. } => *w,
            Self::Struct { fields, .. } => {
                let mut acc = 0u32;
                for (_, t) in fields {
                    acc = acc.checked_add(t.checked_width()?)?;
                }
                acc
            }
            Self::Tuple(elems) => {
                let mut acc = 0u32;
                for t in elems {
                    acc = acc.checked_add(t.checked_width()?)?;
                }
                acc
            }
            Self::Union {
                tag_width,
                data_width,
                ..
            } => tag_width.checked_add(*data_width)?,
            Self::Array { element, length } => element.checked_width()?.checked_mul(*length)?,
        };
        (w <= MAX_HW_WIDTH).then_some(w)
    }

    /// Returns the total packed bit width (LSB-first packing).
    pub fn width(&self) -> u32 {
        match self {
            Self::Bits(w) | Self::Int(w) | Self::Enum { width: w, .. } => *w,
            Self::Struct { fields, .. } => fields
                .iter()
                .fold(0u32, |acc, (_, t)| acc.saturating_add(t.width())),
            Self::Tuple(elems) => elems
                .iter()
                .fold(0u32, |acc, t| acc.saturating_add(t.width())),
            Self::Union {
                tag_width,
                data_width,
                ..
            } => tag_width.saturating_add(*data_width),
            Self::Array { element, length } => element.width().saturating_mul(*length),
        }
    }

    /// Converts to the concrete `neo_ir::HwType`.
    pub fn to_hw_type(&self) -> HwType {
        match self {
            Self::Bits(width) => HwType::Bits { width: *width },
            Self::Int(width) => HwType::Int { width: *width },
            Self::Enum {
                name,
                width,
                variants,
                ..
            } => HwType::Enum {
                name: name.clone(),
                width: *width,
                variants: variants
                    .iter()
                    .map(|(n, v)| IrEnumVariant {
                        name: n.clone(),
                        value: *v,
                    })
                    .collect(),
            },
            Self::Struct { name, fields, .. } => HwType::Struct {
                name: name.clone(),
                fields: fields
                    .iter()
                    .map(|(n, t)| IrStructField {
                        name: n.clone(),
                        ty: t.to_hw_type(),
                    })
                    .collect(),
            },
            Self::Tuple(elems) => HwType::Tuple {
                elements: elems.iter().map(Self::to_hw_type).collect(),
            },
            Self::Union {
                name,
                tag_width,
                data_width,
                variants,
                ..
            } => HwType::Union {
                name: name.clone(),
                tag_width: *tag_width,
                data_width: *data_width,
                variants: variants
                    .iter()
                    .map(|(n, tag, payload)| IrUnionVariant {
                        name: n.clone(),
                        tag: *tag,
                        payload: payload.as_ref().map(Self::to_hw_type),
                    })
                    .collect(),
            },
            Self::Array { element, length } => HwType::Array {
                element: Box::new(element.to_hw_type()),
                length: *length,
            },
        }
    }

    /// Builds `Option(inner)` as a 2-variant union (`Invalid = 0`, `Valid = 1`).
    pub fn option(inner: ElabType) -> Self {
        let data_width = inner.width();
        Self::Union {
            file_id: None,
            name: "Option".to_string(),
            tag_width: 1,
            data_width,
            variants: vec![
                ("Invalid".to_string(), 0, None),
                ("Valid".to_string(), 1, Some(inner)),
            ],
        }
    }

    /// Returns `(lo, width, field_ty)` for a named field of a `Struct` (LSB-first).
    pub fn struct_field_range(&self, field_name: &str) -> Option<(u32, u32, &ElabType)> {
        let Self::Struct { fields, .. } = self else {
            return None;
        };
        let mut lo = 0u32;
        for (name, ty) in fields {
            let w = ty.width();
            if name == field_name {
                return Some((lo, w, ty));
            }
            lo = lo.saturating_add(w);
        }
        None
    }

    /// Returns `(lo, width, elem_ty)` for index `idx` of a `Tuple` (LSB-first).
    pub fn tuple_elem_range(&self, idx: usize) -> Option<(u32, u32, &ElabType)> {
        let Self::Tuple(elems) = self else {
            return None;
        };
        let mut lo = 0u32;
        for (i, ty) in elems.iter().enumerate() {
            let w = ty.width();
            if i == idx {
                return Some((lo, w, ty));
            }
            lo = lo.saturating_add(w);
        }
        None
    }

    /// Returns `(lo, width, elem_ty)` for index `idx` of an `Array` (LSB-first).
    pub fn array_elem_range(&self, idx: u32) -> Option<(u32, u32, &ElabType)> {
        let Self::Array { element, length } = self else {
            return None;
        };
        if idx >= *length {
            return None;
        }
        let w = element.width();
        Some((idx.saturating_mul(w), w, element.as_ref()))
    }

    /// Joins two branch types (`Int(w)` joined with `Bits(w)` widens to `Bits(w)`).
    pub fn join(&self, other: &ElabType) -> ElabType {
        match (self, other) {
            (Self::Int(w1), Self::Bits(w2)) | (Self::Bits(w1), Self::Int(w2)) if w1 == w2 => {
                Self::Bits(*w1)
            }
            (Self::Tuple(a), Self::Tuple(b)) if a.len() == b.len() => {
                Self::Tuple(a.iter().zip(b.iter()).map(|(x, y)| x.join(y)).collect())
            }
            (
                Self::Array {
                    element: e1,
                    length: l1,
                },
                Self::Array {
                    element: e2,
                    length: l2,
                },
            ) if l1 == l2 => Self::Array {
                element: Box::new(e1.join(e2)),
                length: *l1,
            },
            _ => self.clone(),
        }
    }

    /// Produces a deterministic identifier fragment for module name mangling.
    pub fn mangle(&self) -> String {
        match self {
            Self::Bits(w) => format!("Bits{w}"),
            Self::Int(w) => format!("Int{w}"),
            Self::Enum { name, .. } => name.clone(),
            Self::Struct { name, args, .. } => {
                if args.is_empty() {
                    name.clone()
                } else {
                    let a: Vec<String> = args.iter().map(ConcreteArg::mangle).collect();
                    format!("{name}_{}", a.join("_"))
                }
            }
            Self::Tuple(elems) => {
                let a: Vec<String> = elems.iter().map(Self::mangle).collect();
                format!("Tuple_{}", a.join("_"))
            }
            Self::Union {
                file_id,
                name,
                variants,
                ..
            } => {
                if file_id.is_none()
                    && name == "Option"
                    && let Some((_, _, Some(inner))) = variants.get(1)
                {
                    return format!("Option_{}", inner.mangle());
                }
                name.clone()
            }
            Self::Array { element, length } => format!("Array_{}_{length}", element.mangle()),
        }
    }
}

/// Non-timing concrete argument used for specialization cache keys and name mangling.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConcreteArg {
    UInt(i128),
    Bool(bool),
    LogicType(ElabType),
}

impl ConcreteArg {
    pub fn mangle(&self) -> String {
        match self {
            Self::UInt(n) => {
                if *n < 0 {
                    format!("neg{}", n.unsigned_abs())
                } else {
                    n.to_string()
                }
            }
            Self::Bool(true) => "true".to_string(),
            Self::Bool(false) => "false".to_string(),
            Self::LogicType(ty) => ty.mangle(),
        }
    }
}

/// A clock of the module being elaborated: the generated input port that carries it
/// (`clk`, `t_clk`) and the module parameter that provides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElabClock {
    pub port: String,
    pub param: String,
    /// The clock's reset: `(kind, active low)`. Only `@top` clocks have active-low resets;
    /// inside other modules resets are active high.
    pub reset: Option<(neo_ir::IrResetKind, bool)>,
    /// Whether the clock is gated (§4.2 of the clocks spec): its registers update only on edges
    /// where its enable is 1. Divided clocks run in enable mode and also set `gated: true`.
    pub gated: bool,
    /// For a gated clock created in this module (`c.gate(en)`), its 1-bit enable signal.
    /// `None` with `gated` set means the caller passes a gated clock for `port`, whose enable
    /// is the module's generated `<port>_en` input, or a divided clock driven by `divide`.
    pub gate: Option<neo_ir::SignalId>,
    /// Clock division `(divisor, phase)` relative to `(port, gate / port_enable)`. `(1, 0)` means
    /// undivided. Chained `.divide(...)` calls compose lazily without emitting hardware until used.
    pub divide: (u64, u64),
    /// Total frequency divisor from the family's root clock (`divide.0` before materialization,
    /// or preserved on materialized clock-mode wires and external PLL outputs).
    pub cycle_scale: u64,
    /// For a reset-synchronized clock created in this module (`c.withResetFrom(other)`), its
    /// local 1-bit active-high reset signal. `None` uses the clock port's own reset.
    pub reset_signal: Option<neo_ir::SignalId>,
}

/// Concrete cycle timing tracked during elaboration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElabTiming {
    Constant,
    SingleCycle {
        trigger: u32,
        offset: i64,
        clock: ElabClock,
    },
    Dynamic {
        clock: ElabClock,
    },
}

impl ElabTiming {
    pub fn clock(&self) -> Option<&ElabClock> {
        match self {
            Self::Constant => None,
            Self::SingleCycle { clock, .. } | Self::Dynamic { clock } => Some(clock),
        }
    }

    pub fn checked_add_cycles(&self, delta: i64) -> Option<Self> {
        match self {
            Self::Constant => Some(Self::Constant),
            Self::Dynamic { clock } => Some(Self::Dynamic {
                clock: clock.clone(),
            }),
            Self::SingleCycle {
                trigger,
                offset,
                clock,
            } => {
                let step = i64::try_from(clock.cycle_scale).ok()?.checked_mul(delta)?;
                Some(Self::SingleCycle {
                    trigger: *trigger,
                    offset: offset.checked_add(step)?,
                    clock: clock.clone(),
                })
            }
        }
    }

    pub fn to_ir(&self) -> neo_ir::IrTiming {
        match self {
            Self::Constant => neo_ir::IrTiming::Constant,
            Self::SingleCycle {
                trigger,
                offset,
                clock,
            } => neo_ir::IrTiming::SingleCycle {
                trigger: *trigger,
                offset: *offset,
                clock: clock.port.clone(),
            },
            Self::Dynamic { clock } => neo_ir::IrTiming::Dynamic {
                clock: clock.port.clone(),
            },
        }
    }
}

/// Full concrete argument including `Timing` and `Clock` (for binding module/struct/union/interface params).
#[derive(Debug, Clone)]
pub enum CallArg {
    UInt(i128),
    Bool(bool),
    LogicType(ElabType),
    /// A concrete timing argument on the caller side.
    Timing(ElabTiming),
    /// A caller-side clock argument.
    Clock(ElabClock),
}

impl CallArg {
    pub fn to_concrete(&self) -> Option<ConcreteArg> {
        match self {
            Self::UInt(n) => Some(ConcreteArg::UInt(*n)),
            Self::Bool(b) => Some(ConcreteArg::Bool(*b)),
            Self::LogicType(t) => Some(ConcreteArg::LogicType(t.clone())),
            Self::Timing(_) | Self::Clock(_) => None,
        }
    }

    pub fn to_val(&self) -> Val {
        match self {
            Self::UInt(n) => Val::UInt(*n),
            Self::Bool(b) => Val::Bool(*b),
            Self::LogicType(t) => Val::LogicType(t.clone()),
            Self::Timing(t) => Val::Timing(t.clone()),
            Self::Clock(c) => Val::Clock(c.clone()),
        }
    }
}

/// Internal assignment target supporting both single `LValue`s and multi-slice bit-select LHS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignTarget {
    Single(LValue),
    /// MSB-first sequence of slices (used when assigning to `x{7:4, 1:0} = rhs`).
    Multi(Vec<LValue>),
}

impl AssignTarget {
    pub fn whole(signal: SignalId) -> Self {
        Self::Single(LValue::Whole { signal })
    }

    pub fn slice(signal: SignalId, lo: u32, width: u32) -> Self {
        Self::Single(LValue::Slice { signal, lo, width })
    }

    /// Projects a contiguous sub-range `[lo .. lo + width)` within this target.
    pub fn project_slice(&self, lo: u32, width: u32, parent_width: u32) -> Option<Self> {
        match self {
            Self::Single(LValue::Whole { signal }) => {
                if lo == 0 && width == parent_width {
                    Some(Self::Single(LValue::Whole { signal: *signal }))
                } else {
                    Some(Self::Single(LValue::Slice {
                        signal: *signal,
                        lo,
                        width,
                    }))
                }
            }
            Self::Single(LValue::Slice {
                signal,
                lo: base_lo,
                ..
            }) => Some(Self::Single(LValue::Slice {
                signal: *signal,
                lo: base_lo.saturating_add(lo),
                width,
            })),
            Self::Multi(lvs) => {
                if width == 0 {
                    return None;
                }
                let target_lo = lo;
                let target_hi_excl = lo.saturating_add(width);
                let mut seg_hi_excl = parent_width;
                let mut parts = Vec::new();
                for lv in lvs {
                    let (signal, base_lo, seg_w) = match lv {
                        LValue::Slice { signal, lo, width } => (*signal, *lo, *width),
                        LValue::Whole { .. } => return None,
                    };
                    let seg_lo = seg_hi_excl.checked_sub(seg_w)?;
                    let ov_lo = target_lo.max(seg_lo);
                    let ov_hi_excl = target_hi_excl.min(seg_hi_excl);
                    if ov_lo < ov_hi_excl {
                        let rel_lo = ov_lo - seg_lo;
                        let rel_w = ov_hi_excl - ov_lo;
                        parts.push(LValue::Slice {
                            signal,
                            lo: base_lo.saturating_add(rel_lo),
                            width: rel_w,
                        });
                    }
                    seg_hi_excl = seg_lo;
                }
                match parts.len() {
                    0 => None,
                    1 => Some(Self::Single(parts.into_iter().next().unwrap())),
                    _ => Some(Self::Multi(parts)),
                }
            }
        }
    }

    pub fn signal_ids(&self) -> Vec<SignalId> {
        match self {
            Self::Single(lv) => vec![lv.signal()],
            Self::Multi(lvs) => lvs.iter().map(LValue::signal).collect(),
        }
    }
}

/// Concrete hardware expression value carrying its IR expression, concrete type, and optional LHS target.
#[derive(Debug, Clone)]
pub struct HwExpr {
    pub expr: Expr,
    pub ty: ElabType,
    pub lvalue: Option<AssignTarget>,
    pub is_zero_payload_variant: bool,
}

impl HwExpr {
    pub fn rvalue(expr: Expr, ty: ElabType) -> Self {
        Self {
            expr,
            ty,
            lvalue: None,
            is_zero_payload_variant: false,
        }
    }

    pub fn assignable(expr: Expr, ty: ElabType, lvalue: AssignTarget) -> Self {
        Self {
            expr,
            ty,
            lvalue: Some(lvalue),
            is_zero_payload_variant: false,
        }
    }

    pub fn zero_payload_variant(expr: Expr, ty: ElabType) -> Self {
        Self {
            expr,
            ty,
            lvalue: None,
            is_zero_payload_variant: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UIntMethod {
    ToBits,
    ToInt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolMethod {
    ToBits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwMethod {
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

#[derive(Debug, Clone)]
pub enum Builtin {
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
    /// `c.divide(k [, phase: p])`: derives a divided clock from `c`.
    ClockDivide {
        clock: ElabClock,
    },
    /// `c.gate`: derives a gated clock from `c`.
    ClockGate {
        clock: ElabClock,
    },
    /// `c.withResetFrom`: attaches another clock's reset through a reset synchronizer.
    ClockWithResetFrom {
        clock: ElabClock,
    },
    /// `t.on(c2)`: views timing `t` on aligned clock `c2`.
    TimingOn {
        timing: ElabTiming,
    },
    UnionVariantCtor {
        union_ty: ElabType,
        tag: u64,
        payload_ty: ElabType,
    },
    UIntMethod {
        value: i128,
        method: UIntMethod,
    },
    BoolMethod {
        value: bool,
        method: BoolMethod,
    },
    HwMethod {
        receiver: Box<HwExpr>,
        method: HwMethod,
    },
}

#[derive(Debug, Clone)]
pub struct InterfaceRefField {
    pub name: String,
    pub is_output: bool,
    pub ty: ElabType,
    pub timing: ElabTiming,
}

#[derive(Debug, Clone)]
pub struct InterfaceRefVal {
    pub iface_type: String,
    pub fields: Vec<InterfaceRefField>,
}

#[derive(Debug, Clone)]
pub struct InterfaceFieldVal {
    pub name: String,
    pub is_output: bool,
    pub ty: ElabType,
    pub signal: SignalId,
}

#[derive(Debug, Clone)]
pub struct InterfaceInstVal {
    pub name: String,
    pub is_consumer: bool,
    pub is_submodule: bool,
    pub fields: Vec<InterfaceFieldVal>,
}

impl InterfaceInstVal {
    /// Returns `true` iff the current module DRIVES (is a sink for) `field`.
    ///
    /// Unified formula: `field.is_output ^ is_consumer ^ is_submodule`.
    pub fn field_is_sink(&self, field: &InterfaceFieldVal) -> bool {
        field.is_output ^ self.is_consumer ^ self.is_submodule
    }
}

#[derive(Debug, Clone)]
pub struct ModulePortInfo {
    pub is_output: bool,
    pub ty: ElabType,
    pub signal: SignalId,
}

#[derive(Debug, Clone)]
pub struct ModuleInstVal {
    pub inst_name: String,
    pub ports: HashMap<String, ModulePortInfo>,
    pub interfaces: HashMap<String, InterfaceInstVal>,
    pub clock_outputs: HashMap<String, ElabClock>,
}

#[derive(Debug, Clone)]
pub struct LambdaVal {
    pub params: Vec<Ident>,
    pub body: AstExpr,
    pub captured_scope: Scope,
}

#[derive(Debug, Clone)]
pub struct LogicFnVal {
    pub inputs: Vec<(String, ElabType)>,
    pub output: Option<(String, ElabType)>,
    pub body: AstExpr,
    pub captured_scope: Scope,
}

/// Concrete compile-time value used during monomorphizing elaboration.
#[derive(Debug, Clone)]
pub enum Val {
    UInt(i128),
    Bool(bool),
    Range {
        start: i128,
        end: i128,
        inclusive: bool,
    },
    /// A concrete timing value (Constant, SingleCycle, or Dynamic).
    Timing(ElabTiming),
    /// A compile-time clock of the current module.
    Clock(ElabClock),
    LogicType(ElabType),
    HwExpr(HwExpr),
    DeclRef(FileId, usize),
    Builtin(Box<Builtin>),
    Lambda(Box<LambdaVal>),
    /// A module specialization plus the caller-side clock passed to each of its `Clock` and
    /// `Timing` parameters, and the caller-side timing passed to each `Timing` parameter.
    ModuleSpec(ModuleId, HashMap<String, ElabClock>, HashMap<String, ElabTiming>),
    ModuleInst(Box<ModuleInstVal>),
    InterfaceRef(Box<InterfaceRefVal>),
    InterfaceInst(Box<InterfaceInstVal>),
    LogicFn(Box<LogicFnVal>),
    StructGetter {
        receiver: Box<HwExpr>,
        getter_name: String,
    },
    Void,
    Invalid,
}

impl Val {
    pub fn builtin(b: Builtin) -> Self {
        Self::Builtin(Box::new(b))
    }
}

#[derive(Debug, Clone, Default)]
struct ScopeFrame {
    parent: Option<std::rc::Rc<ScopeFrame>>,
    bindings: HashMap<String, Val>,
}

/// Persistent layered lexical scope for concrete evaluation (O(1) child & closure capture).
#[derive(Debug, Clone)]
pub struct Scope {
    top: std::rc::Rc<ScopeFrame>,
}

impl Default for Scope {
    fn default() -> Self {
        Self::new()
    }
}

impl Scope {
    pub fn new() -> Self {
        Self {
            top: std::rc::Rc::new(ScopeFrame::default()),
        }
    }

    pub fn child(&self) -> Self {
        Self {
            top: std::rc::Rc::new(ScopeFrame {
                parent: Some(std::rc::Rc::clone(&self.top)),
                bindings: HashMap::new(),
            }),
        }
    }

    pub fn insert(&mut self, name: impl Into<String>, val: Val) {
        std::rc::Rc::make_mut(&mut self.top)
            .bindings
            .insert(name.into(), val);
    }

    pub fn lookup(&self, name: &str) -> Option<&Val> {
        let mut cur = Some(self.top.as_ref());
        while let Some(frame) = cur {
            if let Some(v) = frame.bindings.get(name) {
                return Some(v);
            }
            cur = frame.parent.as_deref();
        }
        None
    }
}

impl ElabType {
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
