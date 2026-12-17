//! Typed Rust testbench binding generator (`HwType` -> Rust types + dual Fast/Trace C-ABI).
//!
//! Given a Neo [`IrDesign`], generates:
//! 1. Idiomatic Rust `#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]` types for every
//!    `Enum`, `Struct`, and tagged `Union` in the design (with built-in `Option(T)` mapped to
//!    `neo_test::HwOption<T>` and exact LSB-first bit packing/unpacking for arbitrary widths).
//! 2. A strongly-typed `<TopName>Dut` struct backed by a compiled C++20 C-ABI shared library
//!    embedding BOTH a fused `FastSim` (zero tracing overhead during normal execution) and an
//!    unfused `TraceSim` (replayed automatically on test panic to produce `.neowave` / `.vcd`).

use std::collections::HashSet;
use std::fmt::Write as _;

use neo_ir::{HwType, IrDesign, PortDir};

use crate::SimError;
use crate::analysis;
use crate::emit::{self, SimOptions, cpp_ident};
use crate::flatten::{self, FlatDesign};

/// Options for generating Rust testbench bindings.
#[derive(Debug, Clone)]
pub struct RustBindgenOptions {
    /// Crate path for the `neo-test` runtime crate (default `"::neo_test"`).
    pub runtime_crate: String,
    /// Optional visibility prefix for generated items (default `"pub"`).
    pub visibility: String,
}

impl Default for RustBindgenOptions {
    fn default() -> Self {
        Self {
            runtime_crate: "::neo_test".to_string(),
            visibility: "pub".to_string(),
        }
    }
}

/// Generated Rust bindings + self-contained dual-simulator C++20 C-ABI source.
#[derive(Debug, Clone)]
pub struct RustBindings {
    pub top_name: String,
    pub dut_struct_name: String,
    pub rust_code: String,
    pub cpp_source: String,
}

#[derive(Debug, Clone)]
struct AbiPort {
    index: u32,
    name: String,
    cpp_member: String,
    width: u32,
    hw_type: HwType,
}

/// Generates complete Rust testbench bindings and the matching dual `FastSim`/`TraceSim` C-ABI C++20 source.
pub fn emit_rust_bindings(
    design: &IrDesign,
    options: &RustBindgenOptions,
) -> Result<RustBindings, SimError> {
    let mut flat = flatten::flatten_design(design)?;
    let trace_flat = flat.clone();
    let per_sim_threads = (emit::resolve_codegen_threads(0) / 2).max(1);

    let (trace_res, fast_res) = std::thread::scope(|s| {
        let trace_h = s.spawn(|| -> Result<String, SimError> {
            let analyzed_trace = analysis::analyze_design(&trace_flat, false)?;
            emit::emit_cpp(
                &trace_flat,
                &analyzed_trace,
                &SimOptions {
                    fuse_pipelines: false,
                    class_name: Some("TraceSim".to_string()),
                    enable_trace: true,
                    codegen_threads: per_sim_threads,
                    ..SimOptions::default()
                },
            )
        });
        let fast_h = s.spawn(|| -> Result<String, SimError> {
            crate::delay::split_dynamic_delays(&mut flat);
            let analyzed_fast = analysis::analyze_design(&flat, true)?;
            emit::emit_cpp(
                &flat,
                &analyzed_fast,
                &SimOptions {
                    fuse_pipelines: true,
                    class_name: Some("FastSim".to_string()),
                    enable_trace: false,
                    codegen_threads: per_sim_threads,
                    ..SimOptions::default()
                },
            )
        });
        (
            trace_h.join().expect("trace codegen thread panicked"),
            fast_h.join().expect("fast codegen thread panicked"),
        )
    });
    let trace_hpp = trace_res?;
    let fast_hpp = fast_res?;

    let (inputs, outputs) = collect_abi_ports(&flat);
    let cpp_source = emit_c_abi_cpp(&flat, &fast_hpp, &trace_hpp, &inputs, &outputs);
    let (dut_struct_name, rust_code) =
        emit_rust_code(&flat, &inputs, &outputs, &cpp_source, options);

    Ok(RustBindings {
        top_name: flat.top_name,
        dut_struct_name,
        rust_code,
        cpp_source,
    })
}

fn collect_abi_ports(flat: &FlatDesign) -> (Vec<AbiPort>, Vec<AbiPort>) {
    let mut inputs = Vec::new();
    let mut seen_inputs = HashSet::new();

    for p in &flat.ports {
        if p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0 {
            let sig = flat.signal(p.signal);
            let idx = inputs.len() as u32;
            seen_inputs.insert(p.name.clone());
            inputs.push(AbiPort {
                index: idx,
                name: p.name.clone(),
                cpp_member: cpp_ident(&p.name),
                width: p.width,
                hw_type: sig.hw_type.clone(),
            });
        }
    }
    for clk in &flat.clocks {
        if let Some(ref rname) = clk.reset_port_name
            && !seen_inputs.contains(rname)
        {
            let idx = inputs.len() as u32;
            seen_inputs.insert(rname.clone());
            inputs.push(AbiPort {
                index: idx,
                name: rname.clone(),
                cpp_member: cpp_ident(rname),
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            });
        }
    }

    let mut outputs = Vec::new();
    for p in &flat.ports {
        if p.dir == PortDir::Output && p.width > 0 {
            let sig = flat.signal(p.signal);
            let idx = outputs.len() as u32;
            outputs.push(AbiPort {
                index: idx,
                name: p.name.clone(),
                cpp_member: cpp_ident(&p.name),
                width: p.width,
                hw_type: sig.hw_type.clone(),
            });
        }
    }

    (inputs, outputs)
}

fn strip_pragma_once(src: &str) -> String {
    src.lines()
        .filter(|l| l.trim() != "#pragma once")
        .collect::<Vec<_>>()
        .join("\n")
}

fn emit_c_abi_cpp(
    flat: &FlatDesign,
    fast_hpp: &str,
    trace_hpp: &str,
    inputs: &[AbiPort],
    outputs: &[AbiPort],
) -> String {
    let mut out = String::with_capacity(fast_hpp.len() + trace_hpp.len() + 8192);
    out.push_str("// Generated by neo-sim rust_bindgen (dual FastSim + TraceSim C-ABI)\n");
    out.push_str(&strip_pragma_once(fast_hpp));
    out.push('\n');
    out.push_str(&strip_pragma_once(trace_hpp));
    out.push_str("\n\nnamespace neo_abi {\n\n");

    out.push_str(
        r#"template <uint32_t W>
inline neo_sim::storage_t<W> read_from_words(const uint64_t* words, uint32_t num_words) noexcept {
  if constexpr (W <= 64) {
    uint64_t v = (num_words > 0) ? words[0] : 0ULL;
    return neo_sim::mask<W>(static_cast<neo_sim::storage_t<W>>(v));
  } else if constexpr (W <= 128) {
    uint64_t lo = (num_words > 0) ? words[0] : 0ULL;
    uint64_t hi = (num_words > 1) ? words[1] : 0ULL;
    return neo_sim::mask<W>(neo_sim::make_u128(hi, lo));
  } else {
    neo_sim::BitVec<W> r{};
    size_t n = (num_words < neo_sim::BitVec<W>::NW) ? num_words : neo_sim::BitVec<W>::NW;
    for (size_t i = 0; i < n; ++i) r.w[i] = words[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
inline void write_to_words(neo_sim::storage_t<W> val, uint64_t* words, uint32_t num_words) noexcept {
  for (uint32_t i = 0; i < num_words; ++i) words[i] = 0ULL;
  if constexpr (W <= 64) {
    if (num_words > 0) words[0] = static_cast<uint64_t>(val);
  } else if constexpr (W <= 128) {
    neo_sim::u128_t v = static_cast<neo_sim::u128_t>(val);
    if (num_words > 0) words[0] = static_cast<uint64_t>(v);
    if (num_words > 1) words[1] = static_cast<uint64_t>(v >> 64);
  } else {
    size_t n = (num_words < neo_sim::BitVec<W>::NW) ? num_words : neo_sim::BitVec<W>::NW;
    for (size_t i = 0; i < n; ++i) words[i] = val.w[i];
  }
}

template <typename SimT>
inline void set_port_impl(SimT& sim, uint32_t port_idx, const uint64_t* words, uint32_t num_words) noexcept {
  switch (port_idx) {
"#,
    );

    for p in inputs {
        let _ = writeln!(
            out,
            "    case {}: sim.{} = read_from_words<{}>(words, num_words); break;",
            p.index, p.cpp_member, p.width
        );
    }
    out.push_str(
        r#"    default: break;
  }
}

template <typename SimT>
inline void get_port_impl(const SimT& sim, uint32_t port_idx, uint64_t* words, uint32_t num_words) noexcept {
  switch (port_idx) {
"#,
    );

    for p in outputs {
        let _ = writeln!(
            out,
            "    case {}: write_to_words<{}>(sim.{}, words, num_words); break;",
            p.index, p.width, p.cpp_member
        );
    }
    out.push_str(
        r#"    default: break;
  }
}

template <typename SimT>
inline void step_impl(SimT& sim, uint32_t clk_idx) noexcept {
  switch (clk_idx) {
"#,
    );

    for (idx, clk) in flat.clocks.iter().enumerate() {
        let cname = cpp_ident(&clk.name);
        let _ = writeln!(out, "    case {idx}: sim.step_{cname}(); break;");
    }
    out.push_str(
        r#"    default: break;
  }
}

template <typename SimT>
inline void step_reset_impl(SimT& sim, uint32_t clk_idx) noexcept {
  switch (clk_idx) {
"#,
    );

    for (idx, clk) in flat.clocks.iter().enumerate() {
        let cname = cpp_ident(&clk.name);
        if clk.reset_port_name.is_some() {
            let _ = writeln!(out, "    case {idx}: sim.step_{cname}_reset(); break;");
        } else {
            let _ = writeln!(out, "    case {idx}: sim.step_{cname}(); break;");
        }
    }
    out.push_str(
        r#"    default: break;
  }
}

template <typename SimT>
inline void step_checked_impl(SimT& sim, uint32_t clk_idx) noexcept {
  switch (clk_idx) {
"#,
    );

    for (idx, clk) in flat.clocks.iter().enumerate() {
        let cname = cpp_ident(&clk.name);
        if clk.reset_port_name.is_some() {
            let _ = writeln!(out, "    case {idx}: sim.step_{cname}_checked(); break;");
        } else {
            let _ = writeln!(out, "    case {idx}: sim.step_{cname}(); break;");
        }
    }
    out.push_str(
        r#"    default: break;
  }
}

} // namespace neo_abi

extern "C" {

void* neo_sim_new() {
  auto* sim = new FastSim();
  sim->neo_capture_assertions = true;
  return sim;
}

void neo_sim_free(void* handle) {
  delete static_cast<FastSim*>(handle);
}

void neo_sim_set_port(void* handle, uint32_t port_idx, const uint64_t* words, uint32_t num_words) {
  auto* sim = static_cast<FastSim*>(handle);
  neo_abi::set_port_impl(*sim, port_idx, words, num_words);
  sim->eval_comb();
}

void neo_sim_get_port(const void* handle, uint32_t port_idx, uint64_t* words, uint32_t num_words) {
  const auto* sim = static_cast<const FastSim*>(handle);
  neo_abi::get_port_impl(*sim, port_idx, words, num_words);
}

void neo_sim_eval_comb(void* handle) {
  static_cast<FastSim*>(handle)->eval_comb();
}

void neo_sim_step(void* handle, uint32_t clk_idx) {
  neo_abi::step_impl(*static_cast<FastSim*>(handle), clk_idx);
}

void neo_sim_step_reset(void* handle, uint32_t clk_idx) {
  neo_abi::step_reset_impl(*static_cast<FastSim*>(handle), clk_idx);
}

void neo_sim_step_checked(void* handle, uint32_t clk_idx) {
  neo_abi::step_checked_impl(*static_cast<FastSim*>(handle), clk_idx);
}

int neo_sim_replay_trace(
    const uint8_t* ops_kind,
    const uint32_t* ops_target,
    const uint32_t* ops_word_off,
    const uint32_t* ops_word_len,
    uint64_t num_ops,
    const uint64_t* words_pool,
    const char* neowave_path,
    const char* vcd_path) {
  TraceSim sim;
  sim.neo_capture_assertions = true;
  bool want_nw = (neowave_path != nullptr && neowave_path[0] != '\0');
  bool want_vcd = (vcd_path != nullptr && vcd_path[0] != '\0');
  if (want_nw && !sim.open_neowave(neowave_path)) return 1;
  if (want_vcd && !sim.open_vcd(vcd_path)) {
    sim.close_neowave();
    return 2;
  }
  for (uint64_t i = 0; i < num_ops; ++i) {
    uint8_t kind = ops_kind[i];
    uint32_t target = ops_target[i];
    switch (kind) {
      case 0: // SetPort
        neo_abi::set_port_impl(sim, target, words_pool + ops_word_off[i], ops_word_len[i]);
        sim.eval_comb();
        break;
      case 1: // Step
        neo_abi::step_impl(sim, target);
        break;
      case 2: // Reset
        neo_abi::step_reset_impl(sim, target);
        break;
      case 3: // StepChecked
        neo_abi::step_checked_impl(sim, target);
        break;
      case 4: // EvalComb
        sim.eval_comb();
        break;
      default:
        break;
    }
  }
  sim.close_neowave();
  sim.close_vcd();
  return 0;
}

} // extern "C"
"#,
    );

    // Keep the step ABI unchanged for existing generated bindings.
    if !flat.assertions.is_empty() {
        out.push_str(
            r#"
extern "C" const char* neo_sim_take_assertion(void* handle) {
  auto* sim = static_cast<FastSim*>(handle);
  const char* message = sim->neo_assertion_failure;
  sim->neo_assertion_failure = nullptr;
  return message;
}
"#,
        );
    }
    out
}

/// Checks if `ty` is Neo's built-in `Option(T)` union (`Invalid = 0`, `Valid(T) = 1`).
fn as_neo_option(ty: &HwType) -> Option<&HwType> {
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

struct TypeRegistry {
    rt: String,
    vis: String,
    named_types: Vec<(HwType, String)>,
    used_names: HashSet<String>,
    defs: Vec<String>,
}

impl TypeRegistry {
    fn new(rt: &str, vis: &str, reserved: &[String]) -> Self {
        let mut used_names: HashSet<String> = [
            "bool",
            "u8",
            "u16",
            "u32",
            "u64",
            "u128",
            "i8",
            "i16",
            "i32",
            "i64",
            "i128",
            "BitBuf",
            "HwOption",
            "WideBits",
            "WideInt",
            "WaveConfig",
            "SimRuntime",
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect();
        for r in reserved {
            used_names.insert(r.clone());
        }
        Self {
            rt: rt.to_string(),
            vis: vis.to_string(),
            named_types: Vec::new(),
            used_names,
            defs: Vec::new(),
        }
    }

    fn find_named(&self, ty: &HwType) -> Option<String> {
        self.named_types
            .iter()
            .find(|(t, _)| t == ty)
            .map(|(_, n)| n.clone())
    }

    fn alloc_name(&mut self, raw: &str) -> String {
        let base = rust_type_ident(raw);
        if !self.used_names.contains(&base) {
            self.used_names.insert(base.clone());
            return base;
        }
        let mut idx = 2usize;
        loop {
            let cand = format!("{base}_{idx}");
            if !self.used_names.contains(&cand) {
                self.used_names.insert(cand.clone());
                return cand;
            }
            idx += 1;
        }
    }

    /// Ensures all named Rust types inside `ty` are emitted and returns the Rust type path string.
    fn rust_type(&mut self, ty: &HwType) -> String {
        if let Some(inner) = as_neo_option(ty) {
            let inner_rs = self.rust_type(inner);
            return format!("{}::HwOption<{inner_rs}>", self.rt);
        }
        match ty {
            HwType::Clock => "bool".to_string(),
            HwType::Bits { width } => match *width {
                0..=1 => "bool".to_string(),
                2..=8 => "u8".to_string(),
                9..=16 => "u16".to_string(),
                17..=32 => "u32".to_string(),
                33..=64 => "u64".to_string(),
                65..=128 => "u128".to_string(),
                w => format!("{}::WideBits<{w}>", self.rt),
            },
            HwType::Int { width } => match *width {
                0..=8 => "i8".to_string(),
                9..=16 => "i16".to_string(),
                17..=32 => "i32".to_string(),
                33..=64 => "i64".to_string(),
                65..=128 => "i128".to_string(),
                w => format!("{}::WideInt<{w}>", self.rt),
            },
            HwType::Tuple { elements } => {
                let parts: Vec<String> = elements.iter().map(|e| self.rust_type(e)).collect();
                if parts.len() == 1 {
                    format!("({},)", parts[0])
                } else {
                    format!("({})", parts.join(", "))
                }
            }
            HwType::Array { element, length } => {
                let elem_rs = self.rust_type(element);
                format!("[{elem_rs}; {length}]")
            }
            HwType::Enum {
                name,
                width,
                variants,
            } => {
                if let Some(existing) = self.find_named(ty) {
                    return existing;
                }
                let ty_name = self.alloc_name(name);
                self.named_types.push((ty.clone(), ty_name.clone()));

                let vis = self.vis.clone();
                let rt = self.rt.clone();
                let mut code = String::new();
                let _ = writeln!(code, "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]");
                let _ = writeln!(code, "{vis} enum {ty_name} {{");
                for v in variants {
                    let vname = rust_type_ident(&v.name);
                    let _ = writeln!(code, "    {vname},");
                }
                let _ = writeln!(code, "}}");
                let _ = writeln!(code, "impl {ty_name} {{");
                let _ = writeln!(code, "    {vis} const WIDTH: u32 = {width};");
                let _ = writeln!(
                    code,
                    "    {vis} fn pack_into(&self, buf: &mut {rt}::BitBuf, lo: u32) {{"
                );
                let _ = writeln!(code, "        let raw: u64 = match self {{");
                for v in variants {
                    let vname = rust_type_ident(&v.name);
                    let _ = writeln!(code, "            Self::{vname} => {}u64,", v.value);
                }
                let _ = writeln!(code, "        }};");
                let _ = writeln!(code, "        buf.set_u64(lo, {width}, raw);");
                let _ = writeln!(code, "    }}");
                let _ = writeln!(
                    code,
                    "    {vis} fn unpack_from(buf: &{rt}::BitBuf, lo: u32) -> Self {{"
                );
                let _ = writeln!(code, "        match buf.get_u64(lo, {width}) {{");
                for v in variants {
                    let vname = rust_type_ident(&v.name);
                    let _ = writeln!(code, "            {}u64 => Self::{vname},", v.value);
                }
                let _ = writeln!(
                    code,
                    "            other => panic!(\"invalid enum discriminant {{other}} for `{ty_name}`\"),"
                );
                let _ = writeln!(code, "        }}");
                let _ = writeln!(code, "    }}");
                let _ = writeln!(code, "}}");
                self.defs.push(code);
                ty_name
            }
            HwType::Struct { name, fields } => {
                if let Some(existing) = self.find_named(ty) {
                    return existing;
                }
                // First emit field types so nested definitions come first.
                let field_rs_types: Vec<String> =
                    fields.iter().map(|f| self.rust_type(&f.ty)).collect();
                let ty_name = self.alloc_name(name);
                self.named_types.push((ty.clone(), ty_name.clone()));

                let vis = self.vis.clone();
                let rt = self.rt.clone();
                let total_w = ty.width();
                let mut code = String::new();
                let _ = writeln!(code, "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]");
                let _ = writeln!(code, "{vis} struct {ty_name} {{");
                for (f, fty) in fields.iter().zip(&field_rs_types) {
                    let fname = rust_field_ident(&f.name);
                    let _ = writeln!(code, "    {vis} {fname}: {fty},");
                }
                let _ = writeln!(code, "}}");
                let _ = writeln!(code, "impl {ty_name} {{");
                let _ = writeln!(code, "    {vis} const WIDTH: u32 = {total_w};");
                let _ = writeln!(
                    code,
                    "    {vis} fn pack_into(&self, buf: &mut {rt}::BitBuf, lo: u32) {{"
                );
                let mut off = 0u32;
                for f in fields {
                    let fname = rust_field_ident(&f.name);
                    let fw = f.ty.width();
                    let stmt = self.emit_pack_expr(
                        &format!("self.{fname}"),
                        &f.ty,
                        &format!("lo + {off}"),
                    );
                    let _ = writeln!(code, "        {stmt}");
                    off += fw;
                }
                let _ = writeln!(code, "    }}");
                let _ = writeln!(
                    code,
                    "    {vis} fn unpack_from(buf: &{rt}::BitBuf, lo: u32) -> Self {{"
                );
                let _ = writeln!(code, "        Self {{");
                let mut off = 0u32;
                for f in fields {
                    let fname = rust_field_ident(&f.name);
                    let fw = f.ty.width();
                    let expr = self.emit_unpack_expr(&f.ty, &format!("lo + {off}"));
                    let _ = writeln!(code, "            {fname}: {expr},");
                    off += fw;
                }
                let _ = writeln!(code, "        }}");
                let _ = writeln!(code, "    }}");
                let _ = writeln!(code, "}}");
                self.defs.push(code);
                ty_name
            }
            HwType::Union {
                name,
                tag_width,
                data_width,
                variants,
            } => {
                if let Some(existing) = self.find_named(ty) {
                    return existing;
                }
                let payload_rs: Vec<Option<String>> = variants
                    .iter()
                    .map(|v| v.payload.as_ref().map(|p| self.rust_type(p)))
                    .collect();
                let ty_name = self.alloc_name(name);
                self.named_types.push((ty.clone(), ty_name.clone()));

                let vis = self.vis.clone();
                let rt = self.rt.clone();
                let total_w = tag_width + data_width;
                let mut code = String::new();
                let _ = writeln!(code, "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]");
                let _ = writeln!(code, "{vis} enum {ty_name} {{");
                for (v, prs) in variants.iter().zip(&payload_rs) {
                    let vname = rust_type_ident(&v.name);
                    match prs {
                        Some(p) => {
                            let _ = writeln!(code, "    {vname}({p}),");
                        }
                        None => {
                            let _ = writeln!(code, "    {vname},");
                        }
                    }
                }
                let _ = writeln!(code, "}}");
                let _ = writeln!(code, "impl {ty_name} {{");
                let _ = writeln!(code, "    {vis} const WIDTH: u32 = {total_w};");
                let _ = writeln!(
                    code,
                    "    {vis} fn pack_into(&self, buf: &mut {rt}::BitBuf, lo: u32) {{"
                );
                let _ = writeln!(code, "        buf.zero_range(lo, {total_w});");
                let _ = writeln!(code, "        match *self {{");
                for v in variants {
                    let vname = rust_type_ident(&v.name);
                    if let Some(ref pty) = v.payload {
                        let pack_p = self.emit_pack_expr("v", pty, &format!("lo + {tag_width}"));
                        let _ = writeln!(
                            code,
                            "            Self::{vname}(v) => {{ buf.set_u64(lo, {tag_width}, {}u64); {pack_p} }}",
                            v.tag
                        );
                    } else {
                        let _ = writeln!(
                            code,
                            "            Self::{vname} => {{ buf.set_u64(lo, {tag_width}, {}u64); }}",
                            v.tag
                        );
                    }
                }
                let _ = writeln!(code, "        }}");
                let _ = writeln!(code, "    }}");
                let _ = writeln!(
                    code,
                    "    {vis} fn unpack_from(buf: &{rt}::BitBuf, lo: u32) -> Self {{"
                );
                let _ = writeln!(code, "        match buf.get_u64(lo, {tag_width}) {{");
                for v in variants {
                    let vname = rust_type_ident(&v.name);
                    if let Some(ref pty) = v.payload {
                        let unp = self.emit_unpack_expr(pty, &format!("lo + {tag_width}"));
                        let _ = writeln!(code, "            {}u64 => Self::{vname}({unp}),", v.tag);
                    } else {
                        let _ = writeln!(code, "            {}u64 => Self::{vname},", v.tag);
                    }
                }
                let _ = writeln!(
                    code,
                    "            other => panic!(\"invalid union tag {{other}} for `{ty_name}`\"),"
                );
                let _ = writeln!(code, "        }}");
                let _ = writeln!(code, "    }}");
                let _ = writeln!(code, "}}");
                self.defs.push(code);
                ty_name
            }
        }
    }

    fn emit_pack_expr(&mut self, val_expr: &str, ty: &HwType, lo_expr: &str) -> String {
        if let Some(inner) = as_neo_option(ty) {
            let total_w = ty.width();
            let inner_pack = self.emit_pack_expr("v", inner, &format!("({lo_expr}) + 1"));
            return format!(
                "{{ buf.zero_range({lo_expr}, {total_w}); match {val_expr} {{ {rt}::HwOption::Invalid => {{ buf.set_u64({lo_expr}, 1, 0); }} {rt}::HwOption::Valid(v) => {{ buf.set_u64({lo_expr}, 1, 1); {inner_pack} }} }} }}",
                rt = self.rt
            );
        }
        match ty {
            HwType::Clock | HwType::Bits { width: 0..=1 } => {
                format!("buf.set_u64({lo_expr}, 1, if {val_expr} {{ 1 }} else {{ 0 }});")
            }
            HwType::Bits { width } if *width <= 64 => {
                format!("buf.set_u64({lo_expr}, {width}, ({val_expr}) as u64);")
            }
            HwType::Bits { width } if *width <= 128 => {
                format!("buf.set_u128({lo_expr}, {width}, ({val_expr}) as u128);")
            }
            HwType::Bits { .. } => {
                format!("({val_expr}).pack_into(buf, {lo_expr});")
            }
            HwType::Int { width } if *width <= 64 => {
                format!("buf.set_i64({lo_expr}, {width}, ({val_expr}) as i64);")
            }
            HwType::Int { width } if *width <= 128 => {
                format!("buf.set_i128({lo_expr}, {width}, ({val_expr}) as i128);")
            }
            HwType::Int { .. } => {
                format!("({val_expr}).pack_into(buf, {lo_expr});")
            }
            HwType::Enum { .. } | HwType::Struct { .. } | HwType::Union { .. } => {
                format!("({val_expr}).pack_into(buf, {lo_expr});")
            }
            HwType::Tuple { elements } => {
                let mut s = format!("{{ let _tup = {val_expr}; ");
                let mut off = 0u32;
                for (i, elem) in elements.iter().enumerate() {
                    let ew = elem.width();
                    let sub = self.emit_pack_expr(
                        &format!("_tup.{i}"),
                        elem,
                        &format!("({lo_expr}) + {off}"),
                    );
                    s.push_str(&sub);
                    s.push(' ');
                    off += ew;
                }
                s.push('}');
                s
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                let sub = self.emit_pack_expr(
                    "_el",
                    element,
                    &format!("({lo_expr}) + (_idx as u32) * {ew}"),
                );
                format!(
                    "{{ for (_idx, &_el) in ({val_expr}).iter().take({length}usize).enumerate() {{ {sub} }} }}"
                )
            }
        }
    }

    fn emit_unpack_expr(&mut self, ty: &HwType, lo_expr: &str) -> String {
        if let Some(inner) = as_neo_option(ty) {
            let inner_unp = self.emit_unpack_expr(inner, &format!("({lo_expr}) + 1"));
            return format!(
                "if buf.get_u64({lo_expr}, 1) == 0 {{ {rt}::HwOption::Invalid }} else {{ {rt}::HwOption::Valid({inner_unp}) }}",
                rt = self.rt
            );
        }
        match ty {
            HwType::Clock | HwType::Bits { width: 0..=1 } => {
                format!("(buf.get_u64({lo_expr}, 1) != 0)")
            }
            HwType::Bits { width } => match *width {
                2..=8 => format!("(buf.get_u64({lo_expr}, {width}) as u8)"),
                9..=16 => format!("(buf.get_u64({lo_expr}, {width}) as u16)"),
                17..=32 => format!("(buf.get_u64({lo_expr}, {width}) as u32)"),
                33..=64 => format!("buf.get_u64({lo_expr}, {width})"),
                65..=128 => format!("buf.get_u128({lo_expr}, {width})"),
                w => format!("{}::WideBits::<{w}>::unpack_from(buf, {lo_expr})", self.rt),
            },
            HwType::Int { width } => match *width {
                0..=8 => format!("(buf.get_i64({lo_expr}, {width}) as i8)"),
                9..=16 => format!("(buf.get_i64({lo_expr}, {width}) as i16)"),
                17..=32 => format!("(buf.get_i64({lo_expr}, {width}) as i32)"),
                33..=64 => format!("buf.get_i64({lo_expr}, {width})"),
                65..=128 => format!("buf.get_i128({lo_expr}, {width})"),
                w => format!("{}::WideInt::<{w}>::unpack_from(buf, {lo_expr})", self.rt),
            },
            HwType::Enum { .. } | HwType::Struct { .. } | HwType::Union { .. } => {
                let ty_name = self.rust_type(ty);
                format!("{ty_name}::unpack_from(buf, {lo_expr})")
            }
            HwType::Tuple { elements } => {
                let mut parts = Vec::with_capacity(elements.len());
                let mut off = 0u32;
                for elem in elements {
                    let ew = elem.width();
                    parts.push(self.emit_unpack_expr(elem, &format!("({lo_expr}) + {off}")));
                    off += ew;
                }
                if parts.len() == 1 {
                    format!("({},)", parts[0])
                } else {
                    format!("({})", parts.join(", "))
                }
            }
            HwType::Array { element, length } => {
                let ew = element.width();
                let sub =
                    self.emit_unpack_expr(element, &format!("({lo_expr}) + (_idx as u32) * {ew}"));
                format!("::core::array::from_fn::<_, {length}usize, _>(|_idx| {sub})")
            }
        }
    }
}

fn emit_rust_code(
    flat: &FlatDesign,
    inputs: &[AbiPort],
    outputs: &[AbiPort],
    cpp_source: &str,
    options: &RustBindgenOptions,
) -> (String, String) {
    let rt = &options.runtime_crate;
    let vis = &options.visibility;
    let dut_name = format!("{}Dut", rust_type_ident(&flat.top_name));
    let builder_name = format!("{dut_name}Builder");

    let mut reg = TypeRegistry::new(rt, vis, &[dut_name.clone(), builder_name.clone()]);

    let input_rs_types: Vec<String> = inputs.iter().map(|p| reg.rust_type(&p.hw_type)).collect();
    let output_rs_types: Vec<String> = outputs.iter().map(|p| reg.rust_type(&p.hw_type)).collect();

    let mut out = String::with_capacity(16 * 1024 + cpp_source.len());
    let _ = writeln!(
        out,
        "// Generated by neo-sim rust_bindgen for top module `{}`",
        flat.top_name
    );
    let _ = writeln!(
        out,
        "#[allow(dead_code, non_camel_case_types, non_snake_case, unused_imports, clippy::all)]"
    );
    let _ = writeln!(
        out,
        "const __NEO_SIM_CPP_SOURCE_{}: &str = r#####\"{cpp_source}\"#####;",
        flat.top_name.to_uppercase()
    );
    out.push('\n');

    // Emit all generated hardware types (enums, structs, tagged unions).
    for def in &reg.defs {
        out.push_str(def);
        out.push('\n');
    }

    // Emit Builder struct for ergonomic configuration.
    let _ = writeln!(out, "{vis} struct {builder_name} {{");
    let _ = writeln!(out, "    config: {rt}::WaveConfig,");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "impl {builder_name} {{");
    let _ = writeln!(
        out,
        "    {vis} fn wave_on_failure(mut self) -> Self {{ self.config.mode = {rt}::WaveMode::OnFailure; self }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn always_wave(mut self) -> Self {{ self.config.mode = {rt}::WaveMode::Always; self }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn never_wave(mut self) -> Self {{ self.config.mode = {rt}::WaveMode::Never; self }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn also_vcd(mut self, yes: bool) -> Self {{ self.config.also_vcd = yes; self }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn wave_dir(mut self, dir: impl Into<::std::path::PathBuf>) -> Self {{ self.config.output_dir = Some(dir.into()); self }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn test_name(mut self, name: impl Into<String>) -> Self {{ self.config.test_name = Some(name.into()); self }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn build(self) -> {dut_name} {{ {dut_name}::with_config(self.config) }}"
    );
    let _ = writeln!(out, "}}\n");

    // Emit DUT struct wrapping `neo_test::SimRuntime`.
    let _ = writeln!(out, "{vis} struct {dut_name} {{");
    let _ = writeln!(out, "    rt: {rt}::SimRuntime,");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "impl {dut_name} {{");
    let _ = writeln!(out, "    fn sim_lib() -> &'static {rt}::SimLibrary {{");
    let _ = writeln!(
        out,
        "        static LIB: ::std::sync::OnceLock<{rt}::SimLibrary> = ::std::sync::OnceLock::new();"
    );
    let _ = writeln!(
        out,
        "        LIB.get_or_init(|| {rt}::SimLibrary::compile_and_load(\"{}\", __NEO_SIM_CPP_SOURCE_{}).expect(\"failed to compile neo-sim C++20 shared library\"))",
        flat.top_name,
        flat.top_name.to_uppercase()
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    {vis} fn new() -> Self {{");
    let _ = writeln!(
        out,
        "        Self::with_config({rt}::WaveConfig::default())"
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    {vis} fn builder() -> {builder_name} {{");
    let _ = writeln!(
        out,
        "        {builder_name} {{ config: {rt}::WaveConfig::default() }}"
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(
        out,
        "    {vis} fn with_config(config: {rt}::WaveConfig) -> Self {{"
    );
    let _ = writeln!(
        out,
        "        Self {{ rt: {rt}::SimRuntime::new(Self::sim_lib(), \"{}\", config) }}",
        flat.top_name
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(
        out,
        "    {vis} fn cycle(&self) -> u64 {{ self.rt.cycle() }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn eval_comb(&mut self) -> &mut Self {{ self.rt.eval_comb(); self }}"
    );

    // Typed input setters
    for (p, rty) in inputs.iter().zip(&input_rs_types) {
        let method = format!("set_{}", rust_method_suffix(&p.name));
        let pack_stmt = reg.emit_pack_expr("val", &p.hw_type, "0");
        let _ = writeln!(
            out,
            "    {vis} fn {method}(&mut self, val: {rty}) -> &mut Self {{"
        );
        let _ = writeln!(
            out,
            "        let mut _buf = {rt}::BitBuf::zeroed({});",
            p.width
        );
        let _ = writeln!(out, "        let buf = &mut _buf;");
        let _ = writeln!(out, "        {pack_stmt}");
        let _ = writeln!(out, "        self.rt.set_port({}, &_buf);", p.index);
        let _ = writeln!(out, "        self");
        let _ = writeln!(out, "    }}");
    }

    // Compute non-colliding output getter names deterministically in two passes.
    let mut used_methods: HashSet<String> = [
        "sim_lib",
        "new",
        "builder",
        "with_config",
        "cycle",
        "eval_comb",
        "save_neowave",
        "save_vcd",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    for clk in &flat.clocks {
        let suffix = rust_method_suffix(&clk.name);
        used_methods.insert(format!("step_{suffix}"));
        used_methods.insert(format!("step_{suffix}_reset"));
        used_methods.insert(format!("step_{suffix}_checked"));
    }
    if flat.clocks.len() == 1 {
        used_methods.insert("step".to_string());
        used_methods.insert("step_n".to_string());
        used_methods.insert("reset".to_string());
    }
    for p in inputs {
        used_methods.insert(format!("set_{}", rust_method_suffix(&p.name)));
    }
    let mut output_method_names: Vec<Option<String>> = vec![None; outputs.len()];
    for (i, p) in outputs.iter().enumerate() {
        let cand = rust_field_ident(&p.name);
        if used_methods.insert(cand.clone()) {
            output_method_names[i] = Some(cand);
        }
    }
    for (i, p) in outputs.iter().enumerate() {
        if output_method_names[i].is_none() {
            let raw = rust_method_suffix(&p.name);
            let mut cand = format!("{raw}_out");
            if !used_methods.insert(cand.clone()) {
                let mut idx = 2usize;
                loop {
                    let next = format!("{raw}_out_{idx}");
                    if used_methods.insert(next.clone()) {
                        cand = next;
                        break;
                    }
                    idx += 1;
                }
            }
            output_method_names[i] = Some(cand);
        }
    }

    // Typed output getters
    for ((p, rty), method) in outputs
        .iter()
        .zip(&output_rs_types)
        .zip(&output_method_names)
    {
        let method = method
            .as_deref()
            .expect("every output getter method assigned");
        let unpack_expr = reg.emit_unpack_expr(&p.hw_type, "0");
        let _ = writeln!(out, "    {vis} fn {method}(&self) -> {rty} {{");
        let _ = writeln!(
            out,
            "        let _buf = self.rt.get_port({}, {});",
            p.index, p.width
        );
        let _ = writeln!(out, "        let buf = &_buf;");
        let _ = writeln!(out, "        {unpack_expr}");
        let _ = writeln!(out, "    }}");
    }

    // Per-clock stepping methods
    for (idx, clk) in flat.clocks.iter().enumerate() {
        let suffix = rust_method_suffix(&clk.name);
        let _ = writeln!(
            out,
            "    {vis} fn step_{suffix}(&mut self) -> &mut Self {{ self.rt.step({idx}); self }}"
        );
        let _ = writeln!(
            out,
            "    {vis} fn step_{suffix}_reset(&mut self) -> &mut Self {{ self.rt.step_reset({idx}); self }}"
        );
        let _ = writeln!(
            out,
            "    {vis} fn step_{suffix}_checked(&mut self) -> &mut Self {{ self.rt.step_checked({idx}); self }}"
        );
    }

    // Single-clock ergonomic aliases
    if flat.clocks.len() == 1 {
        let _ = writeln!(
            out,
            "    {vis} fn step(&mut self) -> &mut Self {{ self.rt.step_checked(0); self }}"
        );
        let _ = writeln!(
            out,
            "    {vis} fn step_n(&mut self, n: usize) -> &mut Self {{ for _ in 0..n {{ self.rt.step_checked(0); }} self }}"
        );
        let _ = writeln!(
            out,
            "    {vis} fn reset(&mut self, cycles: usize) -> &mut Self {{ for _ in 0..cycles {{ self.rt.step_reset(0); }} self }}"
        );
    }

    // Explicit waveform export methods
    let _ = writeln!(
        out,
        "    {vis} fn save_neowave(&self, path: impl AsRef<::std::path::Path>) -> Result<(), String> {{ self.rt.export_neowave(path.as_ref()) }}"
    );
    let _ = writeln!(
        out,
        "    {vis} fn save_vcd(&self, path: impl AsRef<::std::path::Path>) -> Result<(), String> {{ self.rt.export_vcd(path.as_ref()) }}"
    );
    let _ = writeln!(out, "}}\n");

    (dut_name, out)
}

fn rust_type_ident(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len() + 2);
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if i == 0 && ch.is_ascii_digit() {
                s.push('_');
            }
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    if s.is_empty() {
        s.push_str("HwType");
    }
    if is_rust_keyword(&s) {
        format!("{s}_")
    } else {
        s
    }
}

fn rust_field_ident(raw: &str) -> String {
    let s = sanitize_rust_raw(raw);
    if matches!(s.as_str(), "self" | "Self" | "super" | "crate" | "_") {
        format!("{s}_")
    } else if is_rust_keyword(&s) {
        format!("r#{s}")
    } else {
        s
    }
}

fn rust_method_suffix(raw: &str) -> String {
    sanitize_rust_raw(raw)
}

fn sanitize_rust_raw(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len() + 2);
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if i == 0 && ch.is_ascii_digit() {
                s.push('_');
            }
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    if s.is_empty() {
        s.push_str("sig");
    }
    s
}

fn is_rust_keyword(s: &str) -> bool {
    matches!(
        s,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_ir::{
        BitConst, ClockEdge, Expr, IR_SCHEMA_VERSION, IrAssign, IrModule, IrPort, IrSeqBlock,
        IrSignal, LValue, ModuleId, SignalId, SignalKind, Stmt,
    };
    use std::collections::BTreeMap;

    fn make_design_with_outputs(clock_names: &[&str], out_names: &[&str]) -> IrDesign {
        let mut ports = Vec::new();
        let mut signals = Vec::new();
        let mut seq_blocks = Vec::new();
        let mut assigns = Vec::new();
        let mut next_id = 0u32;

        let mut first_reg = None;
        for &cname in clock_names {
            let clk_id = SignalId(next_id);
            next_id += 1;
            let reg_id = SignalId(next_id);
            next_id += 1;
            if first_reg.is_none() {
                first_reg = Some(reg_id);
            }
            ports.push(IrPort {
                signal: clk_id,
                name: cname.to_string(),
                dir: PortDir::Input,
            });
            signals.push(IrSignal {
                id: clk_id,
                name: cname.to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            });
            signals.push(IrSignal {
                id: reg_id,
                name: format!("r_{cname}"),
                kind: SignalKind::Reg,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            });
            seq_blocks.push(IrSeqBlock {
                name: None,
                clock: clk_id,
                edge: ClockEdge::Posedge,
                reset: None,
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: reg_id },
                    rhs: Expr::Const(BitConst::from_u64(1, 8)),
                }],
            });
        }

        for &oname in out_names {
            let oid = SignalId(next_id);
            next_id += 1;
            ports.push(IrPort {
                signal: oid,
                name: oname.to_string(),
                dir: PortDir::Output,
            });
            signals.push(IrSignal {
                id: oid,
                name: oname.to_string(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            });
            assigns.push(IrAssign {
                lhs: LValue::Whole { signal: oid },
                rhs: match first_reg {
                    Some(rid) => Expr::Signal { id: rid, width: 8 },
                    None => Expr::Const(BitConst::from_u64(1, 8)),
                },
            });
        }

        IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            modules: vec![IrModule {
                id: ModuleId(0),
                name: "Top".to_string(),
                source_name: "Top".to_string(),
                is_top: true,
                ports,
                interfaces: vec![],
                signals,
                instances: vec![],
                assigns,
                comb_blocks: vec![],
                seq_blocks,
                properties: vec![],
                implementation: Default::default(),
            }],
            top_modules: vec![ModuleId(0)],
            module_locs: BTreeMap::new(),
            module_timing: BTreeMap::new(),
            module_debug: BTreeMap::new(),
        }
    }

    #[test]
    fn emit_rust_code_avoids_method_collisions_on_output_getters() {
        let design = make_design_with_outputs(
            &["clk"],
            &["cycle", "reset", "step", "cycle_out", "sum"],
        );
        let bindings =
            emit_rust_bindings(&design, &RustBindgenOptions::default()).expect("bindgen");
        let code = &bindings.rust_code;

        assert!(code.contains("pub fn cycle(&self) -> u64"));
        assert!(code.contains("pub fn cycle_out(&self) -> u8"));
        assert!(code.contains("pub fn cycle_out_2(&self) -> u8"));
        assert!(code.contains("pub fn reset_out(&self) -> u8"));
        assert!(code.contains("pub fn step_out(&self) -> u8"));
        assert!(code.contains("pub fn sum(&self) -> u8"));

        // Ensure no duplicate `fn <name>(` inside `impl TopDut`.
        let impl_start = code.find("impl TopDut {").expect("impl TopDut");
        let impl_body = &code[impl_start..];
        let mut seen_fns = HashSet::new();
        for line in impl_body.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed
                .strip_prefix("pub fn ")
                .or_else(|| trimmed.strip_prefix("fn "))
                && let Some((fname, _)) = rest.split_once('(')
            {
                assert!(
                    seen_fns.insert(fname.to_string()),
                    "duplicate method name `{fname}` in impl TopDut"
                );
            }
        }

        // Multi-clock module retains un-suffixed `step` and `reset` output getters.
        let multi = make_design_with_outputs(&["clk_a", "clk_b"], &["step", "reset"]);
        let multi_bindings =
            emit_rust_bindings(&multi, &RustBindgenOptions::default()).expect("multi bindgen");
        assert!(multi_bindings.rust_code.contains("pub fn step(&self) -> u8"));
        assert!(multi_bindings.rust_code.contains("pub fn reset(&self) -> u8"));
    }
}
