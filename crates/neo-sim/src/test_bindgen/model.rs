//! Language-neutral testbench model, `HwType` topological graph, and dual-sim builder.

use std::collections::HashSet;

use neo_ir::{HwType, IrDesign, PortDir};

use crate::SimError;
use crate::analysis;
use crate::emit::{self, SimOptions, cpp_ident};
use crate::flatten::{self, FlatDesign};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NamedTypeId(pub usize);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackedElement {
    pub bit_offset: u32,
    pub width: u32,
    pub ty: TypeRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackedField {
    pub name: String,
    pub bit_offset: u32,
    pub width: u32,
    pub ty: TypeRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnumVariantPlan {
    pub name: String,
    pub value: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnionVariantPlan {
    pub name: String,
    pub tag: u64,
    pub payload: Option<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TypeRef {
    ZeroWidth,
    Bool,
    Unsigned { width: u32 },
    Signed { width: u32 },
    WideUnsigned { width: u32 },
    WideSigned { width: u32 },
    Option { inner: Box<TypeRef>, total_width: u32 },
    Tuple { elements: Vec<PackedElement>, total_width: u32 },
    Array { element: Box<TypeRef>, length: u32, elem_width: u32 },
    Named(NamedTypeId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NamedTypeKind {
    Enum {
        width: u32,
        variants: Vec<EnumVariantPlan>,
    },
    Struct {
        width: u32,
        fields: Vec<PackedField>,
    },
    Union {
        tag_width: u32,
        data_width: u32,
        total_width: u32,
        variants: Vec<UnionVariantPlan>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedTypeDef {
    pub id: NamedTypeId,
    pub raw_name: String,
    pub kind: NamedTypeKind,
}

/// Canonical, topologically ordered graph of named hardware types (`Enum`, `Struct`, `Union`).
#[derive(Debug, Clone, Default)]
pub(crate) struct TypeGraph {
    named_types: Vec<(HwType, NamedTypeId)>,
    pub defs: Vec<NamedTypeDef>,
}

impl TypeGraph {
    pub fn find_named(&self, ty: &HwType) -> Option<NamedTypeId> {
        self.named_types
            .iter()
            .find(|(t, _)| t == ty)
            .map(|(_, id)| *id)
    }

    pub fn get(&self, id: NamedTypeId) -> &NamedTypeDef {
        &self.defs[id.0]
    }

    pub fn register(&mut self, ty: &HwType) -> TypeRef {
        if let Some(inner) = as_neo_option(ty) {
            let inner_ref = self.register(inner);
            return TypeRef::Option {
                inner: Box::new(inner_ref),
                total_width: ty.width(),
            };
        }
        match ty {
            HwType::Clock => TypeRef::Bool,
            HwType::Bits { width } => match *width {
                0 => TypeRef::ZeroWidth,
                1 => TypeRef::Bool,
                2..=128 => TypeRef::Unsigned { width: *width },
                w => TypeRef::WideUnsigned { width: w },
            },
            HwType::Int { width } => match *width {
                0 => TypeRef::ZeroWidth,
                1..=128 => TypeRef::Signed { width: *width },
                w => TypeRef::WideSigned { width: w },
            },
            HwType::Tuple { elements } => {
                let mut packed = Vec::with_capacity(elements.len());
                let mut bit_offset = 0u32;
                for elem in elements {
                    let w = elem.width();
                    let elem_ref = self.register(elem);
                    packed.push(PackedElement {
                        bit_offset,
                        width: w,
                        ty: elem_ref,
                    });
                    bit_offset = bit_offset.saturating_add(w);
                }
                TypeRef::Tuple {
                    elements: packed,
                    total_width: bit_offset,
                }
            }
            HwType::Array { element, length } => {
                let elem_ref = self.register(element);
                TypeRef::Array {
                    element: Box::new(elem_ref),
                    length: *length,
                    elem_width: element.width(),
                }
            }
            HwType::Enum {
                name,
                width,
                variants,
            } => {
                if let Some(existing) = self.find_named(ty) {
                    return TypeRef::Named(existing);
                }
                let id = NamedTypeId(self.defs.len());
                self.named_types.push((ty.clone(), id));
                self.defs.push(NamedTypeDef {
                    id,
                    raw_name: name.clone(),
                    kind: NamedTypeKind::Enum {
                        width: *width,
                        variants: variants
                            .iter()
                            .map(|v| EnumVariantPlan {
                                name: v.name.clone(),
                                value: v.value,
                            })
                            .collect(),
                    },
                });
                TypeRef::Named(id)
            }
            HwType::Struct { name, fields } => {
                if let Some(existing) = self.find_named(ty) {
                    return TypeRef::Named(existing);
                }
                // Register child field types first so definitions appear in topological order.
                let mut packed_fields = Vec::with_capacity(fields.len());
                let mut bit_offset = 0u32;
                for f in fields {
                    let fw = f.ty.width();
                    let f_ref = self.register(&f.ty);
                    packed_fields.push(PackedField {
                        name: f.name.clone(),
                        bit_offset,
                        width: fw,
                        ty: f_ref,
                    });
                    bit_offset = bit_offset.saturating_add(fw);
                }
                let id = NamedTypeId(self.defs.len());
                self.named_types.push((ty.clone(), id));
                self.defs.push(NamedTypeDef {
                    id,
                    raw_name: name.clone(),
                    kind: NamedTypeKind::Struct {
                        width: bit_offset,
                        fields: packed_fields,
                    },
                });
                TypeRef::Named(id)
            }
            HwType::Union {
                name,
                tag_width,
                data_width,
                variants,
            } => {
                if let Some(existing) = self.find_named(ty) {
                    return TypeRef::Named(existing);
                }
                // Register payload types first so definitions appear in topological order.
                let mut variant_plans = Vec::with_capacity(variants.len());
                for v in variants {
                    let payload = v.payload.as_ref().map(|p| self.register(p));
                    variant_plans.push(UnionVariantPlan {
                        name: v.name.clone(),
                        tag: v.tag,
                        payload,
                    });
                }
                let id = NamedTypeId(self.defs.len());
                self.named_types.push((ty.clone(), id));
                self.defs.push(NamedTypeDef {
                    id,
                    raw_name: name.clone(),
                    kind: NamedTypeKind::Union {
                        tag_width: *tag_width,
                        data_width: *data_width,
                        total_width: tag_width.saturating_add(*data_width),
                        variants: variant_plans,
                    },
                });
                TypeRef::Named(id)
            }
        }
    }
}

/// Checks if `ty` is Neo's built-in `Option(T)` union (`Invalid = 0`, `Valid(T) = 1`).
pub(crate) fn as_neo_option(ty: &HwType) -> Option<&HwType> {
    let HwType::Union {
        name,
        tag_width,
        variants,
        ..
    } = ty
    else {
        return None;
    };
    if name == "Option"
        && *tag_width == 1
        && variants.len() == 2
        && variants[0].name == "Invalid"
        && variants[0].tag == 0
        && variants[0].payload.is_none()
        && variants[1].name == "Valid"
        && variants[1].tag == 1
    {
        variants[1].payload.as_ref()
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TestClock {
    pub index: u32,
    pub name: String,
    pub cpp_ident: String,
    pub has_reset: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct TestPort {
    pub index: u32,
    pub name: String,
    pub cpp_member: String,
    pub width: u32,
    pub type_ref: TypeRef,
}

#[derive(Debug, Clone)]
pub(crate) struct TestModel {
    pub top_name: String,
    pub has_assertions: bool,
    pub clocks: Vec<TestClock>,
    pub inputs: Vec<TestPort>,
    pub outputs: Vec<TestPort>,
    pub types: TypeGraph,
}

impl TestModel {
    pub fn from_flat(flat: &FlatDesign) -> Self {
        let mut types = TypeGraph::default();
        let mut inputs = Vec::new();
        let mut seen_inputs = HashSet::new();

        for p in &flat.ports {
            if p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0 {
                let sig = flat.signal(p.signal);
                let idx = inputs.len() as u32;
                seen_inputs.insert(p.name.clone());
                let type_ref = types.register(&sig.hw_type);
                inputs.push(TestPort {
                    index: idx,
                    name: p.name.clone(),
                    cpp_member: cpp_ident(&p.name),
                    width: p.width,
                    type_ref,
                });
            }
        }
        for clk in &flat.clocks {
            if let Some(ref rname) = clk.reset_port_name
                && !seen_inputs.contains(rname)
            {
                let idx = inputs.len() as u32;
                seen_inputs.insert(rname.clone());
                let hw_type = HwType::Bits { width: 1 };
                let type_ref = types.register(&hw_type);
                inputs.push(TestPort {
                    index: idx,
                    name: rname.clone(),
                    cpp_member: cpp_ident(rname),
                    width: 1,
                    type_ref,
                });
            }
        }

        let mut outputs = Vec::new();
        for p in &flat.ports {
            if p.dir == PortDir::Output && p.width > 0 {
                let sig = flat.signal(p.signal);
                let idx = outputs.len() as u32;
                let type_ref = types.register(&sig.hw_type);
                outputs.push(TestPort {
                    index: idx,
                    name: p.name.clone(),
                    cpp_member: cpp_ident(&p.name),
                    width: p.width,
                    type_ref,
                });
            }
        }

        let clocks = flat
            .clocks
            .iter()
            .enumerate()
            .map(|(i, clk)| TestClock {
                index: i as u32,
                name: clk.name.clone(),
                cpp_ident: cpp_ident(&clk.name),
                has_reset: clk.reset_port_name.is_some(),
            })
            .collect();

        Self {
            top_name: flat.top_name.clone(),
            has_assertions: !flat.assertions.is_empty(),
            clocks,
            inputs,
            outputs,
            types,
        }
    }
}

/// Allocates non-colliding target type names for every [`NamedTypeDef`] in topological order.
pub(crate) fn assign_named_type_idents(
    types: &TypeGraph,
    reserved: &[String],
    type_ident: impl Fn(&str) -> String,
) -> Vec<String> {
    let mut used: HashSet<String> = reserved.iter().cloned().collect();
    let mut names = Vec::with_capacity(types.defs.len());
    for def in &types.defs {
        let base = type_ident(&def.raw_name);
        let chosen = if used.insert(base.clone()) {
            base
        } else {
            let mut idx = 2usize;
            loop {
                let cand = format!("{base}_{idx}");
                if used.insert(cand.clone()) {
                    break cand;
                }
                idx += 1;
            }
        };
        names.push(chosen);
    }
    names
}

/// Resolves output getter method names deterministically in two passes so un-suffixed getters
/// never lose their preferred name to an earlier `<x>_out` port.
pub(crate) fn assign_output_getters(
    outputs: &[TestPort],
    reserved: &mut HashSet<String>,
    direct_ident: impl Fn(&str) -> String,
    suffix_ident: impl Fn(&str) -> String,
) -> Vec<String> {
    let mut assigned: Vec<Option<String>> = vec![None; outputs.len()];
    for (i, p) in outputs.iter().enumerate() {
        let cand = direct_ident(&p.name);
        if reserved.insert(cand.clone()) {
            assigned[i] = Some(cand);
        }
    }
    for (i, p) in outputs.iter().enumerate() {
        if assigned[i].is_none() {
            let raw = suffix_ident(&p.name);
            let mut cand = format!("{raw}_out");
            if !reserved.insert(cand.clone()) {
                let mut idx = 2usize;
                loop {
                    let next = format!("{raw}_out_{idx}");
                    if reserved.insert(next.clone()) {
                        cand = next;
                        break;
                    }
                    idx += 1;
                }
            }
            assigned[i] = Some(cand);
        }
    }
    assigned
        .into_iter()
        .map(|o| o.expect("every output getter assigned"))
        .collect()
}

pub(crate) struct DualSimArtifacts {
    pub flat: FlatDesign,
    pub fast_class_cpp: String,
    pub trace_class_cpp: Option<String>,
}

/// Builds the canonical `FlatDesign`, fused `FastSim` class source, and optional unfused `TraceSim`
/// class source in parallel.
pub(crate) fn build_dual_sims(
    design: &IrDesign,
    include_trace: bool,
    codegen_threads: usize,
) -> Result<DualSimArtifacts, SimError> {
    let flat = flatten::flatten_design(design)?;
    let total_threads = emit::resolve_codegen_threads(codegen_threads);
    let per_sim_threads = if include_trace {
        (total_threads / 2).max(1)
    } else {
        total_threads
    };

    let (trace_res, fast_res) = std::thread::scope(|s| {
        let trace_h = include_trace.then(|| {
            s.spawn(|| -> Result<String, SimError> {
                let trace_opts = SimOptions {
                    fuse_pipelines: false,
                    class_name: Some("TraceSim".to_string()),
                    enable_trace: true,
                    codegen_threads: per_sim_threads,
                    ..SimOptions::default()
                };
                let analyzed_trace = analysis::analyze_design(&flat, false)?;
                emit::emit_cpp_class_only(&flat, &analyzed_trace, &trace_opts)
            })
        });
        let fast_h = s.spawn(|| -> Result<String, SimError> {
            let fast_opts = SimOptions {
                fuse_pipelines: true,
                class_name: Some("FastSim".to_string()),
                enable_trace: false,
                codegen_threads: per_sim_threads,
                ..SimOptions::default()
            };
            let prep = crate::prepare_sim_inputs(design, &fast_opts)?;
            emit::emit_cpp_class_only(&prep.flat, &prep.analyzed, &fast_opts)
        });
        let fast_out = fast_h.join().expect("fast codegen thread panicked");
        let trace_out = trace_h.map(|h| h.join().expect("trace codegen thread panicked"));
        (trace_out, fast_out)
    });

    let fast_class_cpp = fast_res?;
    let trace_class_cpp = trace_res.transpose()?;

    Ok(DualSimArtifacts {
        flat,
        fast_class_cpp,
        trace_class_cpp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_ir::{EnumVariant, StructField, UnionVariant};

    #[test]
    fn type_graph_orders_children_before_parents_dedups_and_disambiguates() {
        let mut graph = TypeGraph::default();
        let op_enum = HwType::Enum {
            name: "Op".to_string(),
            width: 1,
            variants: vec![
                EnumVariant {
                    name: "Add".to_string(),
                    value: 0,
                },
                EnumVariant {
                    name: "Sub".to_string(),
                    value: 1,
                },
            ],
        };
        let req_8 = HwType::Struct {
            name: "AluReq".to_string(),
            fields: vec![
                StructField {
                    name: "op".to_string(),
                    ty: op_enum.clone(),
                },
                StructField {
                    name: "a".to_string(),
                    ty: HwType::Int { width: 8 },
                },
            ],
        };
        let req_16 = HwType::Struct {
            name: "AluReq".to_string(),
            fields: vec![
                StructField {
                    name: "op".to_string(),
                    ty: op_enum.clone(),
                },
                StructField {
                    name: "a".to_string(),
                    ty: HwType::Int { width: 16 },
                },
            ],
        };
        let pkt = HwType::Union {
            name: "Packet".to_string(),
            tag_width: 1,
            data_width: 9,
            variants: vec![
                UnionVariant {
                    name: "Idle".to_string(),
                    tag: 0,
                    payload: None,
                },
                UnionVariant {
                    name: "Req".to_string(),
                    tag: 1,
                    payload: Some(req_8.clone()),
                },
            ],
        };
        let opt_pkt = HwType::Union {
            name: "Option".to_string(),
            tag_width: 1,
            data_width: 10,
            variants: vec![
                UnionVariant {
                    name: "Invalid".to_string(),
                    tag: 0,
                    payload: None,
                },
                UnionVariant {
                    name: "Valid".to_string(),
                    tag: 1,
                    payload: Some(pkt.clone()),
                },
            ],
        };

        let r1 = graph.register(&opt_pkt);
        let r2 = graph.register(&req_8);
        let r3 = graph.register(&req_16);

        assert!(matches!(r1, TypeRef::Option { total_width: 11, .. }));
        assert!(matches!(r2, TypeRef::Named(NamedTypeId(1))));
        assert!(matches!(r3, TypeRef::Named(NamedTypeId(3))));

        // Op (0) before AluReq_8 (1) before Packet (2) before AluReq_16 (3)
        assert_eq!(graph.defs.len(), 4);
        assert_eq!(graph.defs[0].raw_name, "Op");
        assert_eq!(graph.defs[1].raw_name, "AluReq");
        assert_eq!(graph.defs[2].raw_name, "Packet");
        assert_eq!(graph.defs[3].raw_name, "AluReq");

        let names = assign_named_type_idents(&graph, &[], |s| s.to_string());
        assert_eq!(names, vec!["Op", "AluReq", "Packet", "AluReq_2"]);
    }
}
