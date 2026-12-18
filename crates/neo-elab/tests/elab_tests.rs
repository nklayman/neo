use std::collections::HashMap;
use std::path::{Path, PathBuf};

use neo_check::{CheckedProgram, check_program};
use neo_diag::{DiagnosticFormatter, Severity};
use neo_elab::{ClockMode, ElabOptions, ElabResult, elaborate, elaborate_with_options};
use neo_firrtl::{FirrtlOptions, emit_firrtl};
use neo_ir::{Expr, HwType, IrDesign, IrModule, PortDir, SignalKind, Stmt, verify_design};
use neo_sv::{SvOptions, emit_rohd_stubs, emit_sv};
use neo_workspace::{LoadedProgram, MemorySourceProvider, PhysicalSourceProvider, Workspace};

/// Names of a module's clock input ports.
fn clock_ports(m: &IrModule) -> Vec<&str> {
    m.ports
        .iter()
        .filter(|p| {
            m.signals
                .iter()
                .any(|s| s.id == p.signal && matches!(s.hw_type, HwType::Clock))
        })
        .map(|p| p.name.as_str())
        .collect()
}

fn load_and_check_single(src: &str) -> (Workspace, LoadedProgram, CheckedProgram) {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program failed");
    let checked = check_program(&prog);
    (ws, prog, checked)
}

fn elaborate_ok(src: &str) -> IrDesign {
    let (ws, prog, checked) = load_and_check_single(src);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "Check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    if !res.diagnostics.is_empty() || res.design.is_none() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "Elaboration failed:\n{}",
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    }
    let design = res.design.unwrap();
    verify_design(&design).expect("verify_design failed");
    design
}

fn assert_full_pipeline(design: &IrDesign) -> (String, String, String) {
    verify_design(design).expect("verify_design failed");
    let sv = emit_sv(design, &SvOptions::default());
    assert!(sv.contains("endmodule"), "Expected valid SV:\n{sv}");
    let firrtl = emit_firrtl(design, &FirrtlOptions::default())
        .unwrap_or_else(|e| panic!("emit_firrtl failed: {e}"));
    assert!(
        firrtl.starts_with("FIRRTL version 3.3.0"),
        "Expected FIRRTL 3.3.0 header:\n{firrtl}"
    );
    let stubs = emit_rohd_stubs(design);
    assert!(
        stubs.contains("ExternalSystemVerilogModule"),
        "Expected ROHD stubs:\n{stubs}"
    );
    (sv, firrtl, stubs)
}

// =============================================================================
// 1. All 14 `@top`-containing examples in `examples/simple/`
// =============================================================================

#[test]
fn all_simple_examples_elaborate_verify_and_emit_sv_firrtl_rohd() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let examples_dir = manifest_dir
        .ancestors()
        .nth(2)
        .expect("repo root")
        .join("examples/simple");

    let top_examples = [
        "add/add.neo",
        "array/array.neo",
        "comb/comb.neo",
        "enum/enum.neo",
        "getters/getters.neo",
        "imports/src/main.neo",
        "interface/interface.neo",
        "logic_functions/logic_functions.neo",
        "module/module.neo",
        "parameter_invariants/parameter_invariants.neo",
        "select/select.neo",
        "seq/seq.neo",
        "struct/struct.neo",
        "union/union.neo",
    ];

    let comb_only_examples = [
        "add/add.neo",
        "comb/comb.neo",
        "enum/enum.neo",
        "getters/getters.neo",
        "imports/src/main.neo",
        "interface/interface.neo",
        "logic_functions/logic_functions.neo",
        "parameter_invariants/parameter_invariants.neo",
        "select/select.neo",
        "struct/struct.neo",
        "union/union.neo",
    ];

    let provider = PhysicalSourceProvider;
    for rel in top_examples {
        let file_path = examples_dir.join(rel);
        let mut ws = Workspace::new();
        let (_cfg, prog) = ws
            .load_project(&file_path, &provider, None)
            .unwrap_or_else(|e| panic!("Failed to load {rel}: {e}"));
        let checked = check_program(&prog);
        assert!(
            !checked.has_errors(),
            "Example {rel} had check errors:\n{}",
            DiagnosticFormatter::new(false).format_all(&checked.diagnostics, ws.source_db())
        );

        let res = elaborate(&prog, &checked);
        assert!(
            res.diagnostics.is_empty(),
            "Example {rel} had elab diagnostics:\n{}",
            DiagnosticFormatter::new(false).format_all(&res.diagnostics, ws.source_db())
        );
        let design = res
            .design
            .unwrap_or_else(|| panic!("Example {rel} returned None design"));

        assert!(
            !design.top_modules.is_empty(),
            "Example {rel} produced no top_modules"
        );
        let (sv, firrtl, stubs) = assert_full_pipeline(&design);

        // Verify JSON roundtrip on every single example design!
        let json = design.to_json_pretty().expect("serialize IrDesign");
        let parsed = IrDesign::from_json(&json).expect("deserialize IrDesign");
        assert_eq!(design, parsed, "JSON roundtrip mismatch for {rel}");

        // Q8: Purely combinational modules have no clock ports, even with `Timing` parameters.
        if comb_only_examples.contains(&rel) {
            assert!(
                design.modules.iter().all(|m| clock_ports(m).is_empty()),
                "Comb-only example {rel} unexpectedly emitted a clock port in IR"
            );
            assert!(
                !sv.contains("_clk") && !firrtl.contains("_clk") && !stubs.contains("_clk"),
                "Comb-only example {rel} unexpectedly emitted a clock port:\n{sv}"
            );
        }

        // Sanity checks on specific examples.
        if rel == "interface/interface.neo" {
            assert!(sv.contains("a_asd"), "Expected flattened interface port in SV:\n{sv}");
            assert!(sv.contains("a_b"), "Expected flattened interface port in SV:\n{sv}");
            assert!(firrtl.contains("inst prov of Provider"));
            assert!(firrtl.contains("inst cons of Consumer"));
        }
        if rel == "imports/src/main.neo" {
            assert!(sv.contains("module Top"));
            assert!(sv.contains("module Alu"));
            assert!(stubs.contains("class Top extends ExternalSystemVerilogModule"));
        }
        if rel == "module/module.neo" {
            assert!(sv.contains("module Adder_32"), "Expected mangled child name:\n{sv}");
            assert!(
                design.modules.iter().all(|m| clock_ports(m) == ["t_clk"]),
                "module.neo: both Adder_32 (Reg) and TopMod (parent) must have a `t_clk` port"
            );
            assert!(sv.contains(".t_clk(t_clk)"), "SV:\n{sv}");
        }
        if rel == "array/array.neo" {
            let arr_mod = design.modules.iter().find(|m| m.name == "Arr_32").unwrap();
            let top_mod = design.modules.iter().find(|m| m.name == "Top").unwrap();
            let map_mod = design.modules.iter().find(|m| m.name == "Map").unwrap();
            assert_eq!(clock_ports(arr_mod), ["t_clk"]);
            assert_eq!(clock_ports(top_mod), ["t_clk"]);
            assert!(
                clock_ports(map_mod).is_empty(),
                "Comb-only @top Map in array.neo must not have a clock port"
            );
        }
        if rel == "seq/seq.neo" {
            assert!(design.modules.iter().all(|m| clock_ports(m) == ["t_clk"]));
            assert!(sv.contains("always_ff @(posedge t_clk)"));
            assert!(sv.contains("out_q"), "Expected PortOutput seq promotion:\n{sv}");
        }
    }
}

// =============================================================================
// 2. One-variant union & match (no 0-width case) + tag-only union (data_width == 0)
// =============================================================================

#[test]
fn one_variant_union_and_tag_only_union_match() {
    let design = elaborate_ok(
        r#"
union Single {
  Only(Int(8)),
}

union TagOnly {
  Alpha,
  Beta,
  Gamma,
}

@top
module UnionEdge(t: Timing) {
  input s(t): Single;
  input tag(t): TagOnly;
  output out_s(t): Int(8);
  output out_t(t): Int(4);
  output built_s(t): Single;
  output built_t(t): TagOnly;
} {
  assign built_s = Single.Only(7#8);
  assign built_t = TagOnly.Gamma;
  comb {
    out_s = match s {
      Only(v) => v + 1#8,
    };
    out_t = match tag {
      Alpha => 1#4,
      Beta => 2#4,
      Gamma => 3#4,
    };
  }
}
"#,
    );

    let top = &design.modules[0];
    // Verify `Single` has tag_width == 0 and data_width == 8.
    let s_sig = top.signals.iter().find(|s| s.name == "s").unwrap();
    assert_eq!(s_sig.width, 8);
    assert!(matches!(
        s_sig.hw_type,
        HwType::Union {
            tag_width: 0,
            data_width: 8,
            ..
        }
    ));

    // Verify `TagOnly` has tag_width == 2 and data_width == 0.
    let t_sig = top.signals.iter().find(|s| s.name == "tag").unwrap();
    assert_eq!(t_sig.width, 2);
    assert!(matches!(
        t_sig.hw_type,
        HwType::Union {
            tag_width: 2,
            data_width: 0,
            ..
        }
    ));

    // The comb block should have 1 direct assign (for Single) and 1 Case (for TagOnly).
    assert_eq!(top.comb_blocks.len(), 1);
    assert!(matches!(top.comb_blocks[0].stmts[0], Stmt::Assign { .. }));
    assert!(matches!(top.comb_blocks[0].stmts[1], Stmt::Case { .. }));

    let (sv, firrtl, _) = assert_full_pipeline(&design);
    assert!(sv.contains("case (tag)"));
    assert!(firrtl.contains("when eq(tag, UInt<2>(0))"));
}

// =============================================================================
// 3. One-value all-zero enum inside struct & array (`width == 1`)
// =============================================================================

#[test]
fn one_value_zero_enum_in_struct_and_array() {
    let design = elaborate_ok(
        r#"
enum ZeroOnly {
  Z = 0,
}

struct Wrap {
  e: ZeroOnly,
  x: Int(8),
}

@top
module EnumWrap(t: Timing) {
  input arr(t): Array(Wrap, 2);
  output out(t): Wrap;
} {
  assign out = Wrap.{ e: ZeroOnly.Z, x: arr[1].x };
}
"#,
    );

    let top = &design.modules[0];
    let out_sig = top.signals.iter().find(|s| s.name == "out").unwrap();
    // ZeroOnly has width 1, Int(8) has width 8 => Wrap has width 9.
    assert_eq!(out_sig.width, 9);
    let arr_sig = top.signals.iter().find(|s| s.name == "arr").unwrap();
    assert_eq!(arr_sig.width, 18);

    assert_full_pipeline(&design);
}

// =============================================================================
// 4. 1-element Array.select(0#0) — direct passthrough, no 0-width Select/case
// =============================================================================

#[test]
fn one_element_array_select_passthrough() {
    let design = elaborate_ok(
        r#"
@top
module SingleSelect(t: Timing) {
  input arr(t): Array(Bits(8), 1);
  output out(t): Bits(8);
} {
  assign out = arr.select(0#0);
}
"#,
    );

    let top = &design.modules[0];
    assert_eq!(top.assigns.len(), 1);
    assert!(
        !matches!(top.assigns[0].rhs, Expr::Select { .. }),
        "1-element select should bypass Expr::Select"
    );
    let (sv, _, _) = assert_full_pipeline(&design);
    assert!(!sv.contains("case"), "No case should be emitted:\n{sv}");
}

// =============================================================================
// 5. Tuple `(x, x)`, `Option(Int(8)).Valid(arr[0])`, Ternary on `Option(Pair)`
// =============================================================================

#[test]
fn tuple_option_and_ternary_on_option_struct() {
    let design = elaborate_ok(
        r#"
struct Pair {
  lo: Bits(4),
  hi: Bits(4),
}

@top
module Aggregates(t: Timing) {
  input sel(t);
  input x(t): Int(8);
  input arr(t): Array(Int(8), 2);
  input p(t): Pair;
  output out_tup(t): Tuple(Int(8), Int(8));
  output out_opt(t): Option(Int(8));
  output out_tern(t): Option(Pair);
  output out_elem0(t): Int(8);
} {
  logic pair_tup(t): Tuple(Int(8), Int(8)) = (x, x);
  assign out_tup = pair_tup;
  assign out_elem0 = pair_tup.0;
  assign out_opt = Option(Int(8)).Valid(arr[0]);
  assign out_tern = sel ? Option(Pair).Valid(p) : Option(Pair).Invalid;
}
"#,
    );

    let top = &design.modules[0];
    assert_eq!(
        top.signals.iter().find(|s| s.name == "out_tup").unwrap().width,
        16
    );
    // Option(Int(8)): 1 tag + 8 data = 9 bits.
    assert_eq!(
        top.signals.iter().find(|s| s.name == "out_opt").unwrap().width,
        9
    );
    // Option(Pair): 1 tag + 8 data = 9 bits.
    assert_eq!(
        top.signals.iter().find(|s| s.name == "out_tern").unwrap().width,
        9
    );

    assert_full_pipeline(&design);
}

// =============================================================================
// 6. Composite `Array(Pair, 2)` writes + `Array.map` returning structs
// =============================================================================

#[test]
fn composite_array_struct_writes_and_map_returning_structs() {
    let design = elaborate_ok(
        r#"
struct Pair {
  a: Int(8),
  b: Int(8),
}

@top
module MapStructs(t: Timing) {
  input inp(t): Array(Pair, 2);
  output copied(t): Array(Pair, 2);
} {
  logic mapped(t): Array(Pair, 2) = inp.map(
    #(input p(t): Pair) -> output q(t): Pair => Pair.{ a: p.a + 1#8, b: p.b }
  );
  assign copied[0] = mapped[0];
  assign copied[1] = mapped[1];
}
"#,
    );

    let (sv, firrtl, _) = assert_full_pipeline(&design);
    assert!(sv.contains("copied[15:0]"));
    assert!(sv.contains("copied[31:16]"));
    // FIRRTL must split partial-LValue writes on `copied` into leaf wires and reassemble with `cat`.
    assert!(firrtl.contains("copied_0"), "Expected FIRRTL split leaf:\n{firrtl}");
    assert!(firrtl.contains("copied_1"), "Expected FIRRTL split leaf:\n{firrtl}");
    assert!(firrtl.contains("cat(copied_1, copied_0)"));
}

// =============================================================================
// 7. Int(1)+Int(1), signed `.slt`/`.sextend`, `seq` optional `else` hold,
//    `seq`-local combinational wire (Q9), `Decoupled` + `connect` passthrough
// =============================================================================

#[test]
fn arithmetic_signed_seq_hold_seq_local_and_decoupled_passthrough() {
    let design = elaborate_ok(
        r#"
module Producer(t: Timing) {
  input d(t): Int(8);
  provides bus: Decoupled(Int(8), t.clock);
} {
  assign bus.req = Option(Int(8)).Valid(d);
}

module Passthrough(t: Timing) {
  input d(t): Int(8);
  provides bus: Decoupled(Int(8), t.clock);
} {
  mod prod = Producer(t);
  assign prod.d = d;
  connect(prod.bus, bus);
}

@top
module MixedFeatures(t: Timing) {
  input a1(t): Int(1);
  input b1(t): Int(1);
  input x(t): Int(8);
  input y(t): Int(8);
  input en(t);
  provides bus: Decoupled(Int(8), t.clock);
  output sum1(t): Int(1);
  output lt_signed(t);
  output ext(t): Int(16);
  output reg held(t + 1): Int(8);
  output reg local_sum(t + 1): Int(8);
} {
  mod pass = Passthrough(t);
  assign pass.d = x;
  connect(pass.bus, bus);

  assign sum1 = a1 + b1;
  assign lt_signed = x.slt(y);
  assign ext = x.sextend(16);

  seq t.clock {
    logic tmp(t): Int(8) = x + y;
    local_sum = tmp;
    if en {
      held = x;
    }
  }
}
"#,
    );

    let top = design
        .modules
        .iter()
        .find(|m| m.source_name == "MixedFeatures")
        .unwrap();

    // Verify Q9: `tmp` is a SignalKind::Wire (NOT a Reg!), driven by continuous assign.
    let tmp_sig = top.signals.iter().find(|s| s.name == "tmp").unwrap();
    assert_eq!(tmp_sig.kind, SignalKind::Wire);

    // Verify `held` and `local_sum` were promoted to `_q` registers.
    assert!(
        top.signals
            .iter()
            .any(|s| s.name == "held_q" && s.kind == SignalKind::Reg)
    );
    assert!(
        top.signals
            .iter()
            .any(|s| s.name == "local_sum_q" && s.kind == SignalKind::Reg)
    );

    // Verify Decoupled interface metadata was recorded on top module.
    assert_eq!(top.interfaces.len(), 1);
    assert_eq!(top.interfaces[0].name, "bus");
    assert_eq!(top.interfaces[0].interface_type, "Decoupled");
    assert_eq!(top.interfaces[0].fields[0].port_name, "bus_ready");
    assert_eq!(top.interfaces[0].fields[0].dir, PortDir::Input);
    assert_eq!(top.interfaces[0].fields[1].port_name, "bus_req");
    assert_eq!(top.interfaces[0].fields[1].dir, PortDir::Output);

    let (sv, firrtl, _) = assert_full_pipeline(&design);
    assert!(sv.contains("$signed(x) < $signed(y)"));
    assert!(firrtl.contains("lt(asSInt(x), asSInt(y))"));
    assert!(firrtl.contains("asUInt(pad(asSInt(x), 16))"));
}

// =============================================================================
// 8. Reversed bit-select `x{0:3}` lowers to MSB-first concat of bits 0, 1, 2, 3
// =============================================================================

#[test]
fn reversed_bit_select_lowers_to_single_bit_concat() {
    let design = elaborate_ok(
        r#"
@top
module RevBits(t: Timing) {
  input x(t): Bits(4);
  output y(t): Bits(4);
} {
  assign y = x{0:3};
}
"#,
    );

    let top = &design.modules[0];
    assert_eq!(top.assigns.len(), 1);
    match &top.assigns[0].rhs {
        Expr::Concat { parts, width } => {
            assert_eq!(*width, 4);
            assert_eq!(parts.len(), 4);
            for (idx, part) in parts.iter().enumerate() {
                match part {
                    Expr::Slice { hi, lo, .. } => {
                        assert_eq!(*hi, idx as u32);
                        assert_eq!(*lo, idx as u32);
                    }
                    other => panic!("Expected single-bit Slice, got {other:?}"),
                }
            }
        }
        other => panic!("Expected Concat for reversed bit select, got {other:?}"),
    }

    let (sv, _, _) = assert_full_pipeline(&design);
    assert!(sv.contains("{x[0], x[1], x[2], x[3]}"), "SV:\n{sv}");
}

// =============================================================================
// 9. Specialization deduplication & mangling
// =============================================================================

#[test]
fn specialization_deduplication_and_mangling() {
    let design = elaborate_ok(
        r#"
module Inc(t: Timing, w: UInt) where w >= 1 {
  input x(t): Int(w);
  output y(t): Int(w);
} {
  assign y = x + (1).toInt(w);
}

@top
module Top(t: Timing) {
  input a(t): Int(8);
  input b(t): Int(8);
  input c(t): Int(16);
  output oa(t): Int(8);
  output ob(t): Int(8);
  output oc(t): Int(16);
} {
  mod i1 = Inc(t, 8);
  mod i2 = Inc(t, 8);
  mod i3 = Inc(t, 16);
  assign i1.x = a;
  assign i2.x = b;
  assign i3.x = c;
  assign oa = i1.y;
  assign ob = i2.y;
  assign oc = i3.y;
}
"#,
    );

    // Expect exactly 3 modules total: Inc_8 (shared by i1 & i2), Inc_16, and Top.
    assert_eq!(design.modules.len(), 3);
    let names: Vec<&str> = design.modules.iter().map(|m| m.name.as_str()).collect();
    assert!(names.contains(&"Inc_8"), "{names:?}");
    assert!(names.contains(&"Inc_16"), "{names:?}");
    assert!(names.contains(&"Top"), "{names:?}");

    let top = design.modules.iter().find(|m| m.name == "Top").unwrap();
    assert_eq!(top.instances.len(), 3);
    assert_eq!(
        top.instances[0].module, top.instances[1].module,
        "Identical specializations must share the same ModuleId"
    );
    assert_ne!(top.instances[0].module, top.instances[2].module);

    assert_full_pipeline(&design);
}

// =============================================================================
// 10. Error handling: checked errors, no_top_module, invalid_top_module_params
// =============================================================================

#[test]
fn error_gates_checked_errors_no_top_and_invalid_top_params() {
    // 1. CheckedProgram with errors -> immediate empty ElabResult { design: None, diagnostics: [] }.
    let (_ws, prog, checked) = load_and_check_single(
        r#"
@top
module Bad(t: Timing) {
  input a(t): Int(8);
  output out(t): Int(16);
} {
  assign out = a;
}
"#,
    );
    assert!(checked.has_errors());
    let res: ElabResult = elaborate(&prog, &checked);
    assert!(res.design.is_none());
    assert!(res.diagnostics.is_empty());

    // 2. No @top module -> `no_top_module`.
    let (_ws, prog, checked) = load_and_check_single(
        r#"
module Helper(t: Timing) {
  input a(t): Int(8);
  output out(t): Int(8);
} {
  assign out = a;
}
"#,
    );
    assert!(!checked.has_errors());
    let res = elaborate(&prog, &checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "no_top_module" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );

    // 3. Invalid @top params -> `invalid_top_module_params`.
    let (_ws, prog, checked) = load_and_check_single(
        r#"
@top
module ParamTop(t: Timing, w: UInt) {
  input a(t): Int(w);
  output out(t): Int(w);
} {
  assign out = a;
}
"#,
    );
    assert!(!checked.has_errors());
    let res = elaborate(&prog, &checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "invalid_top_module_params" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

// =============================================================================
// 11. Custom clock (only used clocks become ports), chained parameterized getters,
//     compile-time `if`, shorthand struct literal, pure-expr `LogicCall`/`match`,
//     `assign {}` block, tuple partial writes, and 2-state bitstrings
// =============================================================================

#[test]
fn advanced_features_custom_clock_getters_compile_time_if_and_bitstrings() {
    let design = elaborate_ok(
        r#"
struct Word(w: UInt) where w >= 1 {
  lo: Int(w),
  hi: Int(w),
  get sum: Int(w) => lo + hi,
  get sum_plus_one: Int(w) => sum + (1).toInt(w),
}

module CondAdd(t: Timing, w: UInt, add_one: Bool) where w >= 1 {
  input x(t): Int(w);
  output y(t): Int(w);
} {
  assign y = if add_one { x + (1).toInt(w) } else { x };
}

@top
module Advanced(t: Timing, clk: Clock) {
  input a(t): Int(8);
  input b(t): Int(8);
  input c(Dynamic(clk)): Int(8);
  input opt(t): Option(Int(8));
  output out_getter(t): Int(8);
  output out_cond_t(t): Int(8);
  output out_cond_f(t): Int(8);
  output out_pure_match(t): Int(8);
  output out_pure_fn(t): Int(8);
  output out_tup(t): Tuple(Int(8), Int(8));
  output reg out_clk(Dynamic(clk)): Int(8);
  output out_bits(t): Bits(4);
} {
  let inc = #(input v(t): Int(8)) -> output r(t): Int(8) => v + 1#8;

  mod c1 = CondAdd(t, 8, true);
  mod c2 = CondAdd(t, 8, false);

  assign {
    logic lo(t): Int(8) = a;
    logic hi(t): Int(8) = b;
    logic w(t): Word(8) = .{ lo, hi };
    out_getter = w.sum_plus_one;
    c1.x = a;
    c2.x = b;
    out_cond_t = c1.y;
    out_cond_f = c2.y;
    out_pure_match = match opt {
      Valid(v) => v,
      Invalid => 0#8,
    };
    out_pure_fn = inc#(a);
    out_tup.0 = a;
    out_tup.1 = b;
    out_bits = "0101";
  }

  seq clk {
    out_clk = c + 1#8;
  }
}
"#,
    );

    // Only the module with a `seq clk` block gets a clock port; comb-only children get none.
    for m in &design.modules {
        let clocks = clock_ports(m);
        assert!(clocks.is_empty() || clocks == ["clk"], "{}: {clocks:?}", m.name);
    }

    let (sv, _, _) = assert_full_pipeline(&design);
    assert!(sv.contains("always_ff @(posedge clk)"), "SV:\n{sv}");
    assert!(sv.contains("4'd5"), "SV:\n{sv}");
    assert!(sv.contains("module CondAdd_8_true"), "SV:\n{sv}");
    assert!(sv.contains("module CondAdd_8_false"), "SV:\n{sv}");
}

// =============================================================================
// 12. Q1 (`UInt` >= 0 + `where`) and Q3 (strict 2-state bit-string rejection)
// =============================================================================

#[test]
fn uint_and_pos_parameter_specialization() {
    let design = elaborate_ok(
        r#"
module ZeroOrMore(t: Timing, pad: UInt, w: UInt) where w >= 1 {
  input x(t): Bits(w);
  output y(t): Bits(w + pad);
} {
  assign y = x.zextend(w + pad);
}

@top
module Top(t: Timing) {
  input a(t): Bits(8);
  output same(t): Bits(8);
  output wide(t): Bits(12);
} {
  mod m0 = ZeroOrMore(t, 0, 8);
  mod m4 = ZeroOrMore(t, 4, 8);
  assign m0.x = a;
  assign m4.x = a;
  assign same = m0.y;
  assign wide = m4.y;
}
"#,
    );

    let names: Vec<&str> = design.modules.iter().map(|m| m.name.as_str()).collect();
    assert!(names.contains(&"ZeroOrMore_0_8"), "{names:?}");
    assert!(names.contains(&"ZeroOrMore_4_8"), "{names:?}");
    assert!(design.modules.iter().all(|m| clock_ports(m).is_empty()));
    assert_full_pipeline(&design);
}

#[test]
fn strict_two_state_bit_string_rejected_in_elab() {
    let src = r#"
@top
module BadBits(t: Timing) {
  output y(t): Bits(4);
} {
  assign y = "01xz";
}
"#;
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap();
    // Pass a clean CheckedProgram to verify neo-elab itself rejects 4-state bit-strings.
    let clean_checked = CheckedProgram {
        diagnostics: Vec::new(),
        file_symbols: HashMap::new(),
        references: Vec::new(),
        hovers: Vec::new(),
        dot_targets: Vec::new(),
        inlay_hints: Vec::new(),
        hir: Default::default(),
    };
    let res = elaborate(&prog, &clean_checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "elab_invalid_bit_string" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

// =============================================================================
// 13. Reserved `@top` module names, checked overflow, comb loops, recursion,
//     long binary chains, and conditional writes to `seq`-local `logic`
// =============================================================================

#[test]
fn top_module_name_reserved_against_specialized_child() {
    let design = elaborate_ok(
        r#"
module Adder(t: Timing, w: UInt) {
  input a(t): Int(w);
  input b(t): Int(w);
  output s(t): Int(w);
} {
  assign s = a + b;
}

@top
module FirstTop(t: Timing) {
  input x(t): Int(8);
  input y(t): Int(8);
  output out(t): Int(8);
} {
  mod u = Adder(t, 8);
  assign u.a = x;
  assign u.b = y;
  assign out = u.s;
}

@top
module Adder_8(t: Timing) {
  input x(t): Int(8);
  output out(t): Int(8);
} {
  assign out = x + 1#8;
}
"#,
    );

    // `@top module Adder_8` must retain its exact name `"Adder_8"`, while specialized child
    // `Adder(8)` must be disambiguated to `"Adder_8_1"`.
    let top_names: Vec<&str> = design
        .top_modules
        .iter()
        .map(|&id| design.module(id).unwrap().name.as_str())
        .collect();
    assert!(top_names.contains(&"FirstTop"), "{top_names:?}");
    assert!(top_names.contains(&"Adder_8"), "{top_names:?}");

    let child_mod = design
        .modules
        .iter()
        .find(|m| m.source_name == "Adder")
        .expect("specialized Adder child must exist");
    assert_eq!(child_mod.name, "Adder_8_1");
    assert!(!child_mod.is_top);

    let exact_top = design
        .modules
        .iter()
        .find(|m| m.source_name == "Adder_8")
        .expect("@top Adder_8 must exist");
    assert_eq!(exact_top.name, "Adder_8");
    assert!(exact_top.is_top);

    assert_full_pipeline(&design);
}

#[test]
fn compile_time_arithmetic_and_width_overflow_diagnostics() {
    // 2^126 + 2^126 overflows i128::MAX -> clean `elab_arithmetic_overflow`.
    let (_ws, prog, checked) = load_and_check_single(
        r#"
@top
module OverflowAdd(t: Timing) {
  input x(t): Int(8);
  output y(t): Int(8);
} {
  let half = 85070591730234615865843651857942052864;
  let bad = half + half;
  assign y = x;
}
"#,
    );
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);
    let res = elaborate(&prog, &checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "elab_arithmetic_overflow" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );

    // Hardware width > MAX_HW_WIDTH (1,048,576 bits) -> clean `elab_width_overflow`.
    let (_ws, prog, checked) = load_and_check_single(
        r#"
@top
module HugeWidth(t: Timing) {
  input x(t): Bits(2000000);
  output y(t): Bits(2000000);
} {
  assign y = x;
}
"#,
    );
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);
    let res = elaborate(&prog, &checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "elab_width_overflow" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

#[test]
fn combinational_loop_caught_by_verify_design() {
    let (_ws, prog, checked) = load_and_check_single(
        r#"
@top
module CombLoop(t: Timing) {
  input x(t): Int(8);
  output o(t): Int(8);
} {
  assign o = o + x;
}
"#,
    );
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.code == "combinational_loop" && d.severity == Severity::Error),
        "Expected checker to catch combinational_loop directly: {:?}",
        checked.diagnostics
    );
    // Defense in depth: bypassing check errors, `verify_design` still catches the IR cycle.
    let clean_checked = CheckedProgram {
        diagnostics: Vec::new(),
        file_symbols: HashMap::new(),
        references: Vec::new(),
        hovers: Vec::new(),
        dot_targets: Vec::new(),
        inlay_hints: Vec::new(),
        hir: Default::default(),
    };
    let res = elaborate(&prog, &clean_checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "ir_verification_error" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

#[test]
fn recursive_module_detected_cleanly() {
    let rec_src = r#"
@top
module Rec(t: Timing) {
  input x(t): Int(8);
  output y(t): Int(8);
} {
  mod sub = Rec(t);
  assign sub.x = x;
  assign y = sub.y;
}
"#;
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", rec_src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap();
    let clean_checked = CheckedProgram {
        diagnostics: Vec::new(),
        file_symbols: HashMap::new(),
        references: Vec::new(),
        hovers: Vec::new(),
        dot_targets: Vec::new(),
        inlay_hints: Vec::new(),
        hir: Default::default(),
    };
    let res = elaborate(&prog, &clean_checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "elab_recursive_module" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

#[test]
fn max_elab_depth_detected_cleanly() {
    let inf_src = r#"
module Inf(t: Timing, n: UInt) {
  input x(t): Int(8);
  output y(t): Int(8);
} {
  mod sub = Inf(t, n + 1);
  assign sub.x = x;
  assign y = sub.y;
}

@top
module Top(t: Timing) {
  input x(t): Int(8);
  output y(t): Int(8);
} {
  mod u = Inf(t, 1);
  assign u.x = x;
  assign y = u.y;
}
"#;
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", inf_src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap();
    let clean_checked = CheckedProgram {
        diagnostics: Vec::new(),
        file_symbols: HashMap::new(),
        references: Vec::new(),
        hovers: Vec::new(),
        dot_targets: Vec::new(),
        inlay_hints: Vec::new(),
        hir: Default::default(),
    };
    let res = elaborate(&prog, &clean_checked);
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "elab_max_depth" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

#[test]
fn long_flat_binary_chain_elaborates_cleanly() {
    // 1. 1,000-term compile-time `UInt` chain (1 + 1 + ... + 1 = 1000), far exceeding
    //    MAX_EVAL_DEPTH (256), proves iterative unrolling of flat left-associative binary chains.
    let mut ct_chain = String::from("1");
    for _ in 1..1000 {
        ct_chain.push_str(" + 1");
    }
    // 2. 400-term hardware `Int(8)` chain (x + x + ... + x), also exceeding MAX_EVAL_DEPTH (256).
    let mut hw_chain = String::from("x");
    for _ in 1..400 {
        hw_chain.push_str(" + x");
    }
    let long_src = format!(
        r#"
@top
module LongSum(t: Timing) {{
  input x(t): Int(8);
  output y(t): Int(8);
  output c(t): Int(16);
}} {{
  let total = {ct_chain};
  assign y = {hw_chain};
  assign c = total.toInt(16);
}}
"#
    );
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", &long_src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap();
    let clean_checked = CheckedProgram {
        diagnostics: Vec::new(),
        file_symbols: HashMap::new(),
        references: Vec::new(),
        hovers: Vec::new(),
        dot_targets: Vec::new(),
        inlay_hints: Vec::new(),
        hir: Default::default(),
    };
    let res = elaborate(&prog, &clean_checked);
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    let design = res.design.expect("expected design");
    assert_eq!(design.modules.len(), 1);
    let top = &design.modules[0];
    // Verify `total` evaluated accurately to 1000.
    let c_assign = &top.assigns[1];
    assert_eq!(c_assign.rhs, Expr::Const(neo_ir::BitConst::from_u64(1000, 16)));
}

#[test]
fn seq_local_conditional_writes_preserve_enclosing_branches() {
    let design = elaborate_ok(
        r#"
@top
module SeqLocalBranch(t: Timing) {
  input c(t);
  input a(t): Int(8);
  input b(t): Int(8);
  output reg o1(t + 1): Int(8);
  output reg o2(t + 1): Int(8);
} {
  seq t.clock {
    logic tmp1(t): Int(8);
    if c {
      tmp1 = a + 1#8;
    } else {
      tmp1 = b + 2#8;
    };
    o1 = tmp1;

    logic tmp2(t): Int(8);
    if c {
      tmp2 = a;
    } else {
      tmp2 = 0#8;
    };
    o2 = tmp2;
  }
}
"#,
    );

    let top = &design.modules[0];
    let tmp1 = top.signals.iter().find(|s| s.name == "tmp1").unwrap();
    let tmp2 = top.signals.iter().find(|s| s.name == "tmp2").unwrap();
    assert_eq!(tmp1.kind, SignalKind::Wire);
    assert_eq!(tmp2.kind, SignalKind::Wire);
    assert_eq!(top.comb_blocks.len(), 1);
    assert!(
        top.comb_blocks[0]
            .stmts
            .iter()
            .filter(|s| matches!(s, Stmt::If { .. }))
            .count()
            == 2,
        "Expected two Stmt::If guards preserved in comb_block: {:?}",
        top.comb_blocks[0].stmts
    );
    assert_eq!(top.seq_blocks.len(), 1);
    assert_full_pipeline(&design);
}

#[test]
fn case_and_match_rvalue_are_single_pass_with_joined_types() {
    let design = elaborate_ok(
        r#"
union Maybe8 {
  None,
  Some(Int(8)),
}

union SingleWrap {
  Only(Int(8)),
}

@top
module CaseMatchSinglePass(t: Timing) {
  input sel(t + 1): Bits(1);
  input x(t): Int(8);
  input xb(t + 1): Bits(8);
  input u(t + 1): Maybe8;
  input w(t): SingleWrap;
  output case_reg(t + 1): Int(8);
  output match_reg(t + 1): Int(8);
  output joined(t + 1): Bits(8);
  output unwrapped(t): Int(8);
} {
  assign case_reg = case sel {
    0#1 => Reg(x),
    _ => Reg(x) + 1#8,
  };

  // Exactly 1 Reg inside arm 0 of match_reg (not duplicated by a pre-pass).
  assign match_reg = match u {
    Some(v) => Reg(x) + v,
    None => 0#8,
  };

  // Mixed Int(8) and Bits(8) arms join to Bits(8).
  assign joined = case sel {
    0#1 => Reg(x),
    _ => xb,
  };

  // Single-variant union (tag_width == 0) evaluates directly without a temp comb_block.
  assign unwrapped = match w {
    Only(v) => v + 1#8,
  };
}
"#,
    );

    let top = &design.modules[0];
    let reg_count = top
        .signals
        .iter()
        .filter(|s| s.kind == SignalKind::Reg)
        .count();
    // 2 Regs in case_reg + 1 Reg in match_reg + 1 Reg in joined = 4 (would have been 7 with double-eval!)
    assert_eq!(
        reg_count, 4,
        "Expected exactly 4 Regs (single-pass case/match rvalue), got {reg_count}: {:?}",
        top.signals
    );
    assert_full_pipeline(&design);
}

#[test]
fn in_place_comb_lowering_keeps_nested_rvalues_and_branch_locals_in_single_comb_block() {
    let design = elaborate_ok(
        r#"
union Maybe8 {
  None,
  Some(Int(8)),
}

@top
module InPlaceComb(t: Timing) {
  input a(t): Int(8);
  input b(t): Int(8);
  input c(t): Bits(1);
  input sel(t): Bits(1);
  input u(t): Maybe8;
  output out1(t): Int(8);
  output out2(t): Int(8);
} {
  let bump = #(input v(t): Int(8)) -> output r(t): Int(8) => {
    if sel {
      v + 3#8
    } else {
      v + 4#8
    }
  };

  comb {
    logic tmp(t): Int(8);
    tmp = a + 1#8;
    if c {
      logic local_v(t): Int(8) = tmp + 2#8;
      out1 = case sel {
        0#1 => local_v,
        _ => match u {
          Some(v) => v + tmp,
          None => bump#(tmp),
        },
      };
      out2 = {
        logic z(t): Int(8) = tmp + b;
        z + 1#8
      };
    } else {
      out1 = b;
      out2 = a;
    }
  }
}
"#,
    );

    let top = &design.modules[0];
    assert_eq!(
        top.comb_blocks.len(),
        1,
        "Expected all nested case/match/LogicCall/block/branch-local comb logic in 1 single IrCombBlock, got {}: {:?}",
        top.comb_blocks.len(),
        top.comb_blocks
    );
    assert_full_pipeline(&design);
}


#[test]
fn submodule_clock_ports_are_wired_to_timing_argument_clocks() {
    let design = elaborate_ok(
        r#"
module Stage(t: Timing) {
  input x(t): Int(8);
  output y(t + 1): Int(8);
} {
  assign y = Reg(x);
}

@top
module Top(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Int(8);
  input b(Dynamic(clk_b)): Int(8);
  output oa(Dynamic(clk_a)): Int(8);
  output ob(Dynamic(clk_b)): Int(8);
} {
  mod sa = Stage(Timing(clk_a));
  mod sb = Stage(Timing(clk_b));
  assign {
    sa.x = 0#8;
    sb.x = 0#8;
    oa = sa.y;
    ob = sb.y;
  }
}
"#,
    );
    let (sv, firrtl, _) = assert_full_pipeline(&design);
    assert!(sv.contains(".t_clk(clk_a)"), "sa should be clocked by clk_a:\n{sv}");
    assert!(sv.contains(".t_clk(clk_b)"), "sb should be clocked by clk_b:\n{sv}");
    assert!(
        firrtl.contains("connect sa.t_clk, clk_a") && firrtl.contains("connect sb.t_clk, clk_b"),
        "FIRRTL clock wiring:\n{firrtl}"
    );
    let top = design
        .modules
        .iter()
        .find(|m| m.name == "Top")
        .expect("Top module");
    assert_eq!(clock_ports(top), ["clk_a", "clk_b"]);
}

#[test]
fn reset_fixes_multi_seq_const_exprs_active_low_collision_and_comb_dedup() {
    let design = elaborate_ok(
        r#"
struct Pair {
  a: Int(8),
  b: Int(8),
}

module CombAdd(t: Timing) {
  input x(t): Int(8);
  input y(t): Int(8);
  output sum(t): Int(8);
} {
  assign sum = x + y;
}

module DeadBranchReg(clk: Clock) {
  output reg r(Dynamic(clk)): Int(8) = 5#8;
} {
  seq clk {
    if !clk.hasReset {
      r = 5#8;
    } else {
      r = 6#8;
    };
  }
}

@top
module Top(clk: Clock(reset: async, active: low), aux: Clock) {
  input x(Dynamic(clk)): Int(8);
  input y(Dynamic(clk)): Int(8);
  input ax(Dynamic(aux)): Int(8);
  input ay(Dynamic(aux)): Int(8);
  output clk_rst(Dynamic(clk)): Bits(1);
  output out_pair(Dynamic(clk)): Pair;
  output reg out_sub(Dynamic(clk)): Int(8) = 0#8 - 1#8;
  output reg out_not(Dynamic(clk)): Bits(8) = ~0#8;
  output reg out_sum_const(Dynamic(clk)): Int(8) = 1#8 + 2#8;
  output out_wire_const(Dynamic(clk)): Int(8);
  output add_a(Dynamic(clk)): Int(8);
  output add_b(Dynamic(aux)): Int(8);
  output dead_r(Dynamic(clk)): Int(8);
} {
  logic INIT: Int(8) = 42#8;
  reg wire_const_r(Dynamic(clk)): Int(8) = INIT;
  reg p(Dynamic(clk)): Pair = Pair.{ a: 1#8, b: 2#8 };
  seq clk {
    p.a = x;
    out_sub = x;
    out_not = x.castTo(Bits(8));
    out_sum_const = y;
    wire_const_r = y;
  }
  seq clk {
    p.b = y;
  }
  mod ca = CombAdd(Dynamic(clk));
  mod cb = CombAdd(Dynamic(aux));
  mod dr = DeadBranchReg(clk);
  assign {
    clk_rst = 1;
    out_pair = p;
    out_wire_const = wire_const_r;
    ca.x = x;
    ca.y = y;
    add_a = ca.sum;
    cb.x = ax;
    cb.y = ay;
    add_b = cb.sum;
    dead_r = dr.r;
  }
}
"#,
    );

    let (sv, _, _) = assert_full_pipeline(&design);
    let comb_add_mods: Vec<_> = design
        .modules
        .iter()
        .filter(|m| m.source_name == "CombAdd")
        .collect();
    assert_eq!(
        comb_add_mods.len(),
        1,
        "purely combinational CombAdd should not be duplicated per reset kind: {:?}",
        comb_add_mods.iter().map(|m| &m.name).collect::<Vec<_>>()
    );
    let top = design.modules.iter().find(|m| m.name == "Top").unwrap();
    let unique_sig_names: std::collections::HashSet<_> =
        top.signals.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        unique_sig_names.len(),
        top.signals.len(),
        "user port `clk_rst` must not share a signal name with internal inverted reset wire: {:?}",
        top.signals.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert!(sv.contains("DeadBranchReg_async"), "expected DeadBranchReg_async in SV:\n{sv}");
}

#[test]
fn reg_builtin_works_across_multi_clock_lambdas_and_shadowed_params() {
    let design = elaborate_ok(
        r#"
@top
module Top(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Int(8);
  input b(Dynamic(clk_b)): Int(8);
  input opt_a(Dynamic(clk_a)): Option(Int(8));
  output qa(Dynamic(clk_a)): Int(8);
  output qb(Dynamic(clk_b)): Int(8);
  output q_shadow(Dynamic(clk_a)): Int(8);
} {
  let pipe = (x) => Reg(x);
  assign qa = pipe(a);
  assign qb = pipe(b);
  assign q_shadow = match opt_a {
    Valid(clk_a) => Reg(clk_a),
    Invalid => 0#8,
  };
}
"#,
    );

    let (sv, _, _) = assert_full_pipeline(&design);
    assert!(sv.contains("always_ff @(posedge clk_a)"), "expected clk_a always_ff:\n{sv}");
    assert!(sv.contains("always_ff @(posedge clk_b)"), "expected clk_b always_ff:\n{sv}");
    let top = design.modules.iter().find(|m| m.name == "Top").unwrap();
    let clk_a_id = top.port_by_name("clk_a").unwrap().signal;
    let clk_b_id = top.port_by_name("clk_b").unwrap().signal;
    let qa_reg = top.assigns.iter().find(|a| a.lhs.signal() == top.port_by_name("qa").unwrap().signal).unwrap();
    let qb_reg = top.assigns.iter().find(|a| a.lhs.signal() == top.port_by_name("qb").unwrap().signal).unwrap();
    let neo_ir::Expr::Signal { id: qa_reg_id, .. } = qa_reg.rhs else { panic!("expected signal") };
    let neo_ir::Expr::Signal { id: qb_reg_id, .. } = qb_reg.rhs else { panic!("expected signal") };
    let clock_of = |sig: neo_ir::SignalId| {
        top.seq_blocks
            .iter()
            .find(|b| b.stmts.iter().any(|s| matches!(s, neo_ir::Stmt::Assign { lhs, .. } if lhs.signal() == sig)))
            .map(|b| b.clock)
    };
    assert_eq!(clock_of(qa_reg_id), Some(clk_a_id), "pipe(a) must be clocked by clk_a");
    assert_eq!(clock_of(qb_reg_id), Some(clk_b_id), "pipe(b) must be clocked by clk_b");
}

#[test]
fn reg_cycles_elaborates_one_register_per_cycle() {
    let design = elaborate_ok(
        r#"
module Delay(n: UInt, t: Timing) where n >= 1 {
  input a(t): Int(8);
  output y(t + n): Int(8);
} {
  assign y = Reg(a, cycles: n, reset: 5#8);
}

@top
module Top(clk: Clock(reset: sync)) {
  input a(Dynamic(clk)): Int(8);
  output y1(Dynamic(clk)): Int(8);
  output y3(Dynamic(clk)): Int(8);
  output d(Dynamic(clk)): Int(8);
} {
  mod d1 = Delay(1, Timing(clk));
  mod d3 = Delay(3, Timing(clk));
  assign {
    d1.a = 1#8;
    d3.a = 2#8;
    y1 = d1.y;
    y3 = d3.y;
    d = Reg(a, cycles: 2);
  }
}
"#,
    );
    let (sv, _, _) = assert_full_pipeline(&design);
    // Every stage is reset: 1 + 3 registers in the two `Delay`s, none in `Top`.
    assert_eq!(sv.matches("<= 8'd5;").count(), 4, "{sv}");
    let count = |m: &str| {
        let m = design.modules.iter().find(|x| x.name == m).unwrap();
        m.signals.iter().filter(|s| s.kind == neo_ir::SignalKind::Reg).count()
    };
    assert_eq!(count("Top"), 2, "{sv}");
}

#[test]
fn for_loops_ranges_and_module_if_elaborate_with_unique_instances() {
    let design = elaborate_ok(
        r#"
module FullAdder(t: Timing) {
  input a(t): Bits(1);
  input b(t): Bits(1);
  input cin(t): Bits(1);
  output sum(t): Bits(1);
  output cout(t): Bits(1);
} {
  assign sum = (a ^ b) ^ cin;
  assign cout = (a & b) | (cin & (a ^ b));
}

module RippleAdder(w: UInt, invert_out: Bool, t: Timing) {
  input a(t): Bits(w);
  input b(t): Bits(w);
  input cin(t): Bits(1);
  output sum(t): Bits(w);
  output cout(t): Bits(1);
} {
  logic carry(t): Array(Bits(1), w + 1);
  logic raw_sum(t): Bits(w);
  assign carry[0] = cin;
  let bits = 0..w;
  for i in bits {
    mod fa = FullAdder(t);
    assign fa.a = a{i};
    assign fa.b = b{i};
    assign fa.cin = carry[i];
    assign raw_sum{i} = fa.sum;
    assign carry[i + 1] = fa.cout;
  }
  assign cout = carry[w];
  if invert_out {
    assign sum = ~raw_sum;
  } else {
    assign sum = raw_sum;
  }
}

@top
module Top(clk: Clock) {
  input a(Dynamic(clk)): Bits(4);
  input b(Dynamic(clk)): Bits(4);
  input cin(Dynamic(clk)): Bits(1);
  output sum(Dynamic(clk)): Bits(4);
  output inv_sum(Dynamic(clk)): Bits(4);
  output cout(Dynamic(clk)): Bits(1);
  output reg pipe(Dynamic(clk)): Array(Bits(1), 4);
} {
  mod add_norm = RippleAdder(4, false, Dynamic(clk));
  mod add_inv = RippleAdder(4, true, Dynamic(clk));
  assign {
    add_norm.a = a;
    add_norm.b = b;
    add_norm.cin = cin;
    sum = add_norm.sum;
    cout = add_norm.cout;
    add_inv.a = a;
    add_inv.b = b;
    add_inv.cin = cin;
    inv_sum = add_inv.sum;
  }
  seq clk {
    for i in 0..4 {
      pipe[i] = add_norm.sum{i};
    }
  }
}
"#,
    );
    let (sv, _, _) = assert_full_pipeline(&design);
    let adder = design
        .modules
        .iter()
        .find(|m| m.source_name == "RippleAdder")
        .expect("RippleAdder module");
    assert_eq!(adder.instances.len(), 4, "expected 4 FullAdder instances");
    let unique_inst_names: std::collections::HashSet<_> =
        adder.instances.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(
        unique_inst_names.len(),
        4,
        "FullAdder instances in loop must have unique names: {:?}",
        adder.instances.iter().map(|i| &i.name).collect::<Vec<_>>()
    );
    assert!(sv.contains("FullAdder"), "{sv}");
}

#[test]
fn elaborate_module_and_interface_io_let_bindings() {
    let design = elaborate_ok(
        r#"
interface StrbBus(w: UInt, t: Timing) {
  let strb_w = (w + 7) / 8;
  output data(t): Bits(w);
  output strb(t): Bits(strb_w);
}

module Mult(fast: Bool, t: Timing) {
  let latency = if fast { 2 } else { 5 };
  input a(t): Int(16);
  input b(t): Int(16);
  output out(t + latency): Int(16);
} {
  assign out = Reg(a * b, cycles: latency);
}

@top
module Top(t: Timing) {
  let w = 16;
  input a(t): Int(w);
  input b(t): Int(w);
  provides bus: StrbBus(w, t + 5);
} {
  mod mult = Mult(false, t);
  assign {
    mult.a = a;
    mult.b = b;
    bus.data = mult.out;
    bus.strb = "11";
  }
}
"#,
    );
    let (sv, _, _) = assert_full_pipeline(&design);
    assert!(sv.contains("bus_strb"), "{sv}");
}

// =============================================================================
// Gated clocks (`c.gate(en)`), lowered in enable mode
// =============================================================================

/// The statements of a module's sequential blocks, flattened.
fn seq_stmts(m: &IrModule) -> Vec<&Stmt> {
    m.seq_blocks.iter().flat_map(|b| b.stmts.iter()).collect()
}

/// The 1-bit signal an `if` statement tests, if it tests one directly.
fn if_signal(stmt: &Stmt) -> Option<neo_ir::SignalId> {
    match stmt {
        Stmt::If {
            cond: Expr::Signal { id, .. },
            ..
        } => Some(*id),
        _ => None,
    }
}

fn signal_named(m: &IrModule, name: &str) -> neo_ir::SignalId {
    m.signals
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no signal `{name}` in `{}`", m.name))
        .id
}

#[test]
fn gated_clocks_lower_to_enables_and_enable_ports() {
    let src = r#"
module Inner(t: Timing) {
  input a(t): Int(8);
  input b(Dynamic(t.clock)): Bits(1);
  output y(t + 1): Int(8);
  output w(Dynamic(t.clock)): Int(8);
} {
  assign y = Reg(a);
  let h = t.clock.gate(b);
  reg c(Dynamic(h)): Int(8) noreset;
  seq h {
    c = c + 1#8;
  }
  assign w = c;
}

@top
module Top(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  input b(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(8);
  output y1(Dynamic(clk)): Int(8);
  output y2(Dynamic(clk)): Int(8);
  output w(Dynamic(clk)): Int(8);
  output v(Dynamic(clk)): Int(8);
} {
  let g = clk.gate(en);
  mod gated = Inner(Dynamic(g));
  mod plain = Inner(Dynamic(clk));
  assign gated.a = x;
  assign gated.b = b;
  assign plain.a = x;
  assign plain.b = b;
  assign y1 = gated.y;
  assign y2 = plain.y;
  assign w = gated.w + plain.w;
  reg q(Dynamic(g)): Int(8) = 0#8;
  seq g { q = x; }
  assign v = Reg(q, noreset);
}
"#;
    let design = elaborate_ok(src);
    assert_full_pipeline(&design);
    let module = |name: &str| {
        design
            .modules
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("no module `{name}`"))
    };

    // A gated caller clock specializes the module with an enable input; the ungated
    // instance keeps the plain module.
    let gated = module("Inner_gated_t_sync");
    let plain = module("Inner_sync");
    let port_names = |m: &IrModule| m.ports.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    assert!(port_names(gated).contains(&"t_clk_en".to_string()));
    assert!(!port_names(plain).iter().any(|p| p.ends_with("_en")));

    // In the gated module, `Reg(a)` updates under the port enable and `seq h` under
    // `t_clk_en & b`; in the plain one `seq h` is gated by `b` alone.
    let en = signal_named(gated, "t_clk_en");
    let conds: Vec<_> = seq_stmts(gated).into_iter().filter_map(if_signal).collect();
    assert!(conds.contains(&en), "Reg(a) must be gated by t_clk_en");
    assert!(
        gated.assigns.iter().any(|a| matches!(
            &a.rhs,
            Expr::Binary { op: neo_ir::BinaryOp::BitAnd, lhs, rhs, .. }
                if matches!(**lhs, Expr::Signal { id, .. } if id == en)
                    && matches!(**rhs, Expr::Signal { .. })
        )),
        "nested gate must combine the port enable with `b`"
    );
    let plain_b = signal_named(plain, "b");
    let plain_conds: Vec<_> = seq_stmts(plain).into_iter().filter_map(if_signal).collect();
    assert_eq!(plain_conds, vec![plain_b]);

    // The gated instance's enable port is driven by `en`.
    let top = module("Top");
    let top_en = signal_named(top, "en");
    let inst = top
        .instances
        .iter()
        .find(|i| i.name == "gated")
        .expect("gated instance");
    assert!(
        inst.connections
            .iter()
            .any(|(port, sig)| port == "t_clk_en" && *sig == top_en),
        "gated instance must connect t_clk_en to en: {:?}",
        inst.connections
    );

    // In `Top`, `q`'s reset stays ungated, its update and `Reg(q)` run under `en`.
    for block in &top.seq_blocks {
        for stmt in &block.stmts {
            assert_eq!(
                if_signal(stmt),
                Some(top_en),
                "unexpected ungated update: {stmt:?}"
            );
        }
        if let Some(reset) = &block.reset {
            assert!(reset.stmts.iter().all(|s| matches!(s, Stmt::Assign { .. })));
        }
    }
    assert!(top.seq_blocks.iter().any(|b| b.reset.is_some()));
}

#[test]
fn memory_on_gated_clock_gets_an_enable() {
    let src = r#"
module Ram(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(2), 1);
  output rdata(Dynamic(clk)): Array(Bits(8), 1);
  input waddr(Dynamic(clk)): Array(Bits(2), 1);
  input wdata(Dynamic(clk)): Array(Bits(8), 1);
  input wmask(Dynamic(clk)): Array(Bits(1), 1);
} {
  memory(clk, 4, true, 0);
}

@top
module Top(clk: Clock) {
  input en(Dynamic(clk)): Bits(1);
  input a(Dynamic(clk)): Bits(2);
  output d(Dynamic(clk)): Bits(8);
} {
  mod ram = Ram(clk.gate(en));
  comb {
    ram.raddr[0] = a;
    ram.waddr[0] = a;
    ram.wdata[0] = 0#8;
    ram.wmask[0] = "1";
  }
  assign d = ram.rdata[0];
}
"#;
    let design = elaborate_ok(src);
    let ram = design
        .modules
        .iter()
        .find(|m| m.name.starts_with("Ram"))
        .expect("Ram module");
    let en = ram
        .ports
        .iter()
        .find(|p| p.name == "clk_en")
        .expect("enable port");
    assert!(
        matches!(ram.implementation, neo_ir::Implementation::Memory { enable: Some(sig), .. } if sig == en.signal),
        "{:?}",
        ram.implementation
    );
    let sv = emit_sv(&design, &SvOptions::default());
    assert!(
        sv.contains("always @(posedge clk) if (clk_en) rdata <="),
        "{sv}"
    );
    assert!(
        sv.contains("always @(posedge clk) if (clk_en) begin"),
        "{sv}"
    );
}

#[test]
fn properties_on_gated_clock_check_only_enabled_edges() {
    let src = r#"
@top
module Top(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  output w(Dynamic(clk)): Int(8);
} {
  reg c(Dynamic(clk.gate(en))): Int(8) = 0#8;
  seq clk.gate(en) {
    c = c + 1#8;
    assert(c != 0xff#8, "c saturates");
    cover(c == 0x10#8, "c reaches 16");
  }
  assign w = c;
}
"#;
    let design = elaborate_ok(src);
    let sv = emit_sv(&design, &SvOptions::default());
    let top = &design.modules[0];
    let en = signal_named(top, "en");
    assert_eq!(top.properties.len(), 2);
    for p in &top.properties {
        let assign = top
            .assigns
            .iter()
            .find(|a| a.lhs.signal() == p.predicate)
            .unwrap_or_else(|| panic!("property predicate is not a gated wire:\n{sv}"));
        let reads_en = |e: &Expr| matches!(e, Expr::Signal { id, .. } if *id == en);
        match (&p.kind, &assign.rhs) {
            // An assertion passes on disabled edges: `pred | ~en`.
            (
                neo_ir::PropertyKind::Assert,
                Expr::Binary {
                    op: neo_ir::BinaryOp::BitOr,
                    rhs,
                    ..
                },
            ) => assert!(
                matches!(&**rhs, Expr::Unary { operand, .. } if reads_en(operand)),
                "{sv}"
            ),
            // A cover only counts enabled edges: `pred & en`.
            (
                neo_ir::PropertyKind::Cover,
                Expr::Binary {
                    op: neo_ir::BinaryOp::BitAnd,
                    rhs,
                    ..
                },
            ) => assert!(reads_en(rhs), "{sv}"),
            other => panic!("unexpected property gating {other:?}:\n{sv}"),
        }
    }
}

#[test]
fn gating_a_gated_clock_ands_the_enables() {
    let src = r#"
@top
module Chain(clk: Clock) {
  input a(Dynamic(clk)): Bits(1);
  input b(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(8);
  output y(Dynamic(clk)): Int(8);
} {
  let h = clk.gate(a).gate(b);
  reg r(Dynamic(h)): Int(8) noreset;
  seq h { r = x; }
  assign y = r;
}
"#;
    let design = elaborate_ok(src);
    assert_full_pipeline(&design);
    let top = &design.modules[0];
    let (a, b) = (signal_named(top, "a"), signal_named(top, "b"));
    let gate = seq_stmts(top)
        .into_iter()
        .find_map(if_signal)
        .expect("gated update");
    let and = top
        .assigns
        .iter()
        .find(|x| x.lhs.signal() == gate)
        .expect("gate wire");
    assert!(
        matches!(
            &and.rhs,
            Expr::Binary { op: neo_ir::BinaryOp::BitAnd, lhs, rhs, .. }
                if matches!(**lhs, Expr::Signal { id, .. } if id == a)
                    && matches!(**rhs, Expr::Signal { id, .. } if id == b)
        ),
        "{:?}",
        and.rhs
    );
}

fn elaborate_unchecked(src: &str) -> ElabResult {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program failed");
    let clean_checked = CheckedProgram {
        diagnostics: Vec::new(),
        file_symbols: HashMap::new(),
        references: Vec::new(),
        hovers: Vec::new(),
        dot_targets: Vec::new(),
        inlay_hints: Vec::new(),
        hir: Default::default(),
    };
    elaborate(&prog, &clean_checked)
}

fn count_expr_binary_ops(expr: &Expr, target: neo_ir::BinaryOp) -> usize {
    match expr {
        Expr::Const(_) | Expr::Signal { .. } => 0,
        Expr::Unary { operand, .. }
        | Expr::Slice { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => count_expr_binary_ops(operand, target),
        Expr::Binary { op, lhs, rhs, .. } => {
            usize::from(*op == target)
                + count_expr_binary_ops(lhs, target)
                + count_expr_binary_ops(rhs, target)
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            count_expr_binary_ops(cond, target)
                + count_expr_binary_ops(then_val, target)
                + count_expr_binary_ops(else_val, target)
        }
        Expr::Concat { parts, .. } => parts
            .iter()
            .map(|p| count_expr_binary_ops(p, target))
            .sum(),
        Expr::Select {
            index, elements, ..
        } => {
            count_expr_binary_ops(index, target)
                + elements
                    .iter()
                    .map(|e| count_expr_binary_ops(e, target))
                    .sum::<usize>()
        }
    }
}

fn count_stmt_binary_ops(stmt: &Stmt, target: neo_ir::BinaryOp) -> usize {
    match stmt {
        Stmt::Assign { rhs, .. } => count_expr_binary_ops(rhs, target),
        Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } => {
            count_expr_binary_ops(cond, target)
                + then_stmts
                    .iter()
                    .map(|s| count_stmt_binary_ops(s, target))
                    .sum::<usize>()
                + else_stmts
                    .iter()
                    .map(|s| count_stmt_binary_ops(s, target))
                    .sum::<usize>()
        }
        Stmt::Case {
            scrutinee,
            items,
            default,
            ..
        } => {
            count_expr_binary_ops(scrutinee, target)
                + items
                    .iter()
                    .flat_map(|it| &it.stmts)
                    .map(|s| count_stmt_binary_ops(s, target))
                    .sum::<usize>()
                + default
                    .iter()
                    .map(|s| count_stmt_binary_ops(s, target))
                    .sum::<usize>()
        }
    }
}

fn count_module_binary_ops(m: &IrModule, target: neo_ir::BinaryOp) -> usize {
    let assign_ops: usize = m
        .assigns
        .iter()
        .map(|a| count_expr_binary_ops(&a.rhs, target))
        .sum();
    let comb_ops: usize = m
        .comb_blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .map(|s| count_stmt_binary_ops(s, target))
        .sum();
    let seq_ops: usize = m
        .seq_blocks
        .iter()
        .flat_map(|b| b.stmts.iter().chain(b.reset.iter().flat_map(|r| &r.stmts)))
        .map(|s| count_stmt_binary_ops(s, target))
        .sum();
    assign_ops + comb_ops + seq_ops
}

fn has_case_stmt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Case { .. } => true,
        Stmt::Assign { .. } => false,
        Stmt::If {
            then_stmts,
            else_stmts,
            ..
        } => then_stmts.iter().any(has_case_stmt) || else_stmts.iter().any(has_case_stmt),
    }
}

#[test]
fn zero_width_case_rvalue_omits_case_stmt_and_flushes_pending_comb() {
    let design = elaborate_ok(
        r#"
@top
module ZeroWidthCase(t: Timing) {
  input sel(t): Bits(1);
  input a(t): Int(8);
  output out1(t): Bits(8);
  output out2(t): Bits(8);
  output out3(t): Bits(8);
  output out4(t): Int(8);
} {
  let choose = #(input v(t): Int(8)) -> output r(t): Int(8) => {
    if sel {
      v + 1#8
    } else {
      v + 2#8
    }
  };
  logic x(t): Bits(0) = 0#0;
  assign out1 = case x { 0#0 => 8#8 };
  assign out2 = case x { 0#0 => 8#8, _ => 0#8 };
  assign out3 = case x { _ => 5#8 };
  assign out4 = case x { 0#0 => choose#(a) };
}
"#,
    );
    assert_full_pipeline(&design);
    let top = &design.modules[0];
    let any_case = top
        .comb_blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .any(has_case_stmt);
    assert!(!any_case, "Expected no Stmt::Case, got: {:?}", top.comb_blocks);
    assert!(
        !top.comb_blocks.is_empty(),
        "Expected inline comb block from nested logic call in zero-width case body"
    );
}

#[test]
fn timing_plus_uint_overflow_reports_elab_arithmetic_overflow() {
    for expr in [
        "t + 9223372036854775808",
        "(t + 9223372036854775807) + 1",
    ] {
        let src = format!(
            r#"
@top
module TimingOverflow(t: Timing) {{
  input x(t): Int(8);
  output y(t): Int(8);
}} {{
  let t_bad = {expr};
  assign y = x;
}}
"#
        );
        let (_ws, prog, checked) = load_and_check_single(&src);
        assert!(!checked.has_errors(), "{expr}: {:?}", checked.diagnostics);
        let res = elaborate(&prog, &checked);
        assert!(res.design.is_none(), "{expr}: expected design=None");
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.code == "elab_arithmetic_overflow" && d.severity == Severity::Error),
            "{expr}: {:?}",
            res.diagnostics
        );
    }
}

#[test]
fn gate_signal_cache_keys_by_outer_gate_signal() {
    let src = r#"
module Child(clk: Clock) {
  input en(Dynamic(clk)): Bits(1);
  input en1(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(8);
  output y0(Dynamic(clk)): Int(8);
  output y1(Dynamic(clk)): Int(8);
} {
  let c0 = clk.gate(en);
  let c1 = clk.gate(en1).gate(en);
  reg r0(Dynamic(c0)): Int(8) noreset;
  reg r1(Dynamic(c1)): Int(8) noreset;
  seq c0 { r0 = x; }
  seq c1 { r1 = x; }
  assign y0 = r0;
  assign y1 = r1;
}

@top
module Top(clk: Clock) {
  input en(Dynamic(clk)): Bits(1);
  input en1(Dynamic(clk)): Bits(1);
  input en2(Dynamic(clk)): Bits(1);
  input cen(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(8);
  output y1(Dynamic(clk)): Int(8);
  output y2(Dynamic(clk)): Int(8);
  output cy0(Dynamic(clk)): Int(8);
  output cy1(Dynamic(clk)): Int(8);
} {
  let c1 = clk.gate(en1).gate(en);
  let c2 = clk.gate(en2).gate(en);
  reg r1(Dynamic(c1)): Int(8) noreset;
  reg r2(Dynamic(c2)): Int(8) noreset;
  seq c1 { r1 = x; }
  seq c2 { r2 = x; }
  mod u = Child(clk.gate(cen));
  assign {
    u.en = en;
    u.en1 = en1;
    u.x = x;
    y1 = r1;
    y2 = r2;
    cy0 = u.y0;
    cy1 = u.y1;
  }
}
"#;
    let design = elaborate_ok(src);
    assert_full_pipeline(&design);

    let top = design
        .modules
        .iter()
        .find(|m| m.name == "Top")
        .expect("Top module");
    let en = signal_named(top, "en");
    let en1 = signal_named(top, "en1");
    let en2 = signal_named(top, "en2");
    let top_gates: Vec<_> = seq_stmts(top).into_iter().filter_map(if_signal).collect();
    assert_eq!(top_gates.len(), 2, "{top_gates:?}");
    assert_ne!(top_gates[0], top_gates[1]);
    let has_and = |m: &IrModule, sig, lhs_id, rhs_id| {
        m.assigns.iter().any(|a| {
            a.lhs.signal() == sig
                && matches!(
                    &a.rhs,
                    Expr::Binary { op: neo_ir::BinaryOp::BitAnd, lhs, rhs, .. }
                        if matches!(**lhs, Expr::Signal { id, .. } if id == lhs_id)
                            && matches!(**rhs, Expr::Signal { id, .. } if id == rhs_id)
                )
        })
    };
    assert!(has_and(top, top_gates[0], en1, en));
    assert!(has_and(top, top_gates[1], en2, en));

    let child = design
        .modules
        .iter()
        .find(|m| m.source_name == "Child")
        .expect("Child module");
    let clk_en = signal_named(child, "clk_en");
    let child_en = signal_named(child, "en");
    let child_en1 = signal_named(child, "en1");
    let child_gates: Vec<_> = seq_stmts(child).into_iter().filter_map(if_signal).collect();
    assert_eq!(child_gates.len(), 2, "{child_gates:?}");
    assert_ne!(child_gates[0], child_gates[1]);
    assert!(has_and(child, child_gates[0], clk_en, child_en));
    let inner_gate = child
        .assigns
        .iter()
        .find_map(|a| {
            if a.lhs.signal() == child_gates[1]
                && let Expr::Binary {
                    op: neo_ir::BinaryOp::BitAnd,
                    lhs,
                    rhs,
                    ..
                } = &a.rhs
                && let (Expr::Signal { id: lid, .. }, Expr::Signal { id: rid, .. }) =
                    (&**lhs, &**rhs)
            {
                assert_eq!(*rid, child_en);
                return Some(*lid);
            }
            None
        })
        .expect("expected outer gate & en assign");
    assert!(has_and(child, inner_gate, clk_en, child_en1));
}

fn assert_active_low_top_child_and_active_high_instance(src: &str) {
    let design = elaborate_ok(src);
    assert_full_pipeline(&design);

    let child_top = design
        .modules
        .iter()
        .find(|m| m.name == "Child")
        .expect("@top Child module");
    assert!(child_top.is_top);
    assert!(
        child_top.ports.iter().any(|p| p.name == "clk_rst_n"),
        "expected clk_rst_n port on @top Child: {:?}",
        child_top.ports
    );
    assert!(
        design.module_timing[&child_top.id]
            .clocks
            .iter()
            .any(|c| c.clock_port == "clk" && c.reset_active_low),
        "expected reset_active_low=true on @top Child: {:?}",
        design.module_timing[&child_top.id]
    );

    let parent = design
        .modules
        .iter()
        .find(|m| m.name == "Parent")
        .expect("@top Parent module");
    let inst = parent
        .instances
        .iter()
        .find(|i| i.name == "u")
        .expect("Child instance u in Parent");
    let child_spec = design
        .module(inst.module)
        .expect("specialized child module");
    assert!(!child_spec.is_top);
    assert_ne!(child_spec.id, child_top.id);
    assert!(
        child_spec.ports.iter().any(|p| p.name == "clk_rst"),
        "expected active-high clk_rst port on specialized child: {:?}",
        child_spec.ports
    );
    assert!(
        design.module_timing[&child_spec.id]
            .clocks
            .iter()
            .all(|c| !c.reset_active_low),
        "specialized child must not be reset_active_low: {:?}",
        design.module_timing[&child_spec.id]
    );

    let parent_rst_port = signal_named(parent, "clk_rst_n");
    let (_, connected_sig) = inst
        .connections
        .iter()
        .find(|(port, _)| port == "clk_rst")
        .expect("clk_rst connection on instance u");
    assert!(
        parent.assigns.iter().any(|a| {
            a.lhs.signal() == *connected_sig
                && matches!(
                    &a.rhs,
                    Expr::Unary { op: neo_ir::UnaryOp::BitNot, operand, .. }
                        if matches!(**operand, Expr::Signal { id, .. } if id == parent_rst_port)
                )
        }),
        "expected Parent's inverted internal reset wire to drive child clk_rst"
    );
}

#[test]
fn top_active_low_child_declared_before_parent_does_not_invert_reset() {
    assert_active_low_top_child_and_active_high_instance(
        r#"
@top
module Child(clk: Clock(reset: sync, active: low)) {
  input d(Dynamic(clk)): Int(8);
  output reg q(Dynamic(clk)): Int(8) = 7#8;
} {
  seq clk { q = d; }
}

@top
module Parent(clk: Clock(reset: sync, active: low)) {
  input d(Dynamic(clk)): Int(8);
  output q(Dynamic(clk)): Int(8);
} {
  mod u = Child(clk);
  assign u.d = d;
  assign q = u.q;
}
"#,
    );
}

#[test]
fn top_active_low_parent_declared_before_child_does_not_steal_top_name_or_invert_reset() {
    assert_active_low_top_child_and_active_high_instance(
        r#"
@top
module Parent(clk: Clock(reset: sync, active: low)) {
  input d(Dynamic(clk)): Int(8);
  output q(Dynamic(clk)): Int(8);
} {
  mod u = Child(clk);
  assign u.d = d;
  assign q = u.q;
}

@top
module Child(clk: Clock(reset: sync, active: low)) {
  input d(Dynamic(clk)): Int(8);
  output reg q(Dynamic(clk)): Int(8) = 7#8;
} {
  seq clk { q = d; }
}
"#,
    );
}

#[test]
fn comb_module_with_has_reset_in_port_type_and_interface_arg_specializes_widths() {
    let design = elaborate_ok(
        r#"
module CombWidth(clk: Clock) {
  input d(Dynamic(clk)): Bits(if clk.hasReset { 8 } else { 4 });
  output q(Dynamic(clk)): Bits(if clk.hasReset { 8 } else { 4 });
} {
  assign q = d;
}

module CombIfaceWidth(clk: Clock) {
  input d(Dynamic(clk)): Bits(if clk.hasReset { 8 } else { 4 });
  provides bus: Decoupled(Bits(if clk.hasReset { 8 } else { 4 }), clk);
} {
  logic w(Dynamic(clk)): Bits(if clk.hasReset { 8 } else { 4 }) = d;
  assign bus.req = Option(Bits(if clk.hasReset { 8 } else { 4 })).Valid(w);
}

@top
module Top(clk: Clock(reset: sync), aux: Clock) {
  input d8(Dynamic(clk)): Bits(8);
  input d4(Dynamic(aux)): Bits(4);
  input r8(Dynamic(clk)): Bits(1);
  input r4(Dynamic(aux)): Bits(1);
  output q8(Dynamic(clk)): Bits(8);
  output q4(Dynamic(aux)): Bits(4);
  output i8(Dynamic(clk)): Bits(8);
  output i4(Dynamic(aux)): Bits(4);
} {
  mod w_rst = CombWidth(clk);
  mod w_no = CombWidth(aux);
  mod i_rst = CombIfaceWidth(clk);
  mod i_no = CombIfaceWidth(aux);
  assign {
    w_rst.d = d8;
    q8 = w_rst.q;
    w_no.d = d4;
    q4 = w_no.q;
    i_rst.d = d8;
    i_rst.bus.ready = r8;
    i8 = match i_rst.bus.req {
      Valid(v) => v,
      Invalid => 0#8,
    };
    i_no.d = d4;
    i_no.bus.ready = r4;
    i4 = match i_no.bus.req {
      Valid(v) => v,
      Invalid => 0#4,
    };
  }
}
"#,
    );
    assert_full_pipeline(&design);

    let width_mods: Vec<_> = design
        .modules
        .iter()
        .filter(|m| m.source_name == "CombWidth")
        .collect();
    assert_eq!(width_mods.len(), 2, "{width_mods:?}");
    let mut cw_widths: Vec<u32> = width_mods
        .iter()
        .map(|m| m.signals.iter().find(|s| s.name == "q").unwrap().width)
        .collect();
    cw_widths.sort_unstable();
    assert_eq!(cw_widths, vec![4, 8]);

    let iface_mods: Vec<_> = design
        .modules
        .iter()
        .filter(|m| m.source_name == "CombIfaceWidth")
        .collect();
    assert_eq!(iface_mods.len(), 2, "{iface_mods:?}");
    let mut ci_widths: Vec<u32> = iface_mods
        .iter()
        .map(|m| m.signals.iter().find(|s| s.name == "d").unwrap().width)
        .collect();
    ci_widths.sort_unstable();
    assert_eq!(ci_widths, vec![4, 8]);
}

#[test]
fn sdiv_and_srem_emit_single_divider_are_latch_free_in_comb_and_preserve_gated_clock() {
    let design = elaborate_ok(
        r#"
@top
module SdivSrem(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  input c(Dynamic(clk)): Bits(1);
  input a(Dynamic(clk)): Int(8);
  input b(Dynamic(clk)): Int(8);
  output out(Dynamic(clk)): Int(8);
  output rem(Dynamic(clk)): Int(8);
  output comb_out(Dynamic(clk)): Int(8);
  output gated_out(Dynamic(clk)): Int(8);
} {
  assign out = a.sdiv(b);
  assign rem = (a + 1#8).srem(b + 1#8);
  comb {
    if c {
      comb_out = a.sdiv(b);
    } else {
      comb_out = 0#8;
    }
  }
  let g = clk.gate(en);
  logic ga(Dynamic(g)): Int(8) = a;
  logic gb(Dynamic(g)): Int(8) = b;
  assign gated_out = Reg((ga + 1#8).sdiv(gb + 1#8));
}
"#,
    );
    assert_full_pipeline(&design);

    let top = &design.modules[0];
    // 2 `.sdiv` calls (assign out + Reg(...)) + 1 in comb_out = 3 Bin::Div (not 6!), and 1 Bin::Rem (not 2!).
    assert_eq!(
        count_module_binary_ops(top, neo_ir::BinaryOp::Div),
        3,
        "Expected 1 Div per .sdiv(): {:?}",
        top.assigns
    );
    assert_eq!(
        count_module_binary_ops(top, neo_ir::BinaryOp::Rem),
        1,
        "Expected 1 Rem for .srem(): {:?}",
        top.assigns
    );

    let en = signal_named(top, "en");
    let conds: Vec<_> = seq_stmts(top).into_iter().filter_map(if_signal).collect();
    assert_eq!(
        conds,
        vec![en],
        "Expected Reg((ga + 1#8).sdiv(gb + 1#8)) to preserve gate enable `en`"
    );
}

#[test]
fn operations_zero_width_and_oob_slice_guards_when_check_bypassed() {
    let res = elaborate_unchecked(
        r#"
@top
module ZeroOps(t: Timing) {
  input x(t): Bits(4);
  input zero(t): Bits(0);
  input z(t): Int(0);
  output s0(t): Bits(0);
  output p0(t): Option(Bits(0));
  output d0(t): Int(0);
} {
  assign s0 = x.selectSlice(0#0, 0);
  assign p0 = zero.priorityEncode();
  assign d0 = z.sdiv(z);
}
"#,
    );
    let design = res
        .design
        .unwrap_or_else(|| panic!("Expected valid IR for 0-width guards: {:?}", res.diagnostics));
    assert_full_pipeline(&design);

    let oob_res = elaborate_unchecked(
        r#"
@top
module OobSlice(t: Timing) {
  input x(t): Bits(4);
  output y(t): Bits(8);
} {
  assign y = x.selectSlice(0#1, 8);
}
"#,
    );
    assert!(oob_res.design.is_none());
    assert!(
        oob_res
            .diagnostics
            .iter()
            .any(|d| d.code == "elab_invalid_arg" && d.severity == Severity::Error),
        "{:?}",
        oob_res.diagnostics
    );
}

#[test]
fn large_array_mixed_reset_and_reg_cycles_with_logic_init() {
    let design = elaborate_ok(
        r#"
@top
module LargeArrayAndChain(clk: Clock(reset: sync)) {
  input v(Dynamic(clk)): Int(8);
  output arr_out(Dynamic(clk)): Array(Option(Int(8)), 256);
  output elem_out(Dynamic(clk)): Option(Int(8));
  output pipe_out(Dynamic(clk)): Int(8);
} {
  logic INIT: Int(8) = 42#8;
  logic dummy0(Dynamic(clk)): Int(8) = v + 1#8;
  logic dummy1(Dynamic(clk)): Int(8) = v + 2#8;
  logic dummy2(Dynamic(clk)): Int(8) = v + 3#8;
  logic dummy3(Dynamic(clk)): Int(8) = v + 4#8;
  reg arr(Dynamic(clk)): Array(Option(Int(8)), 256);
  seq clk {
    for i in 0..256 {
      arr[i] = Option(Int(8)).Valid(v);
    }
  }
  assign arr_out = arr;
  assign elem_out = arr[10];
  assign pipe_out = Reg(v + dummy0 - dummy0 + dummy1 - dummy1 + dummy2 - dummy2 + dummy3 - dummy3, cycles: 512, reset: INIT);
}
"#,
    );
    assert_full_pipeline(&design);

    let top = &design.modules[0];
    // 256 Option tags (reset) + 256 Int(8) payloads (unreset) + 512 pipeline Regs (reset) = 1024 Regs.
    let reg_count = top
        .signals
        .iter()
        .filter(|s| s.kind == SignalKind::Reg)
        .count();
    assert_eq!(reg_count, 1024, "Expected 1024 Regs, got {reg_count}");

    let reset_block_assigns: usize = top
        .seq_blocks
        .iter()
        .filter_map(|b| b.reset.as_ref())
        .map(|r| r.stmts.len())
        .sum();
    // 256 element tag resets + 512 pipeline Reg resets = 768.
    assert_eq!(
        reset_block_assigns, 768,
        "Expected 768 reset assignments, got {reset_block_assigns}"
    );
}

#[test]
fn mismatched_reg_reset_width_reports_elab_type_error_without_panicking() {
    let res = elaborate_unchecked(
        r#"
@top
module BadResetWidth(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): Int(8);
  output q(Dynamic(clk)): Int(8);
} {
  reg r(Dynamic(clk)): Int(8) = 1#4;
  seq clk { r = d; }
  assign q = r;
}
"#,
    );
    assert!(res.design.is_none());
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "elab_type_error" && d.severity == Severity::Error),
        "{:?}",
        res.diagnostics
    );
}

#[test]
fn synchronize_elaborates_unreset_flop_chain_stages_and_gate_enable() {
    let design = elaborate_ok(
        r#"
@top
module SyncChainTop(clk_a: Clock(reset: async), clk_b: Clock) {
  input flag_a(Dynamic(clk_a)): Bits(1);
  input en_b(Dynamic(clk_b)): Bits(1);
  output y2(Dynamic(clk_b)): Bits(1);
  output y3(Dynamic(clk_b)): Bits(1);
  output y_gated(Dynamic(clk_b)): Bits(1);
  output y_reset_clk_unreset(Dynamic(clk_b)): Bits(1);
} {
  let g = clk_b.gate(en_b);
  let clk_b_r = clk_b.withResetFrom(clk_a);
  assign y2 = Synchronize(flag_a, clk_b);
  assign y3 = Synchronize(flag_a, clk_b, stages: 3);
  assign y_gated = Synchronize(flag_a, g);
  assign y_reset_clk_unreset = Synchronize(flag_a, clk_b_r);
}
"#,
    );
    let (sv, firrtl, _) = assert_full_pipeline(&design);

    let top = &design.modules[0];
    let sync_regs: Vec<_> = top
        .signals
        .iter()
        .filter(|s| s.kind == SignalKind::Reg && s.name.starts_with("flag_a_sync_"))
        .collect();
    // y2 (2) + y3 (3) + y_gated (2) + y_reset_clk_unreset (2) = 9 synchronizer flops
    assert_eq!(sync_regs.len(), 9, "expected 9 sync flops, got: {sync_regs:?}");

    // Synchronizer flops must remain unreset even when `dst_clk` is `withResetFrom`.
    let sync_reg_ids: std::collections::HashSet<_> = sync_regs.iter().map(|s| s.id).collect();
    for sb in &top.seq_blocks {
        if let Some(rst) = &sb.reset {
            for stmt in &rst.stmts {
                if let Stmt::Assign { lhs, .. } = stmt {
                    assert!(
                        !sync_reg_ids.contains(&lhs.signal()),
                        "synchronizer flop {:?} must not be reset: {:?}",
                        lhs.signal(),
                        rst
                    );
                }
            }
        }
    }

    // Gated synchronizer flops must be wrapped under `if en_b`.
    let en_b = signal_named(top, "en_b");
    let gated_ifs = seq_stmts(top)
        .into_iter()
        .filter_map(if_signal)
        .filter(|&s| s == en_b)
        .count();
    assert_eq!(gated_ifs, 2, "expected 2 gated sync stages under en_b");

    assert!(sv.contains("flag_a_sync_1"), "{sv}");
    assert!(firrtl.contains("flag_a_sync_1"), "{firrtl}");
}

#[test]
fn with_reset_from_elaborates_deduped_sync_chain_partitions_resets_and_wires_children() {
    // 1. Active-low `@top` async reset source, deduplicated synchronizer, partitioned
    //    seq_blocks, inline `withResetFrom`, ModuleIo::Let, `Reg(x, reset: v)`,
    //    clocked `assert(...)`, child `_async` specialization, and chaining into `clk_c`.
    let design = elaborate_ok(
        r#"
module ChildCounter(clk: Clock) where clk.hasReset {
  input inc(Dynamic(clk)): Bits(1);
  output reg cnt(Dynamic(clk)): Int(8) = 0#8;
} {
  seq clk {
    if inc {
      cnt = cnt + 1#8;
    }
  }
}

@top
module TopResetSyncAsync(
  clk_a: Clock(reset: async, active: low),
  clk_b: Clock,
  clk_c: Clock,
) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input inc_b(Dynamic(clk_b)): Bits(1);
  input din_b(Dynamic(clk_b)): Int(8);
  output reg out_io(Dynamic(clk_b_r)): Int(8) = 1#8;
  output out_inline(Dynamic(clk_b)): Int(8);
  output out_reg(Dynamic(clk_b)): Int(8);
  output out_child(Dynamic(clk_b)): Int(8);
  output out_chain(Dynamic(clk_c)): Int(8);
} {
  reg r_inline(Dynamic(clk_b.withResetFrom(clk_a))): Int(8) = 2#8;
  logic din_r(Dynamic(clk_b_r)): Int(8) = din_b;
  let clk_c_r = clk_c.withResetFrom(clk_b_r);
  reg r_chain(Dynamic(clk_c_r)): Int(8) = 3#8;
  mod child = ChildCounter(clk_b.withResetFrom(clk_a));
  assign child.inc = inc_b;

  seq clk_b_r {
    if inc_b {
      out_io = out_io + 1#8;
      r_inline = r_inline + 1#8;
    }
  }
  seq clk_c_r {
    r_chain = r_chain + 1#8;
  }

  assign out_inline = r_inline;
  assign out_reg = Reg(din_r, reset: 7#8);
  assign out_child = child.cnt;
  assign out_chain = r_chain;
}
"#,
    );
    let (sv, firrtl, _) = assert_full_pipeline(&design);

    let top = design
        .modules
        .iter()
        .find(|m| m.name == "TopResetSyncAsync")
        .expect("TopResetSyncAsync module");
    // Deduplicated `_clk_b_rst_sync_0` & `_clk_b_rst_sync_1`, plus chained `_clk_c_rst_sync_0` & `_clk_c_rst_sync_1`.
    let sync0_count = top
        .signals
        .iter()
        .filter(|s| s.name == "_clk_b_rst_sync_0")
        .count();
    let sync1 = signal_named(top, "_clk_b_rst_sync_1");
    let sync_c1 = signal_named(top, "_clk_c_rst_sync_1");
    assert_eq!(sync0_count, 1, "expected deduplicated _clk_b_rst_sync_0");

    // Synchronizer flops themselves have Async reset from `clk_a`'s active-high reset wire.
    let clk_b = signal_named(top, "clk_b");
    let clk_c = signal_named(top, "clk_c");
    assert!(
        top.seq_blocks.iter().any(|sb| {
            sb.clock == clk_b
                && sb
                    .reset
                    .as_ref()
                    .is_some_and(|r| r.kind == neo_ir::IrResetKind::Async && r.signal != sync1)
        }),
        "expected async-reset seq block on clk_b for _clk_b_rst_sync_*"
    );
    assert!(
        top.seq_blocks.iter().any(|sb| {
            sb.clock == clk_b
                && sb
                    .reset
                    .as_ref()
                    .is_some_and(|r| r.kind == neo_ir::IrResetKind::Async && r.signal == sync1)
        }),
        "expected seq block on clk_b reset by _clk_b_rst_sync_1"
    );
    assert!(
        top.seq_blocks.iter().any(|sb| {
            sb.clock == clk_c
                && sb
                    .reset
                    .as_ref()
                    .is_some_and(|r| r.kind == neo_ir::IrResetKind::Async && r.signal == sync_c1)
        }),
        "expected chained seq block on clk_c reset by _clk_c_rst_sync_1"
    );

    // Child module specialized with `_async` and its reset port wired to `_clk_b_rst_sync_1`.
    let child_inst = &top.instances[0];
    let child_mod = design.module(child_inst.module).expect("child module");
    assert!(
        child_mod.name.contains("async"),
        "expected async specialization of ChildCounter, got {}",
        child_mod.name
    );
    assert!(
        child_inst
            .connections
            .iter()
            .any(|(port, sig)| port.contains("rst") && *sig == sync1),
        "expected child reset port wired to _clk_b_rst_sync_1: {:?}",
        child_inst.connections
    );

    // Signal order invariant for FIRRTL: `_clk_b_rst_sync_1` must be declared before `r_inline`.
    let pos_sync1 = firrtl
        .find("regreset _clk_b_rst_sync_1")
        .expect("firrtl _clk_b_rst_sync_1");
    let pos_r_inline = firrtl.find("regreset r_inline").expect("firrtl r_inline");
    assert!(
        pos_sync1 < pos_r_inline,
        "FIRRTL declaration-before-use violated:\n{firrtl}"
    );
    assert!(sv.contains("always_ff @(posedge clk_b or posedge _clk_b_rst_sync_1)"));

    // 2. Clocked property on `withResetFrom` carries `_clk_b_rst_sync_1` in SV & IR.
    let prop_design = elaborate_ok(
        r#"
@top
module PropResetSync(clk_a: Clock(reset: async), clk_b: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input d(Dynamic(clk_b)): Int(8);
  output reg q(Dynamic(clk_b_r)): Int(8) = 0#8;
} {
  seq clk_b_r {
    q = d;
    assert(q != 255#8, "q ok");
  }
}
"#,
    );
    let prop_top = &prop_design.modules[0];
    let prop_sync1 = signal_named(prop_top, "_clk_b_rst_sync_1");
    assert_eq!(prop_top.properties.len(), 1);
    assert_eq!(prop_top.properties[0].reset, Some(prop_sync1));
    let prop_sv = emit_sv(&prop_design, &SvOptions::default());
    assert!(
        prop_sv.contains("if (!_clk_b_rst_sync_1)"),
        "expected assertion gated by _clk_b_rst_sync_1:\n{prop_sv}"
    );

    // 3. Active-high `@top` sync reset source also works with `withResetFrom`
    //    and suppresses Verilator's mixed sync/async reset lint warning.
    let sync_src_design = elaborate_ok(
        r#"
@top
module TopResetSyncFromSync(clk_a: Clock(reset: sync), clk_b: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input din_a(Dynamic(clk_a)): Int(8);
  input din_b(Dynamic(clk_b)): Int(8);
  output reg qa(Dynamic(clk_a)): Int(8) = 1#8;
  output reg q(Dynamic(clk_b_r)): Int(8) = 4#8;
} {
  seq clk_a {
    qa = din_a;
  }
  seq clk_b_r {
    q = din_b;
  }
}
"#,
    );
    let (sync_sv, _, _) = assert_full_pipeline(&sync_src_design);
    let sync_top = &sync_src_design.modules[0];
    let sync_rst1 = signal_named(sync_top, "_clk_b_rst_sync_1");
    let clk_b_sig = signal_named(sync_top, "clk_b");
    assert!(
        sync_top.seq_blocks.iter().any(|sb| {
            sb.clock == clk_b_sig
                && sb
                    .reset
                    .as_ref()
                    .is_some_and(|r| r.kind == neo_ir::IrResetKind::Async && r.signal == sync_rst1)
        }),
        "expected q to reset via _clk_b_rst_sync_1"
    );
    assert!(
        sync_sv.contains("/* verilator lint_off SYNCASYNCNET */"),
        "expected SYNCASYNCNET lint suppression in SV:\n{sync_sv}"
    );
}

#[test]
fn divided_clocks_lower_lazily_share_counters_and_wire_child_modules() {
    let src = r#"
module Downsample(ts: Timing, fast: Clock)
where ts.clock == fast.divide(2) {
  input x(ts.on(fast)): Int(8);
  output reg y(ts + 1): Int(8) = 0#8;
} {
  seq ts.clock {
    y = x;
  }
}

module DivRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(2), 1);
  output rdata(Dynamic(clk)): Array(Bits(8), 1);
  input waddr(Dynamic(clk)): Array(Bits(2), 1);
  input wdata(Dynamic(clk)): Array(Bits(8), 1);
  input wmask(Dynamic(clk)): Array(Bits(1), 1);
} {
  memory(clk, 4, true, 0);
}

@top
module DivTop(
  fast: Clock(reset: sync),
  aux: Clock,
) {
  let slow = fast.divide(2);
  let ts = Timing(slow);
  input en(Dynamic(fast)): Bits(1);
  input x(Dynamic(fast)): Int(8);
  input x_s(ts.on(fast)): Int(8);
  output out_c4(Dynamic(fast)): Int(8);
  output out_p0(Dynamic(fast)): Int(8);
  output out_p2(Dynamic(fast)): Int(8);
  output out_m3(Dynamic(fast)): Int(8);
  output out_child(Dynamic(fast)): Int(8);
  output out_dg(Dynamic(fast)): Int(8);
  output out_gd(Dynamic(fast)): Int(8);
  output out_reg(Dynamic(fast)): Int(8);
  output out_ram(Dynamic(fast)): Bits(8);
  output out_aux(Dynamic(aux)): Int(8);
} {
  // 1. Lazy composition: `c2` is never used directly, so only `_fast_div4_cnt` is emitted.
  let c2 = fast.divide(2);
  let c4 = c2.divide(2);
  reg r_c4(Dynamic(c4)): Int(8) = 0#8;
  seq c4 { r_c4 = x; }

  // 2. Shared counter across phases: `phase: 0` and `phase: 2` reuse the single `_fast_div4_cnt`.
  let d4_p0 = fast.divide(4, phase: 0);
  let d4_p2 = fast.divide(4, phase: 2);
  reg r_p0(Dynamic(d4_p0)): Int(8) = 0#8;
  reg r_p2(Dynamic(d4_p2)): Int(8) = 0#8;
  seq d4_p0 { r_p0 = x; }
  seq d4_p2 { r_p2 = x; }

  // 3. Non-power-of-two divider `divide(3, phase: 1)` plus clocked `assert`.
  let m3 = fast.divide(3, phase: 1);
  reg r_m3(Dynamic(m3)): Int(8) = 0#8;
  seq m3 {
    assert(r_m3 >= 0#8, "nonnegative");
    r_m3 = r_m3 + 1#8;
  }

  // 4. Child module specialization on `fast.divide(2)` (`ts_clk_en` wired to `_fast_div2_p0_en`).
  mod down = Downsample(ts, fast);
  assign down.x = x_s;

  // 5. Composition with `.gate(en)` in both orders, and `.withResetFrom(fast)` on `aux.divide(2)`.
  let dg = fast.divide(2).gate(en);
  let gd = fast.gate(en).divide(2);
  reg r_dg(Dynamic(dg)): Int(8) = 0#8;
  reg r_gd(Dynamic(gd)): Int(8) = 0#8;
  seq dg { r_dg = x; }
  seq gd { r_gd = x; }

  // 6. `Reg(val)` on a divided clock uses `_fast_div2_p0_en` and divides step count.
  logic slow_in(ts): Int(8) = x_s;
  assign out_reg = Reg(slow_in, reset: 0#8);

  // 7. `memory` on a divided clock receives `_fast_div2_p0_en` on its `clk_en` port.
  mod ram = DivRam(slow);
  comb {
    ram.raddr[0] = 0#2;
    ram.waddr[0] = 0#2;
    ram.wdata[0] = x.castTo(Bits(8));
    ram.wmask[0] = en;
  }

  // 8. Divided clock with synchronized reset from another clock.
  let aux_r = aux.divide(2).withResetFrom(fast);
  reg r_aux(Dynamic(aux_r)): Int(8) = 5#8;
  seq aux_r { r_aux = r_aux + 1#8; }

  assign {
    out_c4 = r_c4;
    out_p0 = r_p0;
    out_p2 = r_p2;
    out_m3 = r_m3;
    out_child = down.y;
    out_dg = r_dg;
    out_gd = r_gd;
    out_ram = ram.rdata[0];
    out_aux = r_aux;
  }
}
"#;
    let design = elaborate_ok(src);
    let sv = emit_sv(&design, &SvOptions::default());
    assert!(sv.contains("endmodule"), "{sv}");

    let top = design
        .modules
        .iter()
        .find(|m| m.name == "DivTop")
        .expect("DivTop");

    // Unused intermediate `c2` (`fast.divide(2)`) was NOT directly used, whereas `slow` WAS used
    // (by `down`, `out_reg`, `ram`), so `_fast_div2_cnt` exists once and `_fast_div4_cnt` exists once.
    let div4_cnts = top
        .signals
        .iter()
        .filter(|s| s.name.starts_with("_fast_div4_cnt"))
        .count();
    assert_eq!(div4_cnts, 1, "expected 1 shared _fast_div4_cnt, got {:?}", top.signals);
    assert!(
        top.signals.iter().any(|s| s.name == "_fast_div4_p0_en"),
        "expected _fast_div4_p0_en"
    );
    assert!(
        top.signals.iter().any(|s| s.name == "_fast_div4_p2_en"),
        "expected _fast_div4_p2_en"
    );
    assert!(
        top.signals.iter().any(|s| s.name == "_fast_div3_p1_en"),
        "expected _fast_div3_p1_en"
    );

    // Separate test: purely intermediate `c2 = fast.divide(2); c4 = c2.divide(2)` with `c2` NEVER
    // materialized emits NO `_fast_div2_cnt` at all.
    let lazy_design = elaborate_ok(
        r#"
@top
module LazyOnlyDiv4(fast: Clock(reset: sync)) {
  input x(Dynamic(fast)): Int(8);
  output reg q(Dynamic(fast)): Int(8) = 0#8;
} {
  let c2 = fast.divide(2);
  let c4 = c2.divide(2);
  reg r(Dynamic(c4)): Int(8) = 0#8;
  seq c4 { r = x; }
  seq fast { q = r; }
}
"#,
    );
    let (_, _, _) = assert_full_pipeline(&lazy_design);
    let lazy_top = &lazy_design.modules[0];
    assert!(
        !lazy_top.signals.iter().any(|s| s.name.contains("div2_cnt")),
        "unused intermediate divide(2) must not emit _div2_cnt: {:?}",
        lazy_top.signals
    );
    assert!(
        lazy_top.signals.iter().any(|s| s.name == "_fast_div4_cnt"),
        "composed divide(4) must emit _fast_div4_cnt"
    );

    // Verify `Downsample` specialization received `ts_clk_en` wired to `_fast_div2_p0_en`.
    let div2_en = signal_named(top, "_fast_div2_p0_en");
    let down_inst = top
        .instances
        .iter()
        .find(|i| i.name == "down")
        .expect("down instance");
    assert!(
        down_inst
            .connections
            .iter()
            .any(|(p, s)| p == "ts_clk_en" && *s == div2_en),
        "expected down.ts_clk_en wired to _fast_div2_p0_en: {:?}",
        down_inst.connections
    );

    // Verify `DivRam` specialization received `clk_en` wired to `_fast_div2_p0_en`.
    let ram_inst = top
        .instances
        .iter()
        .find(|i| i.name == "ram")
        .expect("ram instance");
    assert!(
        ram_inst
            .connections
            .iter()
            .any(|(p, s)| p == "clk_en" && *s == div2_en),
        "expected ram.clk_en wired to _fast_div2_p0_en: {:?}",
        ram_inst.connections
    );

    // Verify clocked property on `m3` is gated by `_fast_div3_p1_en`.
    assert_eq!(top.properties.len(), 1);
    assert!(
        sv.contains("~_fast_div3_p1_en"),
        "expected property on m3 gated by _fast_div3_p1_en:\n{sv}"
    );

    // Verify `aux.divide(2).withResetFrom(fast)` counter resets with `_aux_rst_sync_1`.
    let aux_rst_sync = signal_named(top, "_aux_rst_sync_1");
    let aux_cnt = signal_named(top, "_aux_div2_cnt");
    let aux_blk = top
        .seq_blocks
        .iter()
        .find(|sb| sb.reset.as_ref().is_some_and(|r| r.signal == aux_rst_sync))
        .expect("seq block reset by _aux_rst_sync_1");
    assert!(
        aux_blk
            .reset
            .as_ref()
            .unwrap()
            .stmts
            .iter()
            .any(|st| matches!(st, Stmt::Assign { lhs, .. } if lhs.signal() == aux_cnt)),
        "expected _aux_div2_cnt reset by _aux_rst_sync_1"
    );
}

#[test]
fn module_clock_outputs_clock_mode_and_external_pll_osc_elaborate() {
    let elab_with_mode = |src: &str, mode: ClockMode| -> IrDesign {
        let (ws, prog, checked) = load_and_check_single(src);
        assert!(
            !checked.has_errors(),
            "check errors:\n{}",
            DiagnosticFormatter::new(false).format_all(&checked.diagnostics, ws.source_db())
        );
        let res = elaborate_with_options(&prog, &checked, None, ElabOptions { clock_mode: mode });
        assert!(
            res.diagnostics.is_empty() && res.design.is_some(),
            "elab errors:\n{}",
            DiagnosticFormatter::new(false).format_all(&res.diagnostics, ws.source_db())
        );
        let design = res.design.unwrap();
        verify_design(&design).expect("verify_design");
        design
    };

    // 1. RTL `ClockDiv` with chained clock outputs + `gate(en)` on `sync` and `async` resets.
    let rtl_src = r#"
module ChainDiv(clk_in: Clock) {
  output c2: Clock = clk_in.divide(2);
  output c4: Clock = c2.divide(2);
  output reg q(Dynamic(c4)): Int(8) = 0#8;
} {
  seq c4 { q = q + 1#8; }
}

@top
module Top(
  clk_s: Clock(reset: sync),
  clk_a: Clock(reset: async),
) {
  input en_s(Dynamic(clk_s)): Bits(1);
  input en_a(Dynamic(clk_a)): Bits(1);
  output q_div(Dynamic(clk_s)): Int(8);
  output q_gs(Dynamic(clk_s)): Int(8);
  output q_ga(Dynamic(clk_a)): Int(8);
} {
  mod cd = ChainDiv(clk_s);
  reg r(Dynamic(cd.c4)): Int(8) = 0#8;
  seq cd.c4 { r = r + 1#8; }
  assign q_div = r + cd.q;

  let gs = clk_s.gate(en_s);
  reg r_gs(Dynamic(gs)): Int(8) = 0#8;
  seq gs { r_gs = r_gs + 1#8; }
  assign q_gs = r_gs;

  let ga = clk_a.gate(en_a);
  reg r_ga(Dynamic(ga)): Int(8) = 0#8;
  seq ga { r_ga = r_ga + 1#8; }
  assign q_ga = r_ga;
}
"#;
    let en_design = elab_with_mode(rtl_src, ClockMode::Enable);
    assert!(
        !en_design
            .modules
            .iter()
            .any(|m| matches!(m.implementation, neo_ir::Implementation::ClockGate)),
        "enable mode must not emit neo_clock_gate"
    );
    let en_cdiv = en_design
        .modules
        .iter()
        .find(|m| m.source_name == "ChainDiv")
        .expect("ChainDiv");
    assert!(en_cdiv.port_by_name("c2_en").is_some());
    assert!(en_cdiv.port_by_name("c4_en").is_some());
    assert_full_pipeline(&en_design);

    let clk_design = elab_with_mode(rtl_src, ClockMode::Clock);
    assert!(
        clk_design
            .modules
            .iter()
            .any(|m| m.name == "neo_clock_gate"
                && matches!(m.implementation, neo_ir::Implementation::ClockGate)),
        "clock mode must emit neo_clock_gate"
    );
    let clk_cdiv = clk_design
        .modules
        .iter()
        .find(|m| m.source_name == "ChainDiv")
        .expect("ChainDiv");
    assert!(matches!(
        clk_cdiv
            .port_by_name("c4")
            .and_then(|p| clk_cdiv.signal(p.signal))
            .map(|s| &s.hw_type),
        Some(HwType::Clock)
    ));
    let clk_top = clk_design
        .modules
        .iter()
        .find(|m| m.name == "Top")
        .expect("Top");
    // Sync-reset gate ORs enable with sync reset; async-reset gate does not.
    assert!(
        clk_top
            .signals
            .iter()
            .any(|s| s.name.contains("_clk_s_gate_rst_")),
        "expected sync reset OR wire for clk_s gate"
    );
    assert!(
        !clk_top
            .signals
            .iter()
            .any(|s| s.name.contains("_clk_a_gate_rst_")),
        "async reset gate must not emit OR reset override"
    );
    let sv = emit_sv(&clk_design, &SvOptions::default());
    assert!(sv.contains("module neo_clock_gate"), "SV:\n{sv}");
    let firrtl_err = emit_firrtl(&clk_design, &FirrtlOptions::default()).unwrap_err();
    assert!(
        firrtl_err
            .to_string()
            .contains("clock-mode gate modules require SystemVerilog"),
        "expected clock-mode gate error, got: {firrtl_err}"
    );

    // 2. External `Pll` (`sync` vs `async` reset) and `Osc` + `withResetFrom`.
    let ext_src = r#"
module Pll(clk_in: Clock) {
  output clk_out: Clock(family: clk_in, divide: 2);
} {
  external(clk_in, clk_out);
}

module Osc() {
  output clk_out: Clock;
} {
  external(clk_out);
}

@top
module ExtTop(
  clk_s: Clock(reset: sync),
  clk_a: Clock(reset: async),
) {
  output q_s(Dynamic(clk_s)): Int(8);
  output q_a(Dynamic(clk_a)): Int(8);
  output q_osc(Dynamic(clk_s)): Bits(1);
} {
  mod pll_s = Pll(clk_s);
  reg rs(Dynamic(pll_s.clk_out)): Int(8) = 7#8;
  seq pll_s.clk_out { rs = rs + 1#8; }
  assign q_s = rs;

  mod pll_a = Pll(clk_a);
  reg ra(Dynamic(pll_a.clk_out)): Int(8) = 3#8;
  seq pll_a.clk_out { ra = ra + 1#8; }
  assign q_a = ra;

  mod osc = Osc();
  let c_osc = osc.clk_out.withResetFrom(clk_s);
  reg r_osc(Dynamic(c_osc)): Bits(1) = 1#1;
  seq c_osc { r_osc = 0#1; }
  assign q_osc = Synchronize(r_osc, clk_s);
}
"#;
    let ext_design = elab_with_mode(ext_src, ClockMode::Enable);
    let ext_top = ext_design
        .modules
        .iter()
        .find(|m| m.name == "ExtTop")
        .expect("ExtTop");
    assert!(
        ext_top
            .signals
            .iter()
            .any(|s| s.name == "_clk_s_rst_stretched"),
        "expected sync reset stretcher for pll_s"
    );
    assert!(
        !ext_top
            .signals
            .iter()
            .any(|s| s.name == "_clk_a_rst_stretched"),
        "async PLL must not emit a reset stretcher"
    );
    assert!(
        ext_top
            .signals
            .iter()
            .any(|s| s.name == "_osc_clk_out_rst_sync_1"),
        "expected 2-FF synchronizer for osc.clk_out.withResetFrom(clk_s)"
    );
}

#[test]
fn multibit_cdc_builtins_and_dual_clock_memory_elaborate() {
    let cdc_src = r#"
struct Pair {
  hi: Bits(3),
  lo: Int(5),
}

@top
module CdcElabTop(clk_a: Clock(reset: sync), clk_b: Clock(reset: async)) {
  input en_a(Dynamic(clk_a)): Bits(1);
  input en_b(Dynamic(clk_b)): Bits(1);
  input pair_in(Dynamic(clk_a)): Pair;
  input hs_push(Dynamic(clk_a)): Bits(1);
  input tok_push(Dynamic(clk_a)): Bits(1);
  input f4_push(Dynamic(clk_a)): Bits(1);
  input f4_data(Dynamic(clk_a)): Int(8);
  consumes fifo2_in: Decoupled(Int(8), clk_a);
  provides fifo2_out: Decoupled(Int(8), clk_b);
  consumes fifo_tok_in: Decoupled(Bits(0), clk_a);
  provides fifo_tok_out: Decoupled(Bits(0), clk_b);
  output hs_ready(Dynamic(clk_a)): Bits(1);
  output hs_seen(Dynamic(clk_b)): Bits(1);
  output tok_ready(Dynamic(clk_a)): Bits(1);
  output tok_seen(Dynamic(clk_b)): Bits(1);
  output f4_ready(Dynamic(clk_a)): Bits(1);
  output f4_seen(Dynamic(clk_b)): Int(8);
  output ucross0(Dynamic(clk_b)): Pair;
  output reg ucross2(Dynamic(clk_b)): Pair noreset;
  output gray8(Dynamic(clk_b)): Int(8);
  output gray1(Dynamic(clk_b)): Bits(1);
} {
  let g_a = clk_a.gate(en_a);
  let g_b = clk_b.gate(en_b);

  reg cnt8(Dynamic(clk_a)): Int(8) = 0#8;
  reg bit1(Dynamic(clk_a)): Bits(1) = 0#1;
  seq clk_a {
    cnt8 = cnt8 + 1#8;
    bit1 = ~bit1;
  }

  assign {
    ucross0 = UnsafeCross(pair_in, clk_b);
    gray8 = GraySync(cnt8, clk_b);
    gray1 = GraySync(bit1, g_b, stages: 3);
  }
  seq clk_b {
    ucross2 = UnsafeCross(pair_in, clk_b, stages: 2);
  }

  mod hs = HandshakeSync(Pair, g_a, clk_b, stages: 3);
  assign {
    hs.enq.req = if hs_push { .Valid(pair_in) } else { .Invalid };
    hs.deq.ready = 1#1;
    hs_ready = hs.enq.ready;
    hs_seen = match hs.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
  }

  mod hs_tok = HandshakeSync(Bits(0), clk_a, g_b);
  assign {
    hs_tok.enq.req = if tok_push { .Valid(0#0) } else { .Invalid };
    hs_tok.deq.ready = 1#1;
    tok_ready = hs_tok.enq.ready;
    tok_seen = match hs_tok.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
  }

  mod ff2 = AsyncFifo(Int(8), 2, clk_a, clk_b);
  connect(fifo2_in, ff2.enq);
  connect(ff2.deq, fifo2_out);

  mod ff4 = AsyncFifo(Int(8), 4, g_a, clk_b, stages: 3);
  assign {
    ff4.enq.req = if f4_push { .Valid(f4_data) } else { .Invalid };
    ff4.deq.ready = 1#1;
    f4_ready = ff4.enq.ready;
    f4_seen = match ff4.deq.req { Valid(v) => v, Invalid => 0#8 };
  }

  mod ff_tok = AsyncFifo(Bits(0), 4, clk_a, clk_b);
  connect(fifo_tok_in, ff_tok.enq);
  connect(ff_tok.deq, fifo_tok_out);
}
"#;
    let design = elaborate_ok(cdc_src);
    let (sv, firrtl, _stubs) = assert_full_pipeline(&design);
    assert!(sv.contains("module HandshakeSync"), "SV:\n{sv}");
    assert!(sv.contains("module AsyncFifo"), "SV:\n{sv}");
    assert!(firrtl.contains("module HandshakeSync"), "FIRRTL:\n{firrtl}");
    assert!(firrtl.contains("module AsyncFifo"), "FIRRTL:\n{firrtl}");
    let top = design
        .modules
        .iter()
        .find(|m| m.name == "CdcElabTop")
        .expect("CdcElabTop");
    assert!(
        top.signals.iter().any(|s| s.name.contains("_gray_tx_")),
        "expected GraySync launch flop on source domain"
    );
    assert!(
        top.signals.iter().any(|s| s.name.contains("_g2b_")),
        "expected log-depth Gray-to-binary wire for multi-bit GraySync"
    );
    assert!(
        top.signals.iter().any(|s| s.name.contains("_ucross_2")),
        "expected 2-stage UnsafeCross registers"
    );

    // Dual-clock synchronous and asynchronous-read memories (with gated read clock).
    let mem_src = r#"
module DualRam(wr_clk: Clock, rd_clk: Clock, sync_rd: Bool) {
  input raddr(Dynamic(rd_clk)): Array(Bits(4), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(16), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(4), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(16), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(2), 1);
} {
  memory(wr_clk, rd_clk, 16, sync_rd, 0);
}

@top
module DualRamTop(wr_clk: Clock, rd_clk: Clock) {
  input rd_en(Dynamic(rd_clk)): Bits(1);
  input wa(Dynamic(wr_clk)): Bits(4);
  input wd(Dynamic(wr_clk)): Bits(16);
  input ra(Dynamic(rd_clk)): Bits(4);
  output q_sync(Dynamic(rd_clk)): Bits(16);
  output q_comb(Dynamic(rd_clk)): Bits(16);
} {
  mod rs = DualRam(wr_clk, rd_clk.gate(rd_en), true);
  mod rc = DualRam(wr_clk, rd_clk, false);
  comb {
    rs.waddr[0] = wa;
    rs.wdata[0] = wd;
    rs.wmask[0] = "11";
    rs.raddr[0] = ra;
    rc.waddr[0] = wa;
    rc.wdata[0] = wd;
    rc.wmask[0] = "11";
    rc.raddr[0] = ra;
  }
  assign {
    q_sync = rs.rdata[0];
    q_comb = rc.rdata[0];
  }
}
"#;
    let mem_design = elaborate_ok(mem_src);
    let ram_mods: Vec<&IrModule> = mem_design
        .modules
        .iter()
        .filter(|m| m.name.starts_with("DualRam"))
        .collect();
    assert!(
        ram_mods.iter().any(|m| matches!(
            m.implementation,
            neo_ir::Implementation::Memory {
                synchronous: true,
                read_clock: Some(_),
                read_enable: Some(_),
                ..
            }
        )),
        "expected gated dual-clock sync memory: {ram_mods:?}"
    );
    assert!(
        ram_mods.iter().any(|m| {
            matches!(
                m.implementation,
                neo_ir::Implementation::Memory {
                    synchronous: false,
                    read_clock: None,
                    read_enable: None,
                    ..
                }
            ) && !m.ports.iter().any(|p| p.name == "rd_clk")
        }),
        "expected dual-clock async-read memory without unused rd_clk port: {ram_mods:?}"
    );
    let mem_sv = emit_sv(&mem_design, &SvOptions::default());
    assert!(mem_sv.contains("always @(posedge rd_clk) if (rd_clk_en) rdata <="), "{mem_sv}");
    assert!(mem_sv.contains("always @(posedge wr_clk) begin"), "{mem_sv}");
}

#[test]
fn long_300_else_if_and_512_element_explicit_array_elaborate_and_verify() {
    use std::fmt::Write;

    let mut src = String::from(
        r#"
module Helper(t: Timing) {
  input a(t): Int(8);
  output b(t): Int(8);
} {
  assign b = a + 1#8;
}

@top
module Top(clk: Clock(reset: sync)) {
  input sel(Dynamic(clk)): Int(10);
  input arr_in(Dynamic(clk)): Array(Int(8), 512);
  output y_expr(Dynamic(clk)): Int(10);
  output y_comb(Dynamic(clk)): Int(10);
  output y_arr(Dynamic(clk)): Array(Int(8), 512);
  output h_out(Dynamic(clk)): Int(8);
} {
  let t = Dynamic(clk);
  assign y_expr = "#,
    );
    for i in 0..300 {
        let _ = write!(src, "if sel == {i}#10 {{ {}#10 }} else ", (i + 3) & 1023);
    }
    src.push_str("{ 1023#10 };\n  comb {\n    ");
    for i in 0..300 {
        let _ = write!(src, "if sel == {i}#10 {{ y_comb = {}#10; }} else ", (i + 5) & 1023);
    }
    src.push_str("{ y_comb = 999#10; };\n  }\n  assign {\n");
    for i in 0..512 {
        let _ = writeln!(src, "    y_arr[{i}] = arr_in[{i}];");
    }
    src.push_str("  }\n");
    for i in 0..32 {
        let _ = writeln!(src, "  mod h{i} = Helper(t);");
        let _ = writeln!(src, "  assign h{i}.a = arr_in[{i}];");
    }
    src.push_str("  assign h_out = h0.b ^ h31.b;\n}\n");

    let design = elaborate_ok(&src);
    assert_full_pipeline(&design);
}
