//! Typed C++20 testbench header generator (`HwType` -> C++20 types + dual `FastSim`/`TraceSim`).
//!
//! Given a Neo [`IrDesign`], generates a self-contained `.test.hpp` header with:
//! 1. Idiomatic C++20 types for every `Enum`, `Struct`, and tagged `Union` in the design
//!    (`Option(T)` mapped to `std::optional<T>`, `Tuple` to `std::tuple`, `Array` to `std::array`,
//!    and `>128`-bit vectors to `neo_test::WideBits<W>` / `neo_test::WideInt<W>`).
//! 2. A strongly-typed `<TopName>Dut` handle (and `<TopName>DutBuilder`) directly embedding
//!    BOTH a fused `FastSim` (zero tracing overhead on passing runs) and an unfused `TraceSim`
//!    (replayed automatically on test failure to write `.neowave` / `.vcd`), with zero external
//!    dependencies or FFI overhead.

use std::collections::HashSet;
use std::fmt::Write as _;

use neo_ir::IrDesign;

use crate::SimError;
use crate::emit;

use super::model::{
    NamedTypeKind, TestModel, TypeGraph, TypeRef, assign_named_type_idents, assign_output_getters,
    build_dual_sims,
};

/// Options for generating typed C++20 testbench headers.
#[derive(Debug, Clone)]
pub struct CppBindgenOptions {
    /// Optional C++ namespace wrapping generated user types and `<TopName>Dut` (supports nested `a::b`).
    pub namespace: Option<String>,
    /// Embed unfused `TraceSim` and automatic on-failure `.neowave` / `.vcd` replay (default `true`).
    pub include_trace: bool,
    /// Number of Rust worker threads used during C++20 codegen (`0` = auto up to 16).
    pub codegen_threads: usize,
}

impl Default for CppBindgenOptions {
    fn default() -> Self {
        Self {
            namespace: None,
            include_trace: true,
            codegen_threads: 0,
        }
    }
}

/// Generated C++20 testbench header artifact.
#[derive(Debug, Clone)]
pub struct CppBindings {
    pub top_name: String,
    pub dut_class_name: String,
    pub namespace: Option<String>,
    pub header: String,
}

/// Validates a `--cpp-namespace` string (supports nested `a::b` identifiers).
pub fn validate_cpp_namespace(ns: &str) -> Result<(), String> {
    if ns.is_empty() {
        return Err("C++ namespace must not be empty".to_string());
    }
    for seg in ns.split("::") {
        if seg.is_empty() {
            return Err(format!("invalid C++ namespace `{ns}`: empty segment"));
        }
        let mut chars = seg.chars();
        let first = chars.next().expect("non-empty segment");
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(format!(
                "invalid C++ namespace segment `{seg}` in `{ns}`: must start with `[A-Za-z_]`"
            ));
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!(
                "invalid C++ namespace segment `{seg}` in `{ns}`: must contain only `[A-Za-z0-9_]`"
            ));
        }
        if is_cpp20_keyword(seg) {
            return Err(format!(
                "invalid C++ namespace segment `{seg}` in `{ns}`: `{seg}` is a C++20 keyword"
            ));
        }
        if matches!(seg, "neo_sim" | "neo_test" | "std") {
            return Err(format!(
                "invalid C++ namespace segment `{seg}` in `{ns}`: `{seg}` is a reserved namespace"
            ));
        }
    }
    Ok(())
}

/// Generates a complete self-contained C++20 testbench header (`.test.hpp`).
pub fn emit_cpp_bindings(
    design: &IrDesign,
    options: &CppBindgenOptions,
) -> Result<CppBindings, SimError> {
    if let Some(ref ns) = options.namespace {
        validate_cpp_namespace(ns).map_err(SimError::new)?;
    }

    let artifacts = build_dual_sims(design, options.include_trace, options.codegen_threads)?;
    let model = TestModel::from_flat(&artifacts.flat);
    let top_ident = cpp_type_ident(&model.top_name);
    let dut_class_name = format!("{top_ident}Dut");

    let header = emit_cpp_header(
        &model,
        &dut_class_name,
        &artifacts.fast_class_cpp,
        artifacts.trace_class_cpp.as_deref(),
        options,
    );

    Ok(CppBindings {
        top_name: model.top_name,
        dut_class_name,
        namespace: options.namespace.clone(),
        header,
    })
}

#[derive(Default)]
struct CppCodegenCtx {
    tmp_seq: usize,
}

impl CppCodegenCtx {
    fn next_id(&mut self) -> usize {
        let id = self.tmp_seq;
        self.tmp_seq += 1;
        id
    }
}

fn emit_cpp_header(
    model: &TestModel,
    dut_name: &str,
    fast_class_cpp: &str,
    trace_class_cpp: Option<&str>,
    options: &CppBindgenOptions,
) -> String {
    let builder_name = format!("{dut_name}Builder");
    let detail_ns = if options.namespace.is_some() {
        "detail".to_string()
    } else {
        format!("neo_test_detail_{}", cpp_type_ident(&model.top_name))
    };

    let mut reserved: Vec<String> = [
        "bool",
        "uint8_t",
        "uint16_t",
        "uint32_t",
        "uint64_t",
        "int8_t",
        "int16_t",
        "int32_t",
        "int64_t",
        "size_t",
        "std",
        "neo_sim",
        "neo_test",
        "FastSim",
        "TraceSim",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect();
    reserved.push(dut_name.to_string());
    reserved.push(builder_name.clone());
    reserved.push(detail_ns.clone());

    let type_names = assign_named_type_idents(&model.types, &reserved, cpp_type_ident);

    let extra_len = trace_class_cpp.map_or(0, str::len);
    let mut out = String::with_capacity(fast_class_cpp.len() + extra_len + 16 * 1024);

    let _ = writeln!(
        out,
        "// Generated by neo-sim test_bindgen::cpp for top module `{}`",
        model.top_name
    );
    out.push_str("#pragma once\n\n");
    out.push_str(
        r#"#include <algorithm>
#include <array>
#include <bit>
#include <cctype>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <exception>
#include <filesystem>
#include <memory>
#include <optional>
#include <ostream>
#include <sstream>
#include <stdexcept>
#include <string>
#include <string_view>
#include <tuple>
#include <type_traits>
#include <utility>
#include <variant>
#include <vector>
#if defined(__has_include)
#if __has_include(<source_location>)
#include <source_location>
#endif
#endif

"#,
    );

    out.push_str(emit::CPP_RUNTIME_HELPERS);
    out.push('\n');
    if options.include_trace {
        out.push_str(emit::CPP_TRACE_HELPERS);
        out.push('\n');
    }
    out.push_str(CPP_TEST_RUNTIME_HELPERS);
    out.push('\n');

    if let Some(ref ns) = options.namespace {
        let _ = writeln!(out, "namespace {ns} {{\n");
    }

    // Internal FastSim / TraceSim classes and trace-replay dispatchers.
    let _ = writeln!(out, "namespace {detail_ns} {{\n");
    out.push_str(fast_class_cpp);
    out.push('\n');
    if let Some(trace_cpp) = trace_class_cpp {
        out.push_str(trace_cpp);
        out.push('\n');
    }
    emit_sim_dispatchers(model, &mut out);
    let _ = writeln!(out, "}} // namespace {detail_ns}\n");

    // Generated user-facing C++20 hardware types (in topological order).
    emit_cpp_named_types(&model.types, &type_names, &mut out);

    // Bit-packing codecs inside detail_ns (after all user types are complete).
    if !model.types.defs.is_empty() {
        let _ = writeln!(out, "namespace {detail_ns} {{\n");
        emit_cpp_named_codecs(&model.types, &type_names, &detail_ns, &mut out);
        let _ = writeln!(out, "}} // namespace {detail_ns}\n");
    }

    // Builder + DUT classes.
    emit_cpp_dut_classes(
        model,
        dut_name,
        &builder_name,
        &detail_ns,
        &type_names,
        options.include_trace,
        &mut out,
    );

    if let Some(ref ns) = options.namespace {
        let _ = writeln!(out, "}} // namespace {ns}");
    }

    out
}

fn emit_sim_dispatchers(model: &TestModel, out: &mut String) {
    out.push_str(
        "template <typename SimT>\ninline void apply_port(SimT& sim, uint32_t port_idx, const uint64_t* words, uint32_t num_words) noexcept {\n",
    );
    if model.inputs.is_empty() {
        out.push_str("  (void)sim;\n  (void)words;\n  (void)num_words;\n");
    }
    out.push_str("  switch (port_idx) {\n");
    for p in &model.inputs {
        let _ = writeln!(
            out,
            "    case {}: sim.{} = ::neo_test::detail::read_storage<{}>(words, num_words); break;",
            p.index, p.cpp_member, p.width
        );
    }
    out.push_str("    default: break;\n  }\n}\n\n");

    out.push_str(
        "template <typename SimT>\ninline void apply_step(SimT& sim, uint32_t clk_idx) noexcept {\n",
    );
    if model.clocks.is_empty() {
        out.push_str("  (void)sim;\n");
    }
    out.push_str("  switch (clk_idx) {\n");
    for clk in &model.clocks {
        let _ = writeln!(
            out,
            "    case {}: sim.step_{}(); break;",
            clk.index, clk.cpp_ident
        );
    }
    out.push_str("    default: break;\n  }\n}\n\n");

    out.push_str(
        "template <typename SimT>\ninline void apply_step_reset(SimT& sim, uint32_t clk_idx) noexcept {\n",
    );
    if model.clocks.is_empty() {
        out.push_str("  (void)sim;\n");
    }
    out.push_str("  switch (clk_idx) {\n");
    for clk in &model.clocks {
        if clk.has_reset {
            let _ = writeln!(
                out,
                "    case {}: sim.step_{}_reset(); break;",
                clk.index, clk.cpp_ident
            );
        } else {
            let _ = writeln!(
                out,
                "    case {}: sim.step_{}(); break;",
                clk.index, clk.cpp_ident
            );
        }
    }
    out.push_str("    default: break;\n  }\n}\n\n");

    out.push_str(
        "template <typename SimT>\ninline void apply_step_checked(SimT& sim, uint32_t clk_idx) noexcept {\n",
    );
    if model.clocks.is_empty() {
        out.push_str("  (void)sim;\n");
    }
    out.push_str("  switch (clk_idx) {\n");
    for clk in &model.clocks {
        if clk.has_reset {
            let _ = writeln!(
                out,
                "    case {}: sim.step_{}_checked(); break;",
                clk.index, clk.cpp_ident
            );
        } else {
            let _ = writeln!(
                out,
                "    case {}: sim.step_{}(); break;",
                clk.index, clk.cpp_ident
            );
        }
    }
    out.push_str("    default: break;\n  }\n}\n\n");
}

fn cpp_type_str(ty: &TypeRef, type_names: &[String]) -> String {
    match ty {
        TypeRef::ZeroWidth | TypeRef::Bool => "bool".to_string(),
        TypeRef::Unsigned { width } => match *width {
            0..=1 => "bool".to_string(),
            2..=8 => "uint8_t".to_string(),
            9..=16 => "uint16_t".to_string(),
            17..=32 => "uint32_t".to_string(),
            33..=64 => "uint64_t".to_string(),
            _ => "::neo_sim::u128_t".to_string(),
        },
        TypeRef::Signed { width } => match *width {
            0..=8 => "int8_t".to_string(),
            9..=16 => "int16_t".to_string(),
            17..=32 => "int32_t".to_string(),
            33..=64 => "int64_t".to_string(),
            _ => "::neo_sim::i128_t".to_string(),
        },
        TypeRef::WideUnsigned { width } => format!("::neo_test::WideBits<{width}>"),
        TypeRef::WideSigned { width } => format!("::neo_test::WideInt<{width}>"),
        TypeRef::Option { inner, .. } => {
            format!("::std::optional<{}>", cpp_type_str(inner, type_names))
        }
        TypeRef::Tuple { elements, .. } => {
            let parts: Vec<String> = elements
                .iter()
                .map(|e| cpp_type_str(&e.ty, type_names))
                .collect();
            format!("::std::tuple<{}>", parts.join(", "))
        }
        TypeRef::Array {
            element, length, ..
        } => {
            let elem_cpp = cpp_type_str(element, type_names);
            format!("::std::array<{elem_cpp}, {length}>")
        }
        TypeRef::Named(id) => type_names[id.0].clone(),
    }
}

fn enum_underlying_cpp(width: u32) -> &'static str {
    match width {
        0..=8 => "uint8_t",
        9..=16 => "uint16_t",
        17..=32 => "uint32_t",
        _ => "uint64_t",
    }
}

fn choose_union_tag_enum_name(variants: &[super::model::UnionVariantPlan]) -> String {
    let variant_idents: HashSet<String> =
        variants.iter().map(|v| cpp_user_ident(&v.name)).collect();
    if !variant_idents.contains("Tag") {
        return "Tag".to_string();
    }
    if !variant_idents.contains("TagKind") {
        return "TagKind".to_string();
    }
    let mut idx = 2usize;
    loop {
        let cand = format!("TagKind_{idx}");
        if !variant_idents.contains(&cand) {
            return cand;
        }
        idx += 1;
    }
}

fn union_factory_ident(raw: &str, tag_enum_name: &str) -> String {
    let ident = cpp_user_ident(raw);
    if ident == "tag" || ident == tag_enum_name {
        format!("{ident}_")
    } else {
        ident
    }
}

fn emit_cpp_named_types(types: &TypeGraph, type_names: &[String], out: &mut String) {
    for (def, ty_name) in types.defs.iter().zip(type_names) {
        match &def.kind {
            NamedTypeKind::Enum { width, variants } => {
                let under = enum_underlying_cpp(*width);
                let _ = writeln!(out, "enum class {ty_name} : {under} {{");
                for v in variants {
                    let vname = cpp_user_ident(&v.name);
                    let _ = writeln!(out, "  {vname} = {}ULL,", v.value);
                }
                out.push_str("};\n");
                let _ = writeln!(
                    out,
                    "inline const char* to_string({ty_name} v) noexcept {{"
                );
                out.push_str("  switch (v) {\n");
                for v in variants {
                    let vname = cpp_user_ident(&v.name);
                    let _ = writeln!(
                        out,
                        "    case {ty_name}::{vname}: return \"{ty_name}::{vname}\";"
                    );
                }
                out.push_str("  }\n");
                let _ = writeln!(out, "  return \"{ty_name}::<invalid>\";\n}}");
                let _ = writeln!(
                    out,
                    "inline ::std::ostream& operator<<(::std::ostream& os, {ty_name} v) {{ return os << to_string(v); }}\n"
                );
            }
            NamedTypeKind::Struct { fields, .. } => {
                let _ = writeln!(out, "struct {ty_name} {{");
                for f in fields {
                    let fname = cpp_user_ident(&f.name);
                    let fty = cpp_type_str(&f.ty, type_names);
                    let _ = writeln!(out, "  {fty} {fname}{{}};");
                }
                let _ = writeln!(
                    out,
                    "  constexpr bool operator==(const {ty_name}&) const = default;"
                );
                out.push_str("};\n");
                let _ = writeln!(
                    out,
                    "inline ::std::ostream& operator<<(::std::ostream& os, const {ty_name}& v) {{"
                );
                if fields.is_empty() {
                    out.push_str("  (void)v;\n");
                }
                let _ = writeln!(out, "  os << \"{ty_name}{{\";");
                for (idx, f) in fields.iter().enumerate() {
                    let fname = cpp_user_ident(&f.name);
                    let sep = if idx == 0 { "" } else { ", " };
                    let _ = writeln!(out, "  os << \"{sep}{fname}: \";");
                    let _ = writeln!(out, "  ::neo_test::detail::stream_value(os, v.{fname});");
                }
                out.push_str("  return os << '}';\n}\n\n");
            }
            NamedTypeKind::Union { variants, .. } => {
                let tag_enum = choose_union_tag_enum_name(variants);
                let _ = writeln!(out, "struct {ty_name} {{");
                let _ = writeln!(out, "  enum class {tag_enum} : uint64_t {{");
                for v in variants {
                    let vname = cpp_user_ident(&v.name);
                    let _ = writeln!(out, "    {vname} = {}ULL,", v.tag);
                }
                out.push_str("  };\n\n");
                out.push_str("private:\n");
                out.push_str(
                    "  template <size_t I>\n  struct UnitAlt_ { constexpr bool operator==(const UnitAlt_&) const noexcept = default; };\n",
                );
                out.push_str(
                    "  template <size_t I, typename T>\n  struct PayloadAlt_ { T value{}; constexpr bool operator==(const PayloadAlt_&) const = default; };\n",
                );
                if variants.is_empty() {
                    out.push_str("  using Storage_ = ::std::variant<::std::monostate>;\n");
                } else {
                    let alts: Vec<String> = variants
                        .iter()
                        .enumerate()
                        .map(|(i, v)| match &v.payload {
                            Some(p) => {
                                let pty = cpp_type_str(p, type_names);
                                format!("PayloadAlt_<{i}, {pty}>")
                            }
                            None => format!("UnitAlt_<{i}>"),
                        })
                        .collect();
                    let _ = writeln!(out, "  using Storage_ = ::std::variant<{}>;", alts.join(", "));
                }
                out.push_str("  Storage_ data_{};\n");
                let _ = writeln!(
                    out,
                    "  explicit {ty_name}(Storage_ d) noexcept : data_(::std::move(d)) {{}}\n"
                );
                out.push_str("public:\n");
                let _ = writeln!(out, "  {ty_name}() = default;");

                for (i, v) in variants.iter().enumerate() {
                    let factory = union_factory_ident(&v.name, &tag_enum);
                    if let Some(ref p) = v.payload {
                        let pty = cpp_type_str(p, type_names);
                        let _ = writeln!(
                            out,
                            "  static {ty_name} {factory}({pty} v) {{ return {ty_name}(Storage_{{::std::in_place_index<{i}>, PayloadAlt_<{i}, {pty}>{{::std::move(v)}}}}); }}"
                        );
                    } else {
                        let _ = writeln!(
                            out,
                            "  static {ty_name} {factory}() noexcept {{ return {ty_name}(Storage_{{::std::in_place_index<{i}>}}); }}"
                        );
                    }
                }
                out.push('\n');

                let _ = writeln!(out, "  constexpr {tag_enum} tag() const noexcept {{");
                if variants.is_empty() {
                    let _ = writeln!(out, "    return {tag_enum}{{}};");
                } else {
                    out.push_str("    switch (data_.index()) {\n");
                    for (i, v) in variants.iter().enumerate() {
                        let vname = cpp_user_ident(&v.name);
                        let _ = writeln!(out, "      case {i}: return {tag_enum}::{vname};");
                    }
                    let first = cpp_user_ident(&variants[0].name);
                    let _ = writeln!(out, "      default: return {tag_enum}::{first};");
                    out.push_str("    }\n");
                }
                out.push_str("  }\n\n");

                for (i, v) in variants.iter().enumerate() {
                    let v_ident = cpp_user_ident(&v.name);
                    let _ = writeln!(
                        out,
                        "  bool is_{v_ident}() const noexcept {{ return data_.index() == {i}; }}"
                    );
                    if let Some(ref p) = v.payload {
                        let pty = cpp_type_str(p, type_names);
                        let _ = writeln!(
                            out,
                            "  const {pty}& as_{v_ident}() const {{ const auto* p = ::std::get_if<{i}>(&data_); if (!p) ::neo_test::detail::fail_or_throw(\"variant mismatch in {ty_name}::as_{v_ident}()\"); return p->value; }}"
                        );
                        let _ = writeln!(
                            out,
                            "  {pty}& as_{v_ident}() {{ auto* p = ::std::get_if<{i}>(&data_); if (!p) ::neo_test::detail::fail_or_throw(\"variant mismatch in {ty_name}::as_{v_ident}()\"); return p->value; }}"
                        );
                        let _ = writeln!(
                            out,
                            "  const {pty}* try_{v_ident}() const noexcept {{ const auto* p = ::std::get_if<{i}>(&data_); return p ? &p->value : nullptr; }}"
                        );
                        let _ = writeln!(
                            out,
                            "  {pty}* try_{v_ident}() noexcept {{ auto* p = ::std::get_if<{i}>(&data_); return p ? &p->value : nullptr; }}"
                        );
                    }
                }

                let _ = writeln!(
                    out,
                    "\n  constexpr bool operator==(const {ty_name}&) const = default;"
                );
                let _ = writeln!(
                    out,
                    "\n  friend ::std::ostream& operator<<(::std::ostream& os, const {ty_name}& v) {{"
                );
                if variants.is_empty() {
                    let _ = writeln!(out, "    (void)v;\n    return os << \"{ty_name}{{}}\";");
                } else {
                    out.push_str("    switch (v.data_.index()) {\n");
                    for (i, v) in variants.iter().enumerate() {
                        let v_ident = cpp_user_ident(&v.name);
                        if v.payload.is_some() {
                            let _ = writeln!(
                                out,
                                "      case {i}: os << \"{ty_name}::{v_ident}(\"; ::neo_test::detail::stream_value(os, ::std::get<{i}>(v.data_).value); return os << ')';"
                            );
                        } else {
                            let _ = writeln!(
                                out,
                                "      case {i}: return os << \"{ty_name}::{v_ident}\";"
                            );
                        }
                    }
                    let _ = writeln!(out, "      default: return os << \"{ty_name}::<invalid>\";");
                    out.push_str("    }\n");
                }
                out.push_str("  }\n");
                out.push_str("};\n\n");
            }
        }
    }
}

fn emit_cpp_pack_stmt(
    val_expr: &str,
    ty: &TypeRef,
    lo_expr: &str,
    type_names: &[String],
    detail_ns: &str,
    ctx: &mut CppCodegenCtx,
    out: &mut String,
) {
    match ty {
        TypeRef::ZeroWidth => {
            let _ = writeln!(out, "(void)({val_expr});");
        }
        TypeRef::Bool => {
            let _ = writeln!(
                out,
                "::neo_test::detail::set_u64(words, num_words, {lo_expr}, 1U, ({val_expr}) ? 1ULL : 0ULL);"
            );
        }
        TypeRef::Unsigned { width } if *width <= 64 => {
            let _ = writeln!(
                out,
                "::neo_test::detail::set_u64(words, num_words, {lo_expr}, {width}U, static_cast<uint64_t>({val_expr}));"
            );
        }
        TypeRef::Unsigned { width } => {
            let _ = writeln!(
                out,
                "::neo_test::detail::set_u128(words, num_words, {lo_expr}, {width}U, static_cast<::neo_sim::u128_t>({val_expr}));"
            );
        }
        TypeRef::Signed { width } if *width <= 64 => {
            let _ = writeln!(
                out,
                "::neo_test::detail::set_i64(words, num_words, {lo_expr}, {width}U, static_cast<int64_t>({val_expr}));"
            );
        }
        TypeRef::Signed { width } => {
            let _ = writeln!(
                out,
                "::neo_test::detail::set_i128(words, num_words, {lo_expr}, {width}U, static_cast<::neo_sim::i128_t>({val_expr}));"
            );
        }
        TypeRef::WideUnsigned { .. } | TypeRef::WideSigned { .. } => {
            let _ = writeln!(out, "({val_expr}).pack_into(words, num_words, {lo_expr});");
        }
        TypeRef::Named(id) => {
            let tname = &type_names[id.0];
            let _ = writeln!(
                out,
                "{detail_ns}::pack_{tname}({val_expr}, words, num_words, {lo_expr});"
            );
        }
        TypeRef::Option {
            inner,
            total_width,
        } => {
            let id = ctx.next_id();
            let opt_var = format!("_opt{id}");
            let _ = writeln!(out, "{{");
            let _ = writeln!(
                out,
                "  ::neo_test::detail::zero_range(words, num_words, {lo_expr}, {total_width}U);"
            );
            let _ = writeln!(out, "  const auto& {opt_var} = ({val_expr});");
            let _ = writeln!(out, "  if ({opt_var}.has_value()) {{");
            let _ = writeln!(
                out,
                "    ::neo_test::detail::set_u64(words, num_words, {lo_expr}, 1U, 1ULL);"
            );
            let mut inner_buf = String::new();
            emit_cpp_pack_stmt(
                &format!("*{opt_var}"),
                inner,
                &format!("({lo_expr}) + 1U"),
                type_names,
                detail_ns,
                ctx,
                &mut inner_buf,
            );
            for line in inner_buf.lines() {
                let _ = writeln!(out, "    {line}");
            }
            let _ = writeln!(out, "  }} else {{");
            let _ = writeln!(
                out,
                "    ::neo_test::detail::set_u64(words, num_words, {lo_expr}, 1U, 0ULL);"
            );
            let _ = writeln!(out, "  }}");
            let _ = writeln!(out, "}}");
        }
        TypeRef::Tuple { elements, .. } => {
            if elements.is_empty() {
                let _ = writeln!(out, "(void)({val_expr});");
                return;
            }
            let id = ctx.next_id();
            let tup_var = format!("_tup{id}");
            let _ = writeln!(out, "{{");
            let _ = writeln!(out, "  const auto& {tup_var} = ({val_expr});");
            for (i, elem) in elements.iter().enumerate() {
                let mut sub = String::new();
                emit_cpp_pack_stmt(
                    &format!("::std::get<{i}>({tup_var})"),
                    &elem.ty,
                    &format!("({lo_expr}) + {}U", elem.bit_offset),
                    type_names,
                    detail_ns,
                    ctx,
                    &mut sub,
                );
                for line in sub.lines() {
                    let _ = writeln!(out, "  {line}");
                }
            }
            let _ = writeln!(out, "}}");
        }
        TypeRef::Array {
            element,
            length,
            elem_width,
        } => {
            if *length == 0 {
                let _ = writeln!(out, "(void)({val_expr});");
                return;
            }
            let id = ctx.next_id();
            let arr_var = format!("_arr{id}");
            let idx_var = format!("_i{id}");
            let _ = writeln!(out, "{{");
            let _ = writeln!(out, "  const auto& {arr_var} = ({val_expr});");
            let _ = writeln!(
                out,
                "  for (uint32_t {idx_var} = 0U; {idx_var} < {length}U; ++{idx_var}) {{"
            );
            let mut sub = String::new();
            emit_cpp_pack_stmt(
                &format!("{arr_var}[{idx_var}]"),
                element,
                &format!("({lo_expr}) + {idx_var} * {elem_width}U"),
                type_names,
                detail_ns,
                ctx,
                &mut sub,
            );
            for line in sub.lines() {
                let _ = writeln!(out, "    {line}");
            }
            let _ = writeln!(out, "  }}");
            let _ = writeln!(out, "}}");
        }
    }
}

fn emit_cpp_unpack_expr(
    ty: &TypeRef,
    lo_expr: &str,
    type_names: &[String],
    detail_ns: &str,
    ctx: &mut CppCodegenCtx,
) -> String {
    match ty {
        TypeRef::ZeroWidth => "false".to_string(),
        TypeRef::Bool => {
            format!("(::neo_test::detail::get_u64(words, num_words, {lo_expr}, 1U) != 0ULL)")
        }
        TypeRef::Unsigned { width } => match *width {
            0..=1 => {
                format!("(::neo_test::detail::get_u64(words, num_words, {lo_expr}, 1U) != 0ULL)")
            }
            2..=8 => format!(
                "static_cast<uint8_t>(::neo_test::detail::get_u64(words, num_words, {lo_expr}, {width}U))"
            ),
            9..=16 => format!(
                "static_cast<uint16_t>(::neo_test::detail::get_u64(words, num_words, {lo_expr}, {width}U))"
            ),
            17..=32 => format!(
                "static_cast<uint32_t>(::neo_test::detail::get_u64(words, num_words, {lo_expr}, {width}U))"
            ),
            33..=64 => {
                format!("::neo_test::detail::get_u64(words, num_words, {lo_expr}, {width}U)")
            }
            _ => format!("::neo_test::detail::get_u128(words, num_words, {lo_expr}, {width}U)"),
        },
        TypeRef::Signed { width } => match *width {
            0..=8 => format!(
                "static_cast<int8_t>(::neo_test::detail::get_i64(words, num_words, {lo_expr}, {width}U))"
            ),
            9..=16 => format!(
                "static_cast<int16_t>(::neo_test::detail::get_i64(words, num_words, {lo_expr}, {width}U))"
            ),
            17..=32 => format!(
                "static_cast<int32_t>(::neo_test::detail::get_i64(words, num_words, {lo_expr}, {width}U))"
            ),
            33..=64 => {
                format!("::neo_test::detail::get_i64(words, num_words, {lo_expr}, {width}U)")
            }
            _ => format!("::neo_test::detail::get_i128(words, num_words, {lo_expr}, {width}U)"),
        },
        TypeRef::WideUnsigned { width } => {
            format!("::neo_test::WideBits<{width}>::unpack_from(words, num_words, {lo_expr})")
        }
        TypeRef::WideSigned { width } => {
            format!("::neo_test::WideInt<{width}>::unpack_from(words, num_words, {lo_expr})")
        }
        TypeRef::Named(id) => {
            let tname = &type_names[id.0];
            format!("{detail_ns}::unpack_{tname}(words, num_words, {lo_expr})")
        }
        TypeRef::Option { inner, .. } => {
            let inner_cpp = cpp_type_str(inner, type_names);
            let inner_unp =
                emit_cpp_unpack_expr(inner, &format!("({lo_expr}) + 1U"), type_names, detail_ns, ctx);
            format!(
                "[&]() -> ::std::optional<{inner_cpp}> {{ if (::neo_test::detail::get_u64(words, num_words, {lo_expr}, 1U) == 0ULL) return ::std::nullopt; return ::std::optional<{inner_cpp}>(::std::in_place, {inner_unp}); }}()"
            )
        }
        TypeRef::Tuple { elements, .. } => {
            let tup_ty = cpp_type_str(ty, type_names);
            if elements.is_empty() {
                return format!("{tup_ty}{{}}");
            }
            let parts: Vec<String> = elements
                .iter()
                .map(|e| {
                    emit_cpp_unpack_expr(
                        &e.ty,
                        &format!("({lo_expr}) + {}U", e.bit_offset),
                        type_names,
                        detail_ns,
                        ctx,
                    )
                })
                .collect();
            format!("{tup_ty}({})", parts.join(", "))
        }
        TypeRef::Array {
            element,
            length,
            elem_width,
        } => {
            let arr_ty = cpp_type_str(ty, type_names);
            if *length == 0 {
                return format!("{arr_ty}{{}}");
            }
            let id = ctx.next_id();
            let arr_var = format!("_arr{id}");
            let idx_var = format!("_i{id}");
            let sub = emit_cpp_unpack_expr(
                element,
                &format!("({lo_expr}) + {idx_var} * {elem_width}U"),
                type_names,
                detail_ns,
                ctx,
            );
            format!(
                "[&]() {{ {arr_ty} {arr_var}{{}}; for (uint32_t {idx_var} = 0U; {idx_var} < {length}U; ++{idx_var}) {{ {arr_var}[{idx_var}] = {sub}; }} return {arr_var}; }}()"
            )
        }
    }
}

fn emit_cpp_named_codecs(
    types: &TypeGraph,
    type_names: &[String],
    detail_ns: &str,
    out: &mut String,
) {
    let mut ctx = CppCodegenCtx::default();
    for (def, ty_name) in types.defs.iter().zip(type_names) {
        match &def.kind {
            NamedTypeKind::Enum { width, variants } => {
                let _ = writeln!(
                    out,
                    "inline void pack_{ty_name}({ty_name} v, uint64_t* words, uint32_t num_words, uint32_t lo) noexcept {{"
                );
                let _ = writeln!(
                    out,
                    "  ::neo_test::detail::set_u64(words, num_words, lo, {width}U, static_cast<uint64_t>(v));"
                );
                out.push_str("}\n");
                let _ = writeln!(
                    out,
                    "inline {ty_name} unpack_{ty_name}(const uint64_t* words, uint32_t num_words, uint32_t lo) {{"
                );
                let _ = writeln!(
                    out,
                    "  uint64_t raw = ::neo_test::detail::get_u64(words, num_words, lo, {width}U);"
                );
                out.push_str("  switch (raw) {\n");
                for v in variants {
                    let vname = cpp_user_ident(&v.name);
                    let _ = writeln!(
                        out,
                        "    case {}ULL: return {ty_name}::{vname};",
                        v.value
                    );
                }
                let _ = writeln!(
                    out,
                    "    default: ::neo_test::detail::fail_or_throw(\"invalid enum discriminant for `{ty_name}`\");"
                );
                out.push_str("  }\n}\n\n");
            }
            NamedTypeKind::Struct { fields, .. } => {
                let _ = writeln!(
                    out,
                    "inline void pack_{ty_name}(const {ty_name}& v, uint64_t* words, uint32_t num_words, uint32_t lo) noexcept {{"
                );
                out.push_str("  (void)v;\n  (void)words;\n  (void)num_words;\n  (void)lo;\n");
                for f in fields {
                    let fname = cpp_user_ident(&f.name);
                    let mut buf = String::new();
                    emit_cpp_pack_stmt(
                        &format!("v.{fname}"),
                        &f.ty,
                        &format!("lo + {}U", f.bit_offset),
                        type_names,
                        detail_ns,
                        &mut ctx,
                        &mut buf,
                    );
                    for line in buf.lines() {
                        let _ = writeln!(out, "  {line}");
                    }
                }
                out.push_str("}\n");
                let _ = writeln!(
                    out,
                    "inline {ty_name} unpack_{ty_name}(const uint64_t* words, uint32_t num_words, uint32_t lo) {{"
                );
                out.push_str("  (void)words;\n  (void)num_words;\n  (void)lo;\n");
                let _ = writeln!(out, "  {ty_name} out_v{{}};");
                for f in fields {
                    let fname = cpp_user_ident(&f.name);
                    let expr = emit_cpp_unpack_expr(
                        &f.ty,
                        &format!("lo + {}U", f.bit_offset),
                        type_names,
                        detail_ns,
                        &mut ctx,
                    );
                    let _ = writeln!(out, "  out_v.{fname} = {expr};");
                }
                out.push_str("  return out_v;\n}\n\n");
            }
            NamedTypeKind::Union {
                tag_width,
                total_width,
                variants,
                ..
            } => {
                let tag_enum = choose_union_tag_enum_name(variants);
                let _ = writeln!(
                    out,
                    "inline void pack_{ty_name}(const {ty_name}& v, uint64_t* words, uint32_t num_words, uint32_t lo) noexcept {{"
                );
                let _ = writeln!(
                    out,
                    "  ::neo_test::detail::zero_range(words, num_words, lo, {total_width}U);"
                );
                out.push_str("  switch (v.tag()) {\n");
                for v in variants {
                    let v_ident = cpp_user_ident(&v.name);
                    let _ = writeln!(out, "    case {ty_name}::{tag_enum}::{v_ident}: {{");
                    let _ = writeln!(
                        out,
                        "      ::neo_test::detail::set_u64(words, num_words, lo, {tag_width}U, {}ULL);",
                        v.tag
                    );
                    if let Some(ref pty) = v.payload {
                        let mut buf = String::new();
                        emit_cpp_pack_stmt(
                            "*_payload",
                            pty,
                            &format!("lo + {tag_width}U"),
                            type_names,
                            detail_ns,
                            &mut ctx,
                            &mut buf,
                        );
                        let _ = writeln!(
                            out,
                            "      if (const auto* _payload = v.try_{v_ident}()) {{"
                        );
                        for line in buf.lines() {
                            let _ = writeln!(out, "        {line}");
                        }
                        out.push_str("      }\n");
                    }
                    out.push_str("      break;\n    }\n");
                }
                out.push_str("  }\n}\n");
                let _ = writeln!(
                    out,
                    "inline {ty_name} unpack_{ty_name}(const uint64_t* words, uint32_t num_words, uint32_t lo) {{"
                );
                let _ = writeln!(
                    out,
                    "  uint64_t tag = ::neo_test::detail::get_u64(words, num_words, lo, {tag_width}U);"
                );
                out.push_str("  switch (tag) {\n");
                for v in variants {
                    let factory = union_factory_ident(&v.name, &tag_enum);
                    if let Some(ref pty) = v.payload {
                        let expr = emit_cpp_unpack_expr(
                            pty,
                            &format!("lo + {tag_width}U"),
                            type_names,
                            detail_ns,
                            &mut ctx,
                        );
                        let _ = writeln!(
                            out,
                            "    case {}ULL: return {ty_name}::{factory}({expr});",
                            v.tag
                        );
                    } else {
                        let _ = writeln!(
                            out,
                            "    case {}ULL: return {ty_name}::{factory}();",
                            v.tag
                        );
                    }
                }
                let _ = writeln!(
                    out,
                    "    default: ::neo_test::detail::fail_or_throw(\"invalid union tag for `{ty_name}`\");"
                );
                out.push_str("  }\n}\n\n");
            }
        }
    }
}

fn cpp_setter_param(ty: &TypeRef, types: &TypeGraph, type_names: &[String]) -> String {
    match ty {
        TypeRef::ZeroWidth
        | TypeRef::Bool
        | TypeRef::Unsigned { .. }
        | TypeRef::Signed { .. } => cpp_type_str(ty, type_names),
        TypeRef::Named(id) => match types.get(*id).kind {
            NamedTypeKind::Enum { .. } => type_names[id.0].clone(),
            NamedTypeKind::Struct { .. } | NamedTypeKind::Union { .. } => {
                format!("const {}&", type_names[id.0])
            }
        },
        _ => format!("const {}&", cpp_type_str(ty, type_names)),
    }
}

fn emit_cpp_dut_classes(
    model: &TestModel,
    dut_name: &str,
    builder_name: &str,
    detail_ns: &str,
    type_names: &[String],
    include_trace: bool,
    out: &mut String,
) {
    let mut ctx = CppCodegenCtx::default();

    let _ = writeln!(out, "class {dut_name};\n");

    let _ = writeln!(out, "class {builder_name} {{");
    out.push_str("public:\n");
    let _ = writeln!(
        out,
        "  {builder_name}& wave_on_failure() noexcept {{ config_.mode = ::neo_test::WaveMode::OnFailure; return *this; }}"
    );
    let _ = writeln!(
        out,
        "  {builder_name}& always_wave() noexcept {{ config_.mode = ::neo_test::WaveMode::Always; return *this; }}"
    );
    let _ = writeln!(
        out,
        "  {builder_name}& never_wave() noexcept {{ config_.mode = ::neo_test::WaveMode::Never; return *this; }}"
    );
    let _ = writeln!(
        out,
        "  {builder_name}& also_vcd(bool yes) noexcept {{ config_.also_vcd = yes; return *this; }}"
    );
    let _ = writeln!(
        out,
        "  {builder_name}& wave_dir(::std::filesystem::path dir) {{ config_.output_dir = ::std::move(dir); return *this; }}"
    );
    let _ = writeln!(
        out,
        "  {builder_name}& test_name(::std::string name) {{ config_.test_name = ::std::move(name); return *this; }}"
    );
    out.push_str("#if defined(__cpp_lib_source_location) && __cpp_lib_source_location >= 201907L\n");
    let _ = writeln!(
        out,
        "  inline {dut_name} build(::std::source_location loc = ::std::source_location::current()) const;"
    );
    out.push_str("#else\n");
    let _ = writeln!(out, "  inline {dut_name} build() const;");
    out.push_str("#endif\n");
    out.push_str("private:\n");
    out.push_str("  ::neo_test::WaveConfig config_{};\n");
    out.push_str("};\n\n");

    let _ = writeln!(out, "class {dut_name} {{");
    out.push_str("public:\n");
    let _ = writeln!(out, "  using FastSim = {detail_ns}::FastSim;");
    if include_trace {
        let _ = writeln!(out, "  using TraceSim = {detail_ns}::TraceSim;");
    }
    out.push('\n');

    out.push_str("#if defined(__cpp_lib_source_location) && __cpp_lib_source_location >= 201907L\n");
    let _ = writeln!(
        out,
        "  explicit {dut_name}(::neo_test::WaveConfig config = {{}},\n                  ::std::source_location loc = ::std::source_location::current())"
    );
    out.push_str(
        "      : neo_fast_(::std::make_unique<FastSim>()),\n        neo_config_(::std::move(config)),\n",
    );
    if include_trace {
        out.push_str(
            "        neo_record_ops_(neo_config_.effective_mode() != ::neo_test::WaveMode::Never),\n",
        );
    } else {
        out.push_str("        neo_record_ops_(false),\n");
    }
    out.push_str("        neo_initial_uncaught_(::std::uncaught_exceptions()) {\n");
    out.push_str("    neo_fast_->neo_capture_assertions = true;\n");
    out.push_str("    if (neo_config_.test_name.empty()) {\n");
    out.push_str(
        "      neo_config_.test_name = ::neo_test::detail::extract_fn_name(loc.function_name());\n",
    );
    out.push_str("    }\n");
    out.push_str("  }\n");
    out.push_str("#else\n");
    let _ = writeln!(
        out,
        "  explicit {dut_name}(::neo_test::WaveConfig config = {{}})"
    );
    out.push_str(
        "      : neo_fast_(::std::make_unique<FastSim>()),\n        neo_config_(::std::move(config)),\n",
    );
    if include_trace {
        out.push_str(
            "        neo_record_ops_(neo_config_.effective_mode() != ::neo_test::WaveMode::Never),\n",
        );
    } else {
        out.push_str("        neo_record_ops_(false),\n");
    }
    out.push_str("        neo_initial_uncaught_(::std::uncaught_exceptions()) {\n");
    out.push_str("    neo_fast_->neo_capture_assertions = true;\n");
    out.push_str("  }\n");
    out.push_str("#endif\n\n");

    let _ = writeln!(out, "  {dut_name}(const {dut_name}&) = delete;");
    let _ = writeln!(out, "  {dut_name}& operator=(const {dut_name}&) = delete;\n");

    let _ = writeln!(out, "  {dut_name}({dut_name}&& other) noexcept");
    out.push_str(
        "      : neo_fast_(::std::move(other.neo_fast_)),\n        neo_config_(::std::move(other.neo_config_)),\n        neo_record_ops_(other.neo_record_ops_),\n        neo_cycle_(other.neo_cycle_),\n        neo_log_(::std::move(other.neo_log_)),\n        neo_failed_(other.neo_failed_),\n        neo_moved_from_(other.neo_moved_from_),\n        neo_initial_uncaught_(::std::uncaught_exceptions()) {\n    other.neo_moved_from_ = true;\n  }\n\n",
    );

    let _ = writeln!(out, "  {dut_name}& operator=({dut_name}&& other) noexcept {{");
    out.push_str("    if (this != &other) {\n");
    out.push_str("      if (!neo_moved_from_) {\n");
    out.push_str(
        "        bool unwinding = ::std::uncaught_exceptions() > neo_initial_uncaught_;\n",
    );
    out.push_str("        neo_dump_wave_if_needed_(neo_failed_ || unwinding);\n");
    out.push_str("      }\n");
    out.push_str("      neo_fast_ = ::std::move(other.neo_fast_);\n");
    out.push_str("      neo_config_ = ::std::move(other.neo_config_);\n");
    out.push_str("      neo_record_ops_ = other.neo_record_ops_;\n");
    out.push_str("      neo_cycle_ = other.neo_cycle_;\n");
    out.push_str("      neo_log_ = ::std::move(other.neo_log_);\n");
    out.push_str("      neo_failed_ = other.neo_failed_;\n");
    out.push_str("      neo_moved_from_ = other.neo_moved_from_;\n");
    out.push_str("      neo_initial_uncaught_ = ::std::uncaught_exceptions();\n");
    out.push_str("      other.neo_moved_from_ = true;\n");
    out.push_str("    }\n");
    out.push_str("    return *this;\n");
    out.push_str("  }\n\n");

    let _ = writeln!(out, "  ~{dut_name}() noexcept {{");
    out.push_str("    if (!neo_moved_from_) {\n");
    out.push_str("      bool unwinding = ::std::uncaught_exceptions() > neo_initial_uncaught_;\n");
    out.push_str("      neo_dump_wave_if_needed_(neo_failed_ || unwinding);\n");
    out.push_str("    }\n");
    out.push_str("  }\n\n");

    let _ = writeln!(
        out,
        "  static {builder_name} builder() noexcept {{ return {builder_name}{{}}; }}"
    );
    out.push_str("  void mark_failed() noexcept { neo_failed_ = true; }\n");
    out.push_str("  [[nodiscard]] uint64_t cycle() const noexcept { return neo_cycle_; }\n");
    out.push_str("  [[nodiscard]] FastSim& raw_sim() noexcept { return *neo_fast_; }\n");
    out.push_str(
        "  [[nodiscard]] const FastSim& raw_sim() const noexcept { return *neo_fast_; }\n",
    );
    let _ = writeln!(
        out,
        "  {dut_name}& eval_comb() {{ neo_fast_->eval_comb(); if (neo_record_ops_) neo_log_.record_op(::neo_test::StimulusLog::OP_EVAL_COMB, 0U); return *this; }}\n"
    );

    // Typed input setters.
    for p in &model.inputs {
        let param_ty = cpp_setter_param(&p.type_ref, &model.types, type_names);
        let method = format!("set_{}", cpp_method_suffix(&p.name));
        let nw = (p.width as usize).div_ceil(64).max(1);
        let _ = writeln!(out, "  {dut_name}& {method}({param_ty} val) {{");
        let _ = writeln!(out, "    constexpr uint32_t num_words = {nw}U;");
        let _ = writeln!(out, "    uint64_t words[num_words]{{}};");
        let mut pack_buf = String::new();
        emit_cpp_pack_stmt(
            "val",
            &p.type_ref,
            "0U",
            type_names,
            detail_ns,
            &mut ctx,
            &mut pack_buf,
        );
        for line in pack_buf.lines() {
            let _ = writeln!(out, "    {line}");
        }
        let _ = writeln!(
            out,
            "    neo_fast_->{} = ::neo_test::detail::read_storage<{}>(words, {nw}U);",
            p.cpp_member, p.width
        );
        out.push_str("    neo_fast_->eval_comb();\n");
        let _ = writeln!(
            out,
            "    if (neo_record_ops_) neo_log_.record_set_port({}U, words, {nw}U);",
            p.index
        );
        out.push_str("    return *this;\n  }\n");
    }

    // Reserve built-in and private identifiers before assigning output getter names.
    let mut used_methods: HashSet<String> = [
        "FastSim",
        "TraceSim",
        "builder",
        "mark_failed",
        "cycle",
        "raw_sim",
        "eval_comb",
        "save_neowave",
        "save_vcd",
        "neo_fast_",
        "neo_config_",
        "neo_record_ops_",
        "neo_cycle_",
        "neo_log_",
        "neo_failed_",
        "neo_moved_from_",
        "neo_initial_uncaught_",
        "neo_advance_",
        "neo_replay_to_files_",
        "neo_dump_wave_if_needed_",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    for clk in &model.clocks {
        let suffix = cpp_method_suffix(&clk.name);
        used_methods.insert(format!("step_{suffix}"));
        used_methods.insert(format!("step_{suffix}_reset"));
        used_methods.insert(format!("step_{suffix}_checked"));
    }
    if model.clocks.len() == 1 {
        used_methods.insert("step".to_string());
        used_methods.insert("step_n".to_string());
        used_methods.insert("reset".to_string());
    }
    for p in &model.inputs {
        used_methods.insert(format!("set_{}", cpp_method_suffix(&p.name)));
    }
    let output_getters = assign_output_getters(
        &model.outputs,
        &mut used_methods,
        cpp_user_ident,
        cpp_method_suffix,
    );

    // Typed output getters.
    for (p, method) in model.outputs.iter().zip(&output_getters) {
        let rty = cpp_type_str(&p.type_ref, type_names);
        let nw = (p.width as usize).div_ceil(64).max(1);
        let unp = emit_cpp_unpack_expr(&p.type_ref, "0U", type_names, detail_ns, &mut ctx);
        let _ = writeln!(out, "  [[nodiscard]] {rty} {method}() const {{");
        let _ = writeln!(out, "    constexpr uint32_t num_words = {nw}U;");
        let _ = writeln!(out, "    uint64_t words[num_words]{{}};");
        let _ = writeln!(
            out,
            "    ::neo_test::detail::write_storage<{}>(neo_fast_->{}, words, {nw}U);",
            p.width, p.cpp_member
        );
        let _ = writeln!(out, "    return {unp};");
        out.push_str("  }\n");
    }

    // Per-clock stepping methods.
    for clk in &model.clocks {
        let suffix = cpp_method_suffix(&clk.name);
        let idx = clk.index;
        let _ = writeln!(
            out,
            "  {dut_name}& step_{suffix}() {{ neo_advance_({idx}U, ::neo_test::StimulusLog::OP_STEP); return *this; }}"
        );
        let _ = writeln!(
            out,
            "  {dut_name}& step_{suffix}_reset() {{ neo_advance_({idx}U, ::neo_test::StimulusLog::OP_RESET); return *this; }}"
        );
        let _ = writeln!(
            out,
            "  {dut_name}& step_{suffix}_checked() {{ neo_advance_({idx}U, ::neo_test::StimulusLog::OP_STEP_CHECKED); return *this; }}"
        );
    }

    // Single-clock ergonomic aliases.
    if model.clocks.len() == 1 {
        let _ = writeln!(
            out,
            "  {dut_name}& step() {{ neo_advance_(0U, ::neo_test::StimulusLog::OP_STEP_CHECKED); return *this; }}"
        );
        let _ = writeln!(
            out,
            "  {dut_name}& step_n(size_t n) {{ for (size_t i = 0; i < n; ++i) neo_advance_(0U, ::neo_test::StimulusLog::OP_STEP_CHECKED); return *this; }}"
        );
        let _ = writeln!(
            out,
            "  {dut_name}& reset(size_t cycles) {{ for (size_t i = 0; i < cycles; ++i) neo_advance_(0U, ::neo_test::StimulusLog::OP_RESET); return *this; }}"
        );
    }

    // Explicit waveform export methods.
    out.push_str(
        "  bool save_neowave(const ::std::filesystem::path& path) const { return neo_replay_to_files_(&path, nullptr); }\n",
    );
    out.push_str(
        "  bool save_vcd(const ::std::filesystem::path& path) const { return neo_replay_to_files_(nullptr, &path); }\n\n",
    );

    // Private state and helpers.
    out.push_str("private:\n");
    out.push_str("  ::std::unique_ptr<FastSim> neo_fast_;\n");
    out.push_str("  ::neo_test::WaveConfig neo_config_{};\n");
    out.push_str("  bool neo_record_ops_ = false;\n");
    out.push_str("  uint64_t neo_cycle_ = 0;\n");
    out.push_str("  ::neo_test::StimulusLog neo_log_{};\n");
    out.push_str("  bool neo_failed_ = false;\n");
    out.push_str("  bool neo_moved_from_ = false;\n");
    out.push_str("  int neo_initial_uncaught_ = 0;\n\n");

    out.push_str("  void neo_advance_(uint32_t clk_idx, uint8_t op) {\n");
    out.push_str("    switch (op) {\n");
    out.push_str("      case ::neo_test::StimulusLog::OP_STEP:\n");
    let _ = writeln!(
        out,
        "        {detail_ns}::apply_step(*neo_fast_, clk_idx); break;"
    );
    out.push_str("      case ::neo_test::StimulusLog::OP_RESET:\n");
    let _ = writeln!(
        out,
        "        {detail_ns}::apply_step_reset(*neo_fast_, clk_idx); break;"
    );
    out.push_str("      default:\n");
    let _ = writeln!(
        out,
        "        {detail_ns}::apply_step_checked(*neo_fast_, clk_idx); break;"
    );
    out.push_str("    }\n");
    out.push_str("    ++neo_cycle_;\n");
    out.push_str("    if (neo_record_ops_) neo_log_.record_op(op, clk_idx);\n");
    out.push_str("    if (neo_fast_->neo_assertion_failure != nullptr) {\n");
    out.push_str("      const char* msg = neo_fast_->neo_assertion_failure;\n");
    out.push_str("      neo_fast_->neo_assertion_failure = nullptr;\n");
    out.push_str("      neo_failed_ = true;\n");
    out.push_str("#if defined(__cpp_exceptions) || defined(__EXCEPTIONS)\n");
    out.push_str("      throw ::neo_test::AssertionError(neo_cycle_, msg);\n");
    out.push_str("#else\n");
    out.push_str("      neo_dump_wave_if_needed_(true);\n");
    out.push_str("      neo_moved_from_ = true;\n");
    out.push_str(
        "      ::std::fprintf(stderr, \"[neo-test] cycle %llu: %s\\n\", static_cast<unsigned long long>(neo_cycle_), msg);\n",
    );
    out.push_str("      ::std::abort();\n");
    out.push_str("#endif\n");
    out.push_str("    }\n");
    out.push_str("  }\n\n");

    out.push_str(
        "  bool neo_replay_to_files_(const ::std::filesystem::path* neowave, const ::std::filesystem::path* vcd) const {\n",
    );
    if include_trace {
        out.push_str("    if (neowave && !::neo_test::detail::ensure_parent_dir(*neowave)) return false;\n");
        out.push_str("    if (vcd && !::neo_test::detail::ensure_parent_dir(*vcd)) return false;\n");
        out.push_str("    auto sim = ::std::make_unique<TraceSim>();\n");
        out.push_str("    sim->neo_capture_assertions = true;\n");
        out.push_str("    const ::std::string nw_str = neowave ? neowave->string() : ::std::string{};\n");
        out.push_str("    const ::std::string vcd_str = vcd ? vcd->string() : ::std::string{};\n");
        out.push_str("    if (neowave && !sim->open_neowave(nw_str.c_str())) return false;\n");
        out.push_str("    if (vcd && !sim->open_vcd(vcd_str.c_str())) { sim->close_neowave(); return false; }\n");
        out.push_str("    const size_t n = neo_log_.size();\n");
        out.push_str("    for (size_t i = 0; i < n; ++i) {\n");
        out.push_str("      const uint8_t kind = neo_log_.ops_kind[i];\n");
        out.push_str("      const uint32_t target = neo_log_.ops_target[i];\n");
        out.push_str("      switch (kind) {\n");
        out.push_str("        case ::neo_test::StimulusLog::OP_SET_PORT:\n");
        let _ = writeln!(
            out,
            "          {detail_ns}::apply_port(*sim, target, neo_log_.words_pool.data() + neo_log_.ops_word_off[i], neo_log_.ops_word_len[i]);"
        );
        out.push_str("          sim->eval_comb();\n          break;\n");
        let _ = writeln!(
            out,
            "        case ::neo_test::StimulusLog::OP_STEP:\n          {detail_ns}::apply_step(*sim, target); break;"
        );
        let _ = writeln!(
            out,
            "        case ::neo_test::StimulusLog::OP_RESET:\n          {detail_ns}::apply_step_reset(*sim, target); break;"
        );
        let _ = writeln!(
            out,
            "        case ::neo_test::StimulusLog::OP_STEP_CHECKED:\n          {detail_ns}::apply_step_checked(*sim, target); break;"
        );
        out.push_str(
            "        case ::neo_test::StimulusLog::OP_EVAL_COMB:\n          sim->eval_comb(); break;\n",
        );
        out.push_str("        default: break;\n");
        out.push_str("      }\n");
        out.push_str("    }\n");
        out.push_str("    sim->close_neowave();\n");
        out.push_str("    sim->close_vcd();\n");
        out.push_str("    return true;\n");
    } else {
        out.push_str("    (void)neowave;\n    (void)vcd;\n    return false;\n");
    }
    out.push_str("  }\n\n");

    let escaped_top = escape_cpp_string(&model.top_name);
    out.push_str("  void neo_dump_wave_if_needed_(bool is_failure) const noexcept {\n");
    if include_trace {
        out.push_str("    const auto mode = neo_config_.effective_mode();\n");
        out.push_str("    bool should_dump = false;\n");
        out.push_str("    switch (mode) {\n");
        out.push_str("      case ::neo_test::WaveMode::Always: should_dump = true; break;\n");
        out.push_str(
            "      case ::neo_test::WaveMode::OnFailure: should_dump = is_failure; break;\n",
        );
        out.push_str("      case ::neo_test::WaveMode::Never: should_dump = false; break;\n");
        out.push_str("    }\n");
        out.push_str("    if (!should_dump || !neo_record_ops_) return;\n");
        out.push_str("#if defined(__cpp_exceptions) || defined(__EXCEPTIONS)\n");
        out.push_str("    try {\n");
        out.push_str("#endif\n");
        out.push_str("      const auto dir = neo_config_.effective_output_dir();\n");
        let _ = writeln!(
            out,
            "      const auto base = ::neo_test::detail::sanitize_test_name(neo_config_.test_name, \"{escaped_top}\");"
        );
        out.push_str("      const auto nw_path = dir / (base + \".neowave\");\n");
        out.push_str("      ::std::optional<::std::filesystem::path> vcd_path;\n");
        out.push_str("      if (neo_config_.effective_also_vcd()) {\n");
        out.push_str("        vcd_path = dir / (base + \".vcd\");\n");
        out.push_str("      }\n");
        out.push_str(
            "      if (neo_replay_to_files_(&nw_path, vcd_path ? &(*vcd_path) : nullptr)) {\n",
        );
        out.push_str("        if (is_failure) {\n");
        let _ = writeln!(
            out,
            "          ::std::fprintf(stderr, \"\\n[neo-test] Test failed at cycle %llu ({escaped_top}):\\n\", static_cast<unsigned long long>(neo_cycle_));"
        );
        out.push_str("        } else {\n");
        let _ = writeln!(
            out,
            "          ::std::fprintf(stderr, \"\\n[neo-test] Waveform dumped at cycle %llu ({escaped_top}):\\n\", static_cast<unsigned long long>(neo_cycle_));"
        );
        out.push_str("        }\n");
        out.push_str(
            "        ::std::fprintf(stderr, \"  .neowave: %s\\n\", nw_path.string().c_str());\n",
        );
        out.push_str("        if (vcd_path) {\n");
        out.push_str(
            "          ::std::fprintf(stderr, \"  .vcd:     %s\\n\", vcd_path->string().c_str());\n",
        );
        out.push_str("        }\n");
        out.push_str(
            "        ::std::fprintf(stderr, \"  Inspect:  neo wave %s\\n\", nw_path.string().c_str());\n",
        );
        out.push_str("      } else {\n");
        out.push_str(
            "        ::std::fprintf(stderr, \"[neo-test] warning: failed to dump failure waveform\\n\");\n",
        );
        out.push_str("      }\n");
        out.push_str("#if defined(__cpp_exceptions) || defined(__EXCEPTIONS)\n");
        out.push_str("    } catch (...) {\n");
        out.push_str("    }\n");
        out.push_str("#endif\n");
    } else {
        out.push_str("    (void)is_failure;\n");
    }
    out.push_str("  }\n");
    out.push_str("};\n\n");

    out.push_str("#if defined(__cpp_lib_source_location) && __cpp_lib_source_location >= 201907L\n");
    let _ = writeln!(
        out,
        "inline {dut_name} {builder_name}::build(::std::source_location loc) const {{ return {dut_name}(config_, loc); }}"
    );
    out.push_str("#else\n");
    let _ = writeln!(
        out,
        "inline {dut_name} {builder_name}::build() const {{ return {dut_name}(config_); }}"
    );
    out.push_str("#endif\n\n");
}

fn escape_cpp_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn sanitize_cpp_raw(raw: &str, empty_fallback: &str) -> String {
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
        s.push_str(empty_fallback);
    }
    s
}

fn cpp_type_ident(raw: &str) -> String {
    let s = sanitize_cpp_raw(raw, "HwType");
    if is_cpp20_keyword(&s) {
        format!("{s}_")
    } else {
        s
    }
}

fn cpp_user_ident(raw: &str) -> String {
    let s = sanitize_cpp_raw(raw, "sig");
    if is_cpp20_keyword(&s) {
        format!("{s}_")
    } else {
        s
    }
}

fn cpp_method_suffix(raw: &str) -> String {
    sanitize_cpp_raw(raw, "sig")
}

fn is_cpp20_keyword(s: &str) -> bool {
    matches!(
        s,
        "alignas"
            | "alignof"
            | "and"
            | "and_eq"
            | "asm"
            | "auto"
            | "bitand"
            | "bitor"
            | "bool"
            | "break"
            | "case"
            | "catch"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "class"
            | "compl"
            | "concept"
            | "const"
            | "consteval"
            | "constexpr"
            | "constinit"
            | "const_cast"
            | "continue"
            | "co_await"
            | "co_return"
            | "co_yield"
            | "decltype"
            | "default"
            | "delete"
            | "do"
            | "double"
            | "dynamic_cast"
            | "else"
            | "enum"
            | "explicit"
            | "export"
            | "extern"
            | "false"
            | "float"
            | "for"
            | "friend"
            | "goto"
            | "if"
            | "inline"
            | "int"
            | "long"
            | "mutable"
            | "namespace"
            | "new"
            | "noexcept"
            | "not"
            | "not_eq"
            | "nullptr"
            | "operator"
            | "or"
            | "or_eq"
            | "private"
            | "protected"
            | "public"
            | "register"
            | "reinterpret_cast"
            | "requires"
            | "return"
            | "short"
            | "signed"
            | "sizeof"
            | "static"
            | "static_assert"
            | "static_cast"
            | "struct"
            | "switch"
            | "template"
            | "this"
            | "thread_local"
            | "throw"
            | "true"
            | "try"
            | "typedef"
            | "typeid"
            | "typename"
            | "union"
            | "unsigned"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "wchar_t"
            | "while"
            | "xor"
            | "xor_eq"
    )
}

const CPP_TEST_RUNTIME_HELPERS: &str = r#"#ifndef NEO_TEST_RUNTIME_DEFINED
#define NEO_TEST_RUNTIME_DEFINED
namespace neo_test {

namespace detail {

[[noreturn]] inline void fail_or_throw(const char* msg) {
#if defined(__cpp_exceptions) || defined(__EXCEPTIONS)
  throw std::runtime_error(msg);
#else
  std::fprintf(stderr, "[neo-test] fatal error: %s\n", msg);
  std::abort();
#endif
}

constexpr uint64_t get_u64(const uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width) noexcept {
  if (width == 0U) return 0ULL;
  uint32_t word_idx = lo / 64U;
  uint32_t bit_off = lo % 64U;
  uint64_t lo_part = (word_idx < num_words) ? (words[word_idx] >> bit_off) : 0ULL;
  uint64_t raw = lo_part;
  if (bit_off + width > 64U && num_words > 1U && word_idx < num_words - 1U) {
    raw |= (words[word_idx + 1U] << (64U - bit_off));
  }
  if (width >= 64U) return raw;
  return raw & ((uint64_t(1) << width) - 1ULL);
}

constexpr void set_u64(uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width, uint64_t val) noexcept {
  if (width == 0U) return;
  uint64_t mask = (width >= 64U) ? ~uint64_t(0) : ((uint64_t(1) << width) - 1ULL);
  uint64_t v = val & mask;
  uint32_t word_idx = lo / 64U;
  uint32_t bit_off = lo % 64U;
  if (word_idx < num_words) {
    uint64_t lo_mask = mask << bit_off;
    words[word_idx] = (words[word_idx] & ~lo_mask) | (v << bit_off);
  }
  if (bit_off + width > 64U && num_words > 1U && word_idx < num_words - 1U) {
    uint32_t spill = bit_off + width - 64U;
    uint64_t hi_mask = (spill >= 64U) ? ~uint64_t(0) : ((uint64_t(1) << spill) - 1ULL);
    words[word_idx + 1U] =
        (words[word_idx + 1U] & ~hi_mask) | ((v >> (64U - bit_off)) & hi_mask);
  }
}

constexpr void zero_range(uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width) noexcept {
  uint32_t remaining = width;
  uint32_t pos = lo;
  while (remaining > 0U) {
    uint32_t chunk = (remaining > 64U) ? 64U : remaining;
    set_u64(words, num_words, pos, chunk, 0ULL);
    pos += chunk;
    remaining -= chunk;
  }
}

constexpr neo_sim::u128_t get_u128(const uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width) noexcept {
  if (width <= 64U) return static_cast<neo_sim::u128_t>(get_u64(words, num_words, lo, width));
  uint64_t lo_w = get_u64(words, num_words, lo, 64U);
  uint64_t hi_w = get_u64(words, num_words, lo + 64U, width - 64U);
  return neo_sim::make_u128(hi_w, lo_w);
}

constexpr void set_u128(uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width, neo_sim::u128_t val) noexcept {
  if (width <= 64U) {
    set_u64(words, num_words, lo, width, static_cast<uint64_t>(val));
    return;
  }
  set_u64(words, num_words, lo, 64U, static_cast<uint64_t>(val));
  set_u64(words, num_words, lo + 64U, width - 64U, static_cast<uint64_t>(val >> 64));
}

constexpr int64_t get_i64(const uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width) noexcept {
  if (width == 0U) return 0;
  uint64_t raw = get_u64(words, num_words, lo, width);
  if (width >= 64U) return static_cast<int64_t>(raw);
  uint32_t shift = 64U - width;
  return static_cast<int64_t>(raw << shift) >> shift;
}

constexpr void set_i64(uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width, int64_t val) noexcept {
  set_u64(words, num_words, lo, width, static_cast<uint64_t>(val));
}

constexpr neo_sim::i128_t get_i128(const uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width) noexcept {
  if (width == 0U) return 0;
  neo_sim::u128_t raw = get_u128(words, num_words, lo, width);
  if (width >= 128U) return static_cast<neo_sim::i128_t>(raw);
  uint32_t shift = 128U - width;
  return static_cast<neo_sim::i128_t>(raw << shift) >> shift;
}

constexpr void set_i128(uint64_t* words, uint32_t num_words, uint32_t lo, uint32_t width, neo_sim::i128_t val) noexcept {
  set_u128(words, num_words, lo, width, static_cast<neo_sim::u128_t>(val));
}

template <uint32_t W>
inline neo_sim::storage_t<W> read_storage(const uint64_t* words, uint32_t num_words) noexcept {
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
inline void write_storage(neo_sim::param_t<W> val, uint64_t* words, uint32_t num_words) noexcept {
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

template <typename T> struct is_optional : std::false_type {};
template <typename T> struct is_optional<std::optional<T>> : std::true_type {};

template <typename T> struct is_std_array : std::false_type {};
template <typename T, size_t N> struct is_std_array<std::array<T, N>> : std::true_type {};

template <typename T> struct is_std_tuple : std::false_type {};
template <typename... Ts> struct is_std_tuple<std::tuple<Ts...>> : std::true_type {};

inline void stream_u128(std::ostream& os, neo_sim::u128_t v) {
  if (v == 0) {
    os << '0';
    return;
  }
  char buf[40];
  int n = 0;
  while (v != 0) {
    buf[n++] = static_cast<char>('0' + static_cast<unsigned>(v % 10));
    v /= 10;
  }
  for (int i = n; i-- > 0;) os << buf[i];
}

inline void stream_i128(std::ostream& os, neo_sim::i128_t v) {
  if (v < 0) {
    os << '-';
    neo_sim::u128_t mag = static_cast<neo_sim::u128_t>(0) - static_cast<neo_sim::u128_t>(v);
    stream_u128(os, mag);
  } else {
    stream_u128(os, static_cast<neo_sim::u128_t>(v));
  }
}

template <typename T>
inline void stream_value(std::ostream& os, const T& v) {
  if constexpr (std::is_same_v<T, bool>) {
    os << (v ? "true" : "false");
  } else if constexpr (std::is_same_v<T, int8_t> || std::is_same_v<T, signed char>) {
    os << static_cast<int>(v);
  } else if constexpr (std::is_same_v<T, uint8_t> || std::is_same_v<T, unsigned char>) {
    os << static_cast<unsigned>(v);
  } else if constexpr (std::is_same_v<T, neo_sim::u128_t>) {
    stream_u128(os, v);
  } else if constexpr (std::is_same_v<T, neo_sim::i128_t>) {
    stream_i128(os, v);
  } else if constexpr (is_optional<T>::value) {
    if (v.has_value()) {
      os << "Valid(";
      stream_value(os, *v);
      os << ')';
    } else {
      os << "Invalid";
    }
  } else if constexpr (is_std_array<T>::value) {
    os << '[';
    for (size_t i = 0; i < v.size(); ++i) {
      if (i > 0) os << ", ";
      stream_value(os, v[i]);
    }
    os << ']';
  } else if constexpr (is_std_tuple<T>::value) {
    os << '(';
    if constexpr (std::tuple_size_v<T> > 0) {
      std::apply([&os](const auto&... elems) {
        size_t idx = 0;
        ((os << (idx++ ? ", " : ""), stream_value(os, elems)), ...);
      }, v);
    }
    os << ')';
  } else {
    os << v;
  }
}

inline std::string to_lower_trimmed(std::string_view sv) {
  while (!sv.empty() && std::isspace(static_cast<unsigned char>(sv.front()))) sv.remove_prefix(1);
  while (!sv.empty() && std::isspace(static_cast<unsigned char>(sv.back()))) sv.remove_suffix(1);
  std::string s;
  s.reserve(sv.size());
  for (char c : sv) {
    s.push_back(static_cast<char>(std::tolower(static_cast<unsigned char>(c))));
  }
  return s;
}

inline std::string extract_fn_name(std::string_view pretty) {
  if (pretty.empty()) return {};
  size_t rparen = pretty.rfind(')');
  if (rparen == std::string_view::npos) {
    return std::string(pretty);
  }
  size_t depth = 1;
  size_t i = rparen;
  size_t lparen = std::string_view::npos;
  while (i > 0) {
    --i;
    if (pretty[i] == ')') {
      ++depth;
    } else if (pretty[i] == '(') {
      --depth;
      if (depth == 0) {
        lparen = i;
        break;
      }
    }
  }
  if (lparen == std::string_view::npos) return {};
  while (lparen > 0 && std::isspace(static_cast<unsigned char>(pretty[lparen - 1]))) --lparen;
  size_t end = lparen;
  size_t start = end;
  while (start > 0) {
    char c = pretty[start - 1];
    if (std::isalnum(static_cast<unsigned char>(c)) || c == '_') {
      --start;
    } else {
      break;
    }
  }
  if (start == end) return {};
  return std::string(pretty.substr(start, end - start));
}

inline std::string sanitize_test_name(std::string_view raw, std::string_view fallback) {
  std::string s;
  s.reserve(raw.size());
  for (char ch : raw) {
    if (std::isalnum(static_cast<unsigned char>(ch)) || ch == '_' || ch == '-') {
      s.push_back(ch);
    } else {
      s.push_back('_');
    }
  }
  if (s.empty()) {
    return std::string(fallback);
  }
  return s;
}

inline bool ensure_parent_dir(const std::filesystem::path& p) noexcept {
  const auto parent = p.parent_path();
  if (parent.empty()) return true;
  std::error_code ec;
  std::filesystem::create_directories(parent, ec);
  return !ec;
}

} // namespace detail

template <uint32_t W>
struct WideBits {
  static constexpr uint32_t WIDTH = W;
  static constexpr size_t NW = (W == 0) ? 1 : (W + 63) / 64;
  neo_sim::BitVec<W> bv{};

  static constexpr WideBits from_u64(uint64_t v) noexcept {
    WideBits r{};
    r.bv = neo_sim::BitVec<W>::from_u64(v);
    return r;
  }

  static constexpr WideBits from_u128(neo_sim::u128_t v) noexcept {
    WideBits r{};
    r.bv = neo_sim::BitVec<W>::from_u128(v);
    return r;
  }

  static WideBits from_words(const uint64_t* ptr, size_t len) noexcept {
    WideBits r{};
    size_t n = (len < NW) ? len : NW;
    for (size_t i = 0; i < n; ++i) r.bv.w[i] = ptr[i];
    r.bv.mask_top();
    return r;
  }

  static constexpr WideBits from_words(std::array<uint64_t, NW> arr) noexcept {
    WideBits r{};
    r.bv = neo_sim::BitVec<W>::from_words(arr);
    return r;
  }

  static WideBits from_hex(std::string_view hex) {
    while (!hex.empty() && std::isspace(static_cast<unsigned char>(hex.front()))) hex.remove_prefix(1);
    while (!hex.empty() && std::isspace(static_cast<unsigned char>(hex.back()))) hex.remove_suffix(1);
    if (hex.size() >= 2 && hex[0] == '0' && (hex[1] == 'x' || hex[1] == 'X')) hex.remove_prefix(2);
    WideBits r{};
    uint32_t bit = 0;
    for (size_t idx = hex.size(); idx-- > 0;) {
      char ch = hex[idx];
      if (ch == '_') continue;
      unsigned d = 0;
      if (ch >= '0' && ch <= '9') d = static_cast<unsigned>(ch - '0');
      else if (ch >= 'a' && ch <= 'f') d = static_cast<unsigned>(ch - 'a' + 10);
      else if (ch >= 'A' && ch <= 'F') d = static_cast<unsigned>(ch - 'A' + 10);
      else detail::fail_or_throw("invalid hex digit in WideBits::from_hex");
      for (uint32_t b = 0; b < 4; ++b) {
        if (bit < W && ((d >> b) & 1U) != 0U) {
          r.bv.set_bit(bit, true);
        }
        ++bit;
      }
    }
    r.bv.mask_top();
    return r;
  }

  std::string to_hex() const {
    static constexpr char kHex[] = "0123456789abcdef";
    constexpr uint32_t nibbles = (W + 3) / 4;
    std::string out;
    out.reserve(nibbles + 2);
    out += "0x";
    bool started = false;
    for (uint32_t ni = nibbles; ni-- > 0;) {
      unsigned nib = 0;
      for (uint32_t b = 0; b < 4; ++b) {
        uint32_t bit = ni * 4 + b;
        if (bit < W && bv.get_bit(bit)) nib |= (1U << b);
      }
      if (nib != 0 || started || ni == 0) {
        started = true;
        out.push_back(kHex[nib]);
      }
    }
    return out;
  }

  constexpr const uint64_t* words() const noexcept { return bv.w; }
  constexpr size_t num_words() const noexcept { return NW; }

  constexpr void pack_into(uint64_t* dst, uint32_t num_words, uint32_t lo) const noexcept {
    uint32_t rem = W;
    size_t wi = 0;
    uint32_t pos = lo;
    while (rem > 0U && wi < NW) {
      uint32_t chunk = (rem > 64U) ? 64U : rem;
      detail::set_u64(dst, num_words, pos, chunk, bv.w[wi]);
      pos += chunk;
      rem -= chunk;
      ++wi;
    }
  }

  static constexpr WideBits unpack_from(const uint64_t* src, uint32_t num_words, uint32_t lo) noexcept {
    WideBits r{};
    uint32_t rem = W;
    size_t wi = 0;
    uint32_t pos = lo;
    while (rem > 0U && wi < NW) {
      uint32_t chunk = (rem > 64U) ? 64U : rem;
      r.bv.w[wi] = detail::get_u64(src, num_words, pos, chunk);
      pos += chunk;
      rem -= chunk;
      ++wi;
    }
    r.bv.mask_top();
    return r;
  }

  constexpr bool operator==(const WideBits&) const noexcept = default;

  friend std::ostream& operator<<(std::ostream& os, const WideBits& v) {
    return os << v.to_hex();
  }
};

template <uint32_t W>
struct WideInt {
  static constexpr uint32_t WIDTH = W;
  static constexpr size_t NW = WideBits<W>::NW;
  WideBits<W> bits{};

  static constexpr WideInt from_i64(int64_t v) noexcept {
    WideInt r{};
    r.bits.bv.w[0] = static_cast<uint64_t>(v);
    if (v < 0) {
      for (size_t i = 1; i < NW; ++i) r.bits.bv.w[i] = ~uint64_t(0);
    }
    r.bits.bv.mask_top();
    return r;
  }

  static WideInt from_words(const uint64_t* ptr, size_t len) noexcept {
    WideInt r{};
    r.bits = WideBits<W>::from_words(ptr, len);
    return r;
  }

  static constexpr WideInt from_words(std::array<uint64_t, NW> arr) noexcept {
    WideInt r{};
    r.bits = WideBits<W>::from_words(arr);
    return r;
  }

  static WideInt from_hex(std::string_view hex) {
    WideInt r{};
    r.bits = WideBits<W>::from_hex(hex);
    return r;
  }

  std::string to_hex() const { return bits.to_hex(); }
  constexpr const uint64_t* words() const noexcept { return bits.words(); }
  constexpr size_t num_words() const noexcept { return NW; }

  constexpr void pack_into(uint64_t* dst, uint32_t num_words, uint32_t lo) const noexcept {
    bits.pack_into(dst, num_words, lo);
  }

  static constexpr WideInt unpack_from(const uint64_t* src, uint32_t num_words, uint32_t lo) noexcept {
    WideInt r{};
    r.bits = WideBits<W>::unpack_from(src, num_words, lo);
    return r;
  }

  constexpr bool operator==(const WideInt&) const noexcept = default;

  friend std::ostream& operator<<(std::ostream& os, const WideInt& v) {
    return os << v.to_hex();
  }
};

enum class WaveMode {
  OnFailure,
  Always,
  Never,
};

struct WaveConfig {
  WaveMode mode = WaveMode::OnFailure;
  bool also_vcd = false;
  std::filesystem::path output_dir{};
  std::string test_name{};

  WaveMode effective_mode() const {
    if (const char* env = std::getenv("NEO_WAVE")) {
      std::string v = detail::to_lower_trimmed(env);
      if (v == "1" || v == "true" || v == "always" || v == "yes") return WaveMode::Always;
      if (v == "0" || v == "false" || v == "never" || v == "off" || v == "no") return WaveMode::Never;
      if (v == "fail" || v == "on_failure") return WaveMode::OnFailure;
    }
    return mode;
  }

  bool effective_also_vcd() const {
    if (const char* env = std::getenv("NEO_VCD")) {
      std::string v = detail::to_lower_trimmed(env);
      if (v == "1" || v == "true" || v == "yes") return true;
      if (v == "0" || v == "false" || v == "no") return false;
    }
    return also_vcd;
  }

  std::filesystem::path effective_output_dir() const {
    if (!output_dir.empty()) return output_dir;
    if (const char* env = std::getenv("NEO_WAVE_DIR")) {
      std::string_view sv(env);
      while (!sv.empty() && std::isspace(static_cast<unsigned char>(sv.front()))) sv.remove_prefix(1);
      while (!sv.empty() && std::isspace(static_cast<unsigned char>(sv.back()))) sv.remove_suffix(1);
      if (!sv.empty()) return std::filesystem::path(sv);
    }
    return std::filesystem::path("neo-waves");
  }
};

class AssertionError : public std::runtime_error {
public:
  AssertionError(uint64_t cycle, std::string msg)
      : std::runtime_error("cycle " + std::to_string(cycle) + ": " + msg),
        cycle_(cycle),
        message_(std::move(msg)) {}

  uint64_t cycle() const noexcept { return cycle_; }
  const std::string& assertion_message() const noexcept { return message_; }

private:
  uint64_t cycle_;
  std::string message_;
};

struct StimulusLog {
  static constexpr uint8_t OP_SET_PORT = 0;
  static constexpr uint8_t OP_STEP = 1;
  static constexpr uint8_t OP_RESET = 2;
  static constexpr uint8_t OP_STEP_CHECKED = 3;
  static constexpr uint8_t OP_EVAL_COMB = 4;

  std::vector<uint8_t> ops_kind{};
  std::vector<uint32_t> ops_target{};
  std::vector<uint32_t> ops_word_off{};
  std::vector<uint32_t> ops_word_len{};
  std::vector<uint64_t> words_pool{};

  void record_set_port(uint32_t port_idx, const uint64_t* words, uint32_t num_words) {
    uint32_t off = static_cast<uint32_t>(words_pool.size());
    words_pool.insert(words_pool.end(), words, words + num_words);
    ops_kind.push_back(OP_SET_PORT);
    ops_target.push_back(port_idx);
    ops_word_off.push_back(off);
    ops_word_len.push_back(num_words);
  }

  void record_op(uint8_t kind, uint32_t target) {
    ops_kind.push_back(kind);
    ops_target.push_back(target);
    ops_word_off.push_back(0U);
    ops_word_len.push_back(0U);
  }

  size_t size() const noexcept { return ops_kind.size(); }
};

} // namespace neo_test
#endif // NEO_TEST_RUNTIME_DEFINED
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bindgen::rust::tests::make_design_with_outputs;

    #[test]
    fn validate_cpp_namespace_checks_segments_and_reserved_names() {
        assert!(validate_cpp_namespace("tb").is_ok());
        assert!(validate_cpp_namespace("alu::tb_1").is_ok());
        assert!(validate_cpp_namespace("_internal::hw").is_ok());

        assert!(validate_cpp_namespace("").is_err());
        assert!(validate_cpp_namespace("::tb").is_err());
        assert!(validate_cpp_namespace("tb::").is_err());
        assert!(validate_cpp_namespace("a::::b").is_err());
        assert!(validate_cpp_namespace("1tb").is_err());
        assert!(validate_cpp_namespace("a-b").is_err());
        assert!(validate_cpp_namespace("class").is_err());
        assert!(validate_cpp_namespace("tb::operator").is_err());
        assert!(validate_cpp_namespace("neo_sim").is_err());
        assert!(validate_cpp_namespace("tb::neo_test").is_err());
        assert!(validate_cpp_namespace("std").is_err());
    }

    #[test]
    fn emit_cpp_code_avoids_method_collisions_and_preserves_in_out_idents() {
        let design = make_design_with_outputs(
            &["clk"],
            &["cycle", "reset", "step", "cycle_out", "sum", "in", "out", "class"],
        );
        let bindings = emit_cpp_bindings(&design, &CppBindgenOptions::default()).expect("cpp bindgen");
        let hdr = &bindings.header;

        assert!(hdr.contains("uint64_t cycle() const noexcept"));
        assert!(hdr.contains("[[nodiscard]] uint8_t cycle_out() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t cycle_out_2() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t reset_out() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t step_out() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t sum() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t in() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t out() const"));
        assert!(hdr.contains("[[nodiscard]] uint8_t class_() const"));

        let multi = make_design_with_outputs(&["clk_a", "clk_b"], &["step", "reset"]);
        let multi_bindings =
            emit_cpp_bindings(&multi, &CppBindgenOptions::default()).expect("multi cpp bindgen");
        assert!(multi_bindings.header.contains("[[nodiscard]] uint8_t step() const"));
        assert!(multi_bindings.header.contains("[[nodiscard]] uint8_t reset() const"));
    }
}
