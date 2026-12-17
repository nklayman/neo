use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::IR_SCHEMA_VERSION;

/// Source file location for an IR item (1-based line and column).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrLoc {
    pub file: String,
    pub line: u32,
    pub col: u32,
}

/// Unique identifier for a module within an [`IrDesign`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModuleId(pub u32);

/// Unique identifier for a signal within an [`IrModule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SignalId(pub u32);

/// Concrete cycle timing of a signal within an [`IrModule`], preserved from elaboration.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IrTiming {
    Constant,
    SingleCycle {
        trigger: u32,
        offset: i64,
        clock: String,
    },
    Dynamic {
        clock: String,
    },
}

impl IrTiming {
    /// Returns the clock port name associated with this timing, if non-constant.
    pub fn clock_port(&self) -> Option<&str> {
        match self {
            IrTiming::Constant => None,
            IrTiming::SingleCycle { clock, .. } | IrTiming::Dynamic { clock } => Some(clock),
        }
    }

    /// Advances a `SingleCycle` timing by `delta` cycles (`Constant` and `Dynamic` unchanged).
    pub fn add_cycles(&self, delta: i64) -> Self {
        match self {
            IrTiming::Constant => IrTiming::Constant,
            IrTiming::Dynamic { clock } => IrTiming::Dynamic {
                clock: clock.clone(),
            },
            IrTiming::SingleCycle {
                trigger,
                offset,
                clock,
            } => IrTiming::SingleCycle {
                trigger: *trigger,
                offset: offset.saturating_add(delta),
                clock: clock.clone(),
            },
        }
    }
}

/// Caller-side timing binding for a child module's local trigger at an instantiation site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrTimingBinding {
    pub child_trigger: u32,
    pub caller_timing: IrTiming,
}

/// Metadata describing a clock port (and its optional bound reset) on an [`IrModule`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrClockMeta {
    pub clock_port: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_kind: Option<IrResetKind>,
    #[serde(default)]
    pub reset_active_low: bool,
}

/// Clock and timing metadata preserved from elaboration for a single [`IrModule`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrModuleTiming {
    /// Concrete timing per [`SignalId`] within this module.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub signal_timings: BTreeMap<SignalId, IrTiming>,
    /// Per-instance caller-side timing bindings, keyed by [`IrInstance::name`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instance_bindings: BTreeMap<String, Vec<IrTimingBinding>>,
    /// Declared clock ports (and their bound reset metadata, if any).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clocks: Vec<IrClockMeta>,
}

/// Optional debug and provenance metadata preserved from elaboration for a single [`IrModule`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrModuleDebug {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_summary: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub synthetic_signals: BTreeSet<SignalId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub signal_locs: BTreeMap<SignalId, IrLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub signal_notes: BTreeMap<SignalId, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instance_locs: BTreeMap<String, IrLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub assign_locs: BTreeMap<SignalId, IrLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub comb_locs: BTreeMap<usize, IrLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seq_locs: BTreeMap<usize, IrLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub masked_case_patterns: BTreeMap<SignalId, Vec<String>>,
}

impl IrModuleDebug {
    /// Drops per-signal debug metadata for signals no longer present in `live`.
    pub fn retain_live_signals(&mut self, live: &HashSet<SignalId>) {
        self.synthetic_signals.retain(|sid| live.contains(sid));
        self.signal_locs.retain(|sid, _| live.contains(sid));
        self.signal_notes.retain(|sid, _| live.contains(sid));
        self.assign_locs.retain(|sid, _| live.contains(sid));
        self.masked_case_patterns.retain(|sid, _| live.contains(sid));
    }
}

/// Top-level concrete hardware IR container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrDesign {
    pub schema_version: u32,
    pub top_modules: Vec<ModuleId>,
    pub modules: Vec<IrModule>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub module_locs: BTreeMap<ModuleId, IrLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub module_timing: BTreeMap<ModuleId, IrModuleTiming>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub module_debug: BTreeMap<ModuleId, IrModuleDebug>,
}

impl IrDesign {
    /// Creates an empty design stamped with [`IR_SCHEMA_VERSION`].
    pub fn new() -> Self {
        Self {
            schema_version: IR_SCHEMA_VERSION,
            top_modules: Vec::new(),
            modules: Vec::new(),
            module_locs: BTreeMap::new(),
            module_timing: BTreeMap::new(),
            module_debug: BTreeMap::new(),
        }
    }

    /// Looks up a module by its [`ModuleId`] in O(1) when densely indexed.
    pub fn module(&self, id: ModuleId) -> Option<&IrModule> {
        self.modules
            .get(id.0 as usize)
            .filter(|m| m.id == id)
            .or_else(|| self.modules.iter().find(|m| m.id == id))
    }

    /// Serializes this design to pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserializes a design from JSON.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

impl Default for IrDesign {
    fn default() -> Self {
        Self::new()
    }
}

/// A single monomorphized hardware module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrModule {
    pub id: ModuleId,
    pub name: String,
    pub source_name: String,
    pub is_top: bool,
    pub ports: Vec<IrPort>,
    pub interfaces: Vec<InterfacePortMeta>,
    pub signals: Vec<IrSignal>,
    pub instances: Vec<IrInstance>,
    pub assigns: Vec<IrAssign>,
    pub comb_blocks: Vec<IrCombBlock>,
    pub seq_blocks: Vec<IrSeqBlock>,
    #[serde(default)]
    pub implementation: Implementation,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<IrProperty>,
}

impl IrModule {
    /// Looks up a signal by its [`SignalId`] in O(1) when densely indexed.
    pub fn signal(&self, id: SignalId) -> Option<&IrSignal> {
        self.signals
            .get(id.0 as usize)
            .filter(|s| s.id == id)
            .or_else(|| self.signals.iter().find(|s| s.id == id))
    }

    /// Looks up a port by its port name.
    pub fn port_by_name(&self, name: &str) -> Option<&IrPort> {
        self.ports.iter().find(|p| p.name == name)
    }
}

/// Direction of a module port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PortDir {
    Input,
    Output,
}

/// A concrete port on an [`IrModule`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrPort {
    pub signal: SignalId,
    pub name: String,
    pub dir: PortDir,
}

/// Metadata recording how a Neo interface port was flattened into scalar ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfacePortMeta {
    pub name: String,
    pub interface_type: String,
    pub fields: Vec<InterfaceFieldPort>,
}

/// A single flattened field port belonging to an [`InterfacePortMeta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceFieldPort {
    pub field_path: String,
    pub port_name: String,
    pub signal: SignalId,
    pub dir: PortDir,
}

/// Storage/port classification of a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SignalKind {
    PortInput,
    PortOutput,
    Wire,
    Reg,
}

/// A concrete hardware signal within a module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrSignal {
    pub id: SignalId,
    pub name: String,
    pub kind: SignalKind,
    pub width: u32,
    pub hw_type: HwType,
}

/// Named field within an [`HwType::Struct`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructField {
    pub name: String,
    pub ty: HwType,
}

/// Named variant within an [`HwType::Enum`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumVariant {
    pub name: String,
    pub value: u64,
}

/// Named variant within an [`HwType::Union`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnionVariant {
    pub name: String,
    pub tag: u64,
    pub payload: Option<HwType>,
}

/// Concrete hardware type with deterministic LSB-first bit-packing layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HwType {
    Bits {
        width: u32,
    },
    Int {
        width: u32,
    },
    Clock,
    Enum {
        name: String,
        width: u32,
        variants: Vec<EnumVariant>,
    },
    Struct {
        name: String,
        fields: Vec<StructField>,
    },
    Tuple {
        elements: Vec<HwType>,
    },
    Union {
        name: String,
        tag_width: u32,
        data_width: u32,
        variants: Vec<UnionVariant>,
    },
    Array {
        element: Box<HwType>,
        length: u32,
    },
}

impl HwType {
    /// Returns the total packed bit width of this hardware type.
    ///
    /// Packing rules (LSB-first):
    /// - `Struct`: fields packed from index 0 (LSB) upward.
    /// - `Tuple`: elements packed from index 0 (LSB) upward.
    /// - `Array`: elements packed from index 0 (LSB) upward.
    /// - `Union`: `[tag (LSB), data (MSB)]`, width = `tag_width + data_width`.
    pub fn width(&self) -> u32 {
        match self {
            HwType::Bits { width } | HwType::Int { width } | HwType::Enum { width, .. } => *width,
            HwType::Clock => 1,
            HwType::Struct { fields, .. } => fields
                .iter()
                .map(|f| f.ty.width())
                .fold(0u32, u32::saturating_add),
            HwType::Tuple { elements } => elements
                .iter()
                .map(HwType::width)
                .fold(0u32, u32::saturating_add),
            HwType::Union {
                tag_width,
                data_width,
                ..
            } => tag_width.saturating_add(*data_width),
            HwType::Array { element, length } => element.width().saturating_mul(*length),
        }
    }

    /// Returns `(lo, width, field_ty)` for a named field of a `Struct` (LSB-first packing).
    pub fn struct_field_range(&self, name: &str) -> Option<(u32, u32, &HwType)> {
        let HwType::Struct { fields, .. } = self else {
            return None;
        };
        let mut lo = 0u32;
        for field in fields {
            let w = field.ty.width();
            if field.name == name {
                return Some((lo, w, &field.ty));
            }
            lo = lo.saturating_add(w);
        }
        None
    }

    /// Returns `(lo, width, elem_ty)` for element `idx` of a `Tuple` (LSB-first packing).
    pub fn tuple_elem_range(&self, idx: usize) -> Option<(u32, u32, &HwType)> {
        let HwType::Tuple { elements } = self else {
            return None;
        };
        let mut lo = 0u32;
        for (i, elem) in elements.iter().enumerate() {
            let w = elem.width();
            if i == idx {
                return Some((lo, w, elem));
            }
            lo = lo.saturating_add(w);
        }
        None
    }

    /// Returns `(lo, width, elem_ty)` for element `idx` of an `Array` (LSB-first packing).
    pub fn array_elem_range(&self, idx: u32) -> Option<(u32, u32, &HwType)> {
        let HwType::Array { element, length } = self else {
            return None;
        };
        if idx >= *length {
            return None;
        }
        let w = element.width();
        let lo = idx.saturating_mul(w);
        Some((lo, w, element.as_ref()))
    }

    /// Returns `(lo, width)` for the tag field of a `Union` (always at LSB `lo = 0`).
    pub fn union_tag_range(&self) -> Option<(u32, u32)> {
        let HwType::Union { tag_width, .. } = self else {
            return None;
        };
        Some((0, *tag_width))
    }

    /// Returns `(tag_value, payload_lo, payload_width, payload_ty)` for a named `Union` variant.
    pub fn union_variant_range(&self, name: &str) -> Option<(u64, u32, u32, Option<&HwType>)> {
        let HwType::Union {
            tag_width,
            variants,
            ..
        } = self
        else {
            return None;
        };
        let variant = variants.iter().find(|v| v.name == name)?;
        let payload_w = variant.payload.as_ref().map_or(0, HwType::width);
        Some((variant.tag, *tag_width, payload_w, variant.payload.as_ref()))
    }

    /// Returns an identifier-safe suffix describing `[lo, lo + width)` when it aligns
    /// cleanly with a struct field, tuple element, array element, or union tag/data.
    pub fn describe_bit_range(&self, lo: u32, width: u32) -> Option<String> {
        if width == 0 {
            return None;
        }
        let total = self.width();
        let hi_excl = lo.checked_add(width)?;
        if hi_excl > total || (lo == 0 && width == total) {
            return None;
        }
        match self {
            HwType::Struct { fields, .. } => {
                let mut cur_lo = 0u32;
                for field in fields {
                    let fw = field.ty.width();
                    if fw == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(fw);
                    if lo == cur_lo && hi_excl == cur_hi {
                        return Some(field.name.clone());
                    }
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        return field
                            .ty
                            .describe_bit_range(lo - cur_lo, width)
                            .map(|sub| format!("{}_{}", field.name, sub));
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Tuple { elements } => {
                let mut cur_lo = 0u32;
                for (i, elem) in elements.iter().enumerate() {
                    let ew = elem.width();
                    if ew == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(ew);
                    if lo == cur_lo && hi_excl == cur_hi {
                        return Some(i.to_string());
                    }
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        return elem
                            .describe_bit_range(lo - cur_lo, width)
                            .map(|sub| format!("{i}_{sub}"));
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                if ew == 0 {
                    return None;
                }
                let idx = lo / ew;
                let rem_lo = lo % ew;
                if idx < *length && rem_lo.checked_add(width).is_some_and(|e| e <= ew) {
                    if rem_lo == 0 && width == ew {
                        Some(idx.to_string())
                    } else {
                        element
                            .describe_bit_range(rem_lo, width)
                            .map(|sub| format!("{idx}_{sub}"))
                    }
                } else {
                    None
                }
            }
            HwType::Union {
                tag_width,
                data_width,
                variants,
                ..
            } => {
                if *tag_width > 0 && lo == 0 && width == *tag_width {
                    return Some("tag".to_string());
                }
                if *data_width > 0 && lo == *tag_width && width == *data_width {
                    return Some("data".to_string());
                }
                let data_hi = tag_width.saturating_add(*data_width);
                if lo >= *tag_width && hi_excl <= data_hi {
                    let payload_variants: Vec<&HwType> = variants
                        .iter()
                        .filter_map(|v| v.payload.as_ref().filter(|p| p.width() > 0))
                        .collect();
                    if payload_variants.len() == 1 {
                        let p = payload_variants[0];
                        let rel_lo = lo - *tag_width;
                        let pw = p.width();
                        if rel_lo.checked_add(width).is_some_and(|e| e <= pw) {
                            if rel_lo == 0 && width == pw {
                                return Some("data".to_string());
                            }
                            return p
                                .describe_bit_range(rel_lo, width)
                                .map(|sub| format!("data_{sub}"));
                        }
                    }
                }
                None
            }
            HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock | HwType::Enum { .. } => None,
        }
    }

    /// Formats a human-readable Neo projection path for `[lo, lo + width)` rooted at `root`.
    /// Returns `None` when `self` is a scalar type at root or the range spans incompatible fields.
    pub fn format_bit_range_path(&self, root: &str, lo: u32, width: u32) -> Option<String> {
        if width == 0 {
            return None;
        }
        let total = self.width();
        let hi_excl = lo.checked_add(width)?;
        if hi_excl > total {
            return None;
        }
        if lo == 0 && width == total {
            return Some(root.to_string());
        }
        self.format_bit_range_path_inner(root, lo, width, 0)
    }

    fn format_bit_range_path_inner(
        &self,
        prefix: &str,
        lo: u32,
        width: u32,
        depth: usize,
    ) -> Option<String> {
        let total = self.width();
        let hi_excl = lo.checked_add(width)?;
        if lo == 0 && width == total {
            return Some(prefix.to_string());
        }
        match self {
            HwType::Struct { fields, .. } => {
                let mut cur_lo = 0u32;
                for field in fields {
                    let fw = field.ty.width();
                    if fw == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(fw);
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        let next = format!("{prefix}.{}", field.name);
                        return field.ty.format_bit_range_path_inner(
                            &next,
                            lo - cur_lo,
                            width,
                            depth + 1,
                        );
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Tuple { elements } => {
                let mut cur_lo = 0u32;
                for (i, elem) in elements.iter().enumerate() {
                    let ew = elem.width();
                    if ew == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(ew);
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        let next = format!("{prefix}.{i}");
                        return elem.format_bit_range_path_inner(
                            &next,
                            lo - cur_lo,
                            width,
                            depth + 1,
                        );
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                if ew == 0 {
                    return None;
                }
                let idx = lo / ew;
                let rem_lo = lo % ew;
                if idx < *length && rem_lo.checked_add(width).is_some_and(|e| e <= ew) {
                    let next = format!("{prefix}[{idx}]");
                    element.format_bit_range_path_inner(&next, rem_lo, width, depth + 1)
                } else {
                    None
                }
            }
            HwType::Union {
                tag_width,
                data_width,
                variants,
                ..
            } => {
                if *tag_width > 0 && lo == 0 && width == *tag_width {
                    return Some(format!("{prefix}.tag"));
                }
                let data_hi = tag_width.saturating_add(*data_width);
                if lo >= *tag_width && hi_excl <= data_hi {
                    let payload_variants: Vec<&UnionVariant> = variants
                        .iter()
                        .filter(|v| v.payload.as_ref().is_some_and(|p| p.width() > 0))
                        .collect();
                    if payload_variants.len() == 1 {
                        let v = payload_variants[0];
                        let p = v.payload.as_ref().unwrap();
                        let rel_lo = lo - *tag_width;
                        if rel_lo.checked_add(width).is_some_and(|e| e <= p.width()) {
                            let next = format!("{prefix}.{}", v.name);
                            return p.format_bit_range_path_inner(&next, rel_lo, width, depth + 1);
                        }
                    }
                    if lo == *tag_width && width == *data_width {
                        return Some(format!("{prefix}.data"));
                    }
                }
                None
            }
            HwType::Bits { .. } | HwType::Int { .. } | HwType::Enum { .. } if depth > 0 => {
                if width == 1 {
                    Some(format!("{prefix}{{{lo}}}"))
                } else {
                    Some(format!("{prefix}{{{}:{lo}}}", lo + width - 1))
                }
            }
            HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock | HwType::Enum { .. } => None,
        }
    }

    /// Returns the exact [`HwType`] at `[lo, lo + width)` when it aligns with a whole signal,
    /// struct field, tuple element, array element, or unique union variant payload.
    pub fn resolve_slice_type(&self, lo: u32, width: u32) -> Option<&HwType> {
        if width == 0 {
            return None;
        }
        let total = self.width();
        let hi_excl = lo.checked_add(width)?;
        if hi_excl > total {
            return None;
        }
        if lo == 0 && width == total {
            return Some(self);
        }
        match self {
            HwType::Struct { fields, .. } => {
                let mut cur_lo = 0u32;
                for field in fields {
                    let fw = field.ty.width();
                    if fw == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(fw);
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        return field.ty.resolve_slice_type(lo - cur_lo, width);
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Tuple { elements } => {
                let mut cur_lo = 0u32;
                for elem in elements {
                    let ew = elem.width();
                    if ew == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(ew);
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        return elem.resolve_slice_type(lo - cur_lo, width);
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                if ew == 0 {
                    return None;
                }
                let idx = lo / ew;
                let rem_lo = lo % ew;
                if idx < *length && rem_lo.checked_add(width).is_some_and(|e| e <= ew) {
                    element.resolve_slice_type(rem_lo, width)
                } else {
                    None
                }
            }
            HwType::Union {
                tag_width,
                data_width,
                variants,
                ..
            } => {
                let data_hi = tag_width.saturating_add(*data_width);
                if lo >= *tag_width && hi_excl <= data_hi {
                    let payload_variants: Vec<&HwType> = variants
                        .iter()
                        .filter_map(|v| v.payload.as_ref().filter(|p| p.width() > 0))
                        .collect();
                    if payload_variants.len() == 1 {
                        let p = payload_variants[0];
                        let rel_lo = lo - *tag_width;
                        if rel_lo.checked_add(width).is_some_and(|e| e <= p.width()) {
                            return p.resolve_slice_type(rel_lo, width);
                        }
                    }
                }
                None
            }
            HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock | HwType::Enum { .. } => None,
        }
    }

    /// Returns the enclosing [`HwType::Union`] if `[lo, lo + width)` corresponds to its tag bits.
    pub fn resolve_union_tag(&self, lo: u32, width: u32) -> Option<&HwType> {
        if width == 0 {
            return None;
        }
        let total = self.width();
        let hi_excl = lo.checked_add(width)?;
        if hi_excl > total {
            return None;
        }
        match self {
            HwType::Union { tag_width, .. } if *tag_width > 0 && lo == 0 && width == *tag_width => {
                Some(self)
            }
            HwType::Struct { fields, .. } => {
                let mut cur_lo = 0u32;
                for field in fields {
                    let fw = field.ty.width();
                    if fw == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(fw);
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        return field.ty.resolve_union_tag(lo - cur_lo, width);
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Tuple { elements } => {
                let mut cur_lo = 0u32;
                for elem in elements {
                    let ew = elem.width();
                    if ew == 0 {
                        continue;
                    }
                    let cur_hi = cur_lo.saturating_add(ew);
                    if lo >= cur_lo && hi_excl <= cur_hi {
                        return elem.resolve_union_tag(lo - cur_lo, width);
                    }
                    if lo < cur_hi {
                        return None;
                    }
                    cur_lo = cur_hi;
                }
                None
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                if ew == 0 {
                    return None;
                }
                let idx = lo / ew;
                let rem_lo = lo % ew;
                if idx < *length && rem_lo.checked_add(width).is_some_and(|e| e <= ew) {
                    element.resolve_union_tag(rem_lo, width)
                } else {
                    None
                }
            }
            HwType::Union {
                tag_width,
                data_width,
                variants,
                ..
            } => {
                let data_hi = tag_width.saturating_add(*data_width);
                if lo >= *tag_width && hi_excl <= data_hi {
                    let payload_variants: Vec<&HwType> = variants
                        .iter()
                        .filter_map(|v| v.payload.as_ref().filter(|p| p.width() > 0))
                        .collect();
                    if payload_variants.len() == 1 {
                        let p = payload_variants[0];
                        let rel_lo = lo - *tag_width;
                        if rel_lo.checked_add(width).is_some_and(|e| e <= p.width()) {
                            return p.resolve_union_tag(rel_lo, width);
                        }
                    }
                }
                None
            }
            HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock | HwType::Enum { .. } => None,
        }
    }

    /// Returns a short human-readable type name (e.g. `Int(32)`, `AluReq`, `Option(Int(16))`).
    pub fn short_name(&self) -> String {
        match self {
            HwType::Bits { width } => format!("Bits({width})"),
            HwType::Int { width } => format!("Int({width})"),
            HwType::Clock => "Clock".to_string(),
            HwType::Enum { name, .. } | HwType::Struct { name, .. } => name.clone(),
            HwType::Tuple { elements } => {
                let parts: Vec<String> = elements.iter().map(HwType::short_name).collect();
                format!("({})", parts.join(", "))
            }
            HwType::Union {
                name,
                tag_width,
                variants,
                ..
            } => {
                if name == "Option"
                    && *tag_width == 1
                    && let Some(v) = variants.get(1)
                    && let Some(p) = &v.payload
                {
                    return format!("Option({})", p.short_name());
                }
                name.clone()
            }
            HwType::Array { element, length } => {
                format!("Array({}, {length})", element.short_name())
            }
        }
    }

    /// Returns a concise single-line bit-packing summary for non-trivial hardware types,
    /// or `None` for plain scalar `Bits`, `Int`, and `Clock` types.
    pub fn describe_layout(&self) -> Option<String> {
        fn fmt_range(lo: u32, w: u32) -> String {
            if w <= 1 {
                format!("[{lo}]")
            } else {
                format!("[{}:{lo}]", lo + w - 1)
            }
        }

        match self {
            HwType::Bits { .. } | HwType::Int { .. } | HwType::Clock => None,
            HwType::Enum { name, variants, .. } => {
                let mut vs: Vec<String> = variants
                    .iter()
                    .take(8)
                    .map(|v| format!("{}={}", v.value, v.name))
                    .collect();
                if variants.len() > 8 {
                    vs.push("...".to_string());
                }
                Some(format!("enum {name} {{ {} }}", vs.join(", ")))
            }
            HwType::Struct { name, fields } => {
                let mut parts = Vec::new();
                let mut lo = 0u32;
                for f in fields {
                    let w = f.ty.width();
                    if w > 0 {
                        parts.push(format!("{}{}", f.name, fmt_range(lo, w)));
                        lo = lo.saturating_add(w);
                    }
                }
                if parts.is_empty() {
                    None
                } else {
                    Some(format!("{name} {{ {} }}", parts.join(", ")))
                }
            }
            HwType::Tuple { elements } => {
                let mut parts = Vec::new();
                let mut lo = 0u32;
                for (i, e) in elements.iter().enumerate() {
                    let w = e.width();
                    if w > 0 {
                        parts.push(format!(".{i}{}", fmt_range(lo, w)));
                        lo = lo.saturating_add(w);
                    }
                }
                if parts.is_empty() {
                    None
                } else {
                    Some(format!("Tuple {{ {} }}", parts.join(", ")))
                }
            }
            HwType::Union {
                tag_width,
                data_width,
                variants,
                ..
            } => {
                let header = self.short_name();
                let mut parts = Vec::new();
                if *tag_width > 0 {
                    let mut tags: Vec<String> = variants
                        .iter()
                        .take(6)
                        .map(|v| format!("{}={}", v.tag, v.name))
                        .collect();
                    if variants.len() > 6 {
                        tags.push("...".to_string());
                    }
                    parts.push(format!(
                        "tag{}: {}",
                        fmt_range(0, *tag_width),
                        tags.join(" ")
                    ));
                }
                let mut pcount = 0usize;
                for v in variants {
                    if let Some(p) = &v.payload {
                        let pw = p.width();
                        if pw > 0 {
                            if pcount < 4 {
                                parts.push(format!("{}{}", v.name, fmt_range(*tag_width, pw)));
                            }
                            pcount += 1;
                        }
                    }
                }
                if pcount > 4 {
                    parts.push("...".to_string());
                } else if *data_width > 0 && pcount == 0 {
                    parts.push(format!("data{}", fmt_range(*tag_width, *data_width)));
                }
                if parts.is_empty() {
                    None
                } else {
                    Some(format!("{header} {{ {} }}", parts.join(", ")))
                }
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                if ew == 0 || *length == 0 {
                    return None;
                }
                let elem_str = element.short_name();
                if *length == 1 {
                    Some(format!("Array({elem_str}, 1) [0={}]", fmt_range(0, ew)))
                } else {
                    let last = length - 1;
                    Some(format!(
                        "Array({elem_str}, {length}) [0={}, ..., {last}={}]",
                        fmt_range(0, ew),
                        fmt_range(last.saturating_mul(ew), ew)
                    ))
                }
            }
        }
    }
}

/// Instantiation of a child [`IrModule`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrInstance {
    pub name: String,
    pub module: ModuleId,
    /// `(child_port_name, parent_signal_id)`
    pub connections: Vec<(String, SignalId)>,
}

/// Continuous combinational assignment (`assign lhs = rhs;`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrAssign {
    pub lhs: LValue,
    pub rhs: Expr,
}

/// Combinational procedural block (`always_comb`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrCombBlock {
    pub name: Option<String>,
    pub stmts: Vec<Stmt>,
}

/// Active edge for sequential blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClockEdge {
    Posedge,
    Negedge,
}

/// Sequential procedural block (`always_ff`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrSeqBlock {
    pub name: Option<String>,
    pub clock: SignalId,
    pub edge: ClockEdge,
    /// The reset of this block's registers, if their clock has one. While the reset is active,
    /// the block runs `reset.stmts` instead of `stmts`.
    #[serde(default)]
    pub reset: Option<IrReset>,
    pub stmts: Vec<Stmt>,
}

/// Kind of a register reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IrResetKind {
    /// Sampled on the clock edge.
    Sync,
    /// Takes effect as soon as the reset asserts.
    Async,
}

/// Reset of a sequential block: an active-high 1-bit signal and the constant assignments
/// (whole registers or slices, such as a union's tag) made while it is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrReset {
    pub signal: SignalId,
    pub kind: IrResetKind,
    pub stmts: Vec<Stmt>,
}

/// Assignment target: either a whole signal or a constant bit slice `[lo + width - 1 : lo]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LValue {
    Whole { signal: SignalId },
    Slice { signal: SignalId, lo: u32, width: u32 },
}

impl LValue {
    /// Returns the target [`SignalId`].
    pub fn signal(&self) -> SignalId {
        match self {
            LValue::Whole { signal } | LValue::Slice { signal, .. } => *signal,
        }
    }
}

/// A single arm of a [`Stmt::Case`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseItem {
    pub patterns: Vec<BitConst>,
    pub stmts: Vec<Stmt>,
}

/// Procedural statement inside a combinational or sequential block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stmt {
    Assign {
        lhs: LValue,
        rhs: Expr,
    },
    If {
        cond: Expr,
        then_stmts: Vec<Stmt>,
        else_stmts: Vec<Stmt>,
    },
    Case {
        scrutinee: Expr,
        unique: bool,
        items: Vec<CaseItem>,
        default: Vec<Stmt>,
    },
}

/// Strictly two-state bit-vector constant (MSB-first string of `'0'` and `'1'`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BitConst {
    pub width: u32,
    pub bits: String,
}

impl BitConst {
    /// Creates a two-state constant from a `u64` truncated/zero-extended to `width` bits.
    pub fn from_u64(val: u64, width: u32) -> Self {
        Self::from_u128(val as u128, width)
    }

    /// Creates a two-state constant from a `u128` truncated/zero-extended to `width` bits.
    pub fn from_u128(val: u128, width: u32) -> Self {
        let mut bits = String::with_capacity(width as usize);
        for bit_idx in (0..width).rev() {
            if bit_idx < 128 && ((val >> bit_idx) & 1) == 1 {
                bits.push('1');
            } else {
                bits.push('0');
            }
        }
        Self { width, bits }
    }

    /// Creates an all-zero constant of `width` bits.
    pub fn zero(width: u32) -> Self {
        Self {
            width,
            bits: "0".repeat(width as usize),
        }
    }

    /// Parses a strictly two-state MSB-first bit string (`'0'` and `'1'` only).
    pub fn from_bit_str(s: &str) -> Result<Self, String> {
        for ch in s.chars() {
            if !matches!(ch, '0' | '1') {
                return Err(format!(
                    "invalid character '{ch}' in bit string \"{s}\" (expected '0' or '1'; 4-state literals are not supported)"
                ));
            }
        }
        let width = u32::try_from(s.len())
            .map_err(|_| "bit string exceeds u32 width".to_string())?;
        Ok(Self {
            width,
            bits: s.to_string(),
        })
    }

    /// Converts this constant to `u64` if its value fits in 64 bits.
    pub fn as_u64(&self) -> Option<u64> {
        let v = self.as_u128()?;
        u64::try_from(v).ok()
    }

    /// Converts this constant to `u128` if its value fits in 128 bits.
    pub fn as_u128(&self) -> Option<u128> {
        let mut acc = 0u128;
        let len = self.bits.len();
        for (idx, b) in self.bits.bytes().enumerate() {
            match b {
                b'0' => {}
                b'1' => {
                    let bit_pos = len - 1 - idx;
                    if bit_pos >= 128 {
                        return None;
                    }
                    acc |= 1u128 << bit_pos;
                }
                _ => return None,
            }
        }
        Some(acc)
    }
}

/// Unary hardware expression operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnaryOp {
    BitNot,
    LogNot,
    RedAnd,
    RedOr,
    RedXor,
}

/// Binary hardware expression operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    BitAnd,
    BitOr,
    BitXor,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    LShr,
    AShr,
    Eq,
    Neq,
    ULt,
    ULte,
    UGt,
    UGte,
    SLt,
    SLte,
    SGt,
    SGte,
}

/// Concrete bit-vector hardware expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expr {
    Const(BitConst),
    Signal {
        id: SignalId,
        width: u32,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
        width: u32,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        width: u32,
    },
    Slice {
        operand: Box<Expr>,
        hi: u32,
        lo: u32,
    },
    Concat {
        parts: Vec<Expr>,
        width: u32,
    },
    Repeat {
        operand: Box<Expr>,
        count: u32,
        width: u32,
    },
    ZeroExtend {
        operand: Box<Expr>,
        width: u32,
    },
    SignExtend {
        operand: Box<Expr>,
        width: u32,
    },
    Mux {
        cond: Box<Expr>,
        then_val: Box<Expr>,
        else_val: Box<Expr>,
        width: u32,
    },
    Select {
        index: Box<Expr>,
        elements: Vec<Expr>,
        default_zero: bool,
        width: u32,
    },
}

impl Expr {
    /// Returns the bit width of this expression.
    pub fn width(&self) -> u32 {
        match self {
            Expr::Const(c) => c.width,
            Expr::Signal { width, .. }
            | Expr::Unary { width, .. }
            | Expr::Binary { width, .. }
            | Expr::Concat { width, .. }
            | Expr::Repeat { width, .. }
            | Expr::ZeroExtend { width, .. }
            | Expr::SignExtend { width, .. }
            | Expr::Mux { width, .. }
            | Expr::Select { width, .. } => *width,
            Expr::Slice { hi, lo, .. } => {
                if hi >= lo {
                    hi - lo + 1
                } else {
                    0
                }
            }
        }
    }
}

/// A one-bit combinational predicate sampled before the active clock edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrProperty {
    pub kind: PropertyKind,
    pub predicate: SignalId,
    pub clock: SignalId,
    pub reset: Option<SignalId>,
    pub message: String,
    pub loc: IrLoc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PropertyKind {
    Assert,
    Assume,
    Cover,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Implementation {
    #[default]
    Rtl,
    External,
    /// Built-in clock-gating primitive cell (`neo_clock_gate`) emitted in `--clock-mode clock`.
    ClockGate,
    /// Byte-enabled memory. Synchronous reads sample old data. Higher write
    /// port indices win collisions independently for each byte.
    Memory {
        clock: SignalId,
        depth: u32,
        width: u32,
        reads: u32,
        writes: u32,
        synchronous: bool,
        initial: Option<BitConst>,
        /// On a gated clock, the 1-bit enable of writes (and synchronous reads when
        /// `read_clock` is `None`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enable: Option<SignalId>,
        /// Optional separate read clock when reads run on a different clock domain than writes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_clock: Option<SignalId>,
        /// Optional 1-bit enable for synchronous reads on a gated `read_clock`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_enable: Option<SignalId>,
    },
}
