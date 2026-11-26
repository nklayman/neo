use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_firrtl::{FirrtlOptions, emit_firrtl};
use neo_ir::{IrDesign, verify_design};
use neo_sv::{SvOptions, emit_sv};
use neo_workspace::{MemorySourceProvider, PhysicalSourceProvider, Workspace};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory that automatically cleans itself up on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("neo_sim_{prefix}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)
            .unwrap_or_else(|e| panic!("Failed to create temp dir {}: {e}", path.display()));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// =============================================================================
// Test Harness Helpers
// =============================================================================

fn compile_neo(source: &str) -> (IrDesign, String, String) {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program failed");
    let checked = check_program(&prog);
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
    let sv = emit_sv(&design, &SvOptions::default());
    let firrtl = emit_firrtl(&design, &FirrtlOptions::default())
        .unwrap_or_else(|e| panic!("emit_firrtl failed: {e}"));
    (design, sv, firrtl)
}

fn compile_neo_file(file_path: &Path) -> (IrDesign, String, String) {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws
        .load_project(file_path, &provider, None)
        .unwrap_or_else(|e| panic!("Failed to load {}: {e}", file_path.display()));
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "Check errors for {}:\n{}",
            file_path.display(),
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    if !res.diagnostics.is_empty() || res.design.is_none() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "Elaboration failed for {}:\n{}",
            file_path.display(),
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    }
    let design = res.design.unwrap();
    verify_design(&design).expect("verify_design failed");
    let sv = emit_sv(&design, &SvOptions::default());
    let firrtl = emit_firrtl(&design, &FirrtlOptions::default())
        .unwrap_or_else(|e| panic!("emit_firrtl failed for {}: {e}", file_path.display()));
    (design, sv, firrtl)
}

fn verilator_lint(sv: &str, top_module: &str, allow_unused_undriven: bool) {
    let dir = TempDir::new("vlint");
    let sv_path = dir.path().join("dut.sv");
    fs::write(&sv_path, sv).expect("write dut.sv");

    let mut cmd = Command::new("/usr/bin/verilator");
    cmd.arg("--lint-only")
        .arg("-Wall")
        .arg("--top-module")
        .arg(top_module)
        .arg("-Wno-DECLFILENAME");
    if allow_unused_undriven {
        cmd.arg("-Wno-UNUSEDSIGNAL").arg("-Wno-UNDRIVEN");
    }
    cmd.arg(&sv_path);

    let output = cmd.output().expect("failed to execute verilator");
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "verilator --lint-only failed for top `{top_module}` (status: {:?})\n\
             === STDERR ===\n{stderr}\n\
             === STDOUT ===\n{stdout}\n\
             === SV ===\n{sv}",
            output.status.code()
        );
    }
}

fn firtool_to_sv(firrtl: &str) -> String {
    let dir = TempDir::new("firtool");
    let fir_path = dir.path().join("dut.fir");
    fs::write(&fir_path, firrtl).expect("write dut.fir");

    let output = Command::new("/usr/local/bin/firtool")
        .arg("--format=fir")
        .arg("--verilog")
        .arg("--disable-all-randomization")
        .arg("--lowering-options=disallowLocalVariables,disallowPackedArrays")
        .arg(&fir_path)
        .output()
        .expect("failed to execute firtool");

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        panic!(
            "firtool failed (status: {:?})\n\
             === STDERR ===\n{stderr}\n\
             === STDOUT ===\n{stdout}\n\
             === FIRRTL ===\n{firrtl}",
            output.status.code()
        );
    }
    stdout
}

fn run_iverilog_tb(dut_sv: &str, tb_sv: &str) -> String {
    let dir = TempDir::new("ivl");
    let dut_path = dir.path().join("dut.sv");
    let tb_path = dir.path().join("tb.sv");
    let vvp_path = dir.path().join("sim.vvp");

    fs::write(&dut_path, dut_sv).expect("write dut.sv");
    fs::write(&tb_path, tb_sv).expect("write tb.sv");

    let compile = Command::new("/usr/bin/iverilog")
        .arg("-g2012")
        .arg("-o")
        .arg(&vvp_path)
        .arg(&dut_path)
        .arg(&tb_path)
        .output()
        .expect("failed to execute iverilog");

    if !compile.status.success() {
        let stdout = String::from_utf8_lossy(&compile.stdout);
        let stderr = String::from_utf8_lossy(&compile.stderr);
        panic!(
            "iverilog compile failed (status: {:?})\n\
             === STDERR ===\n{stderr}\n\
             === STDOUT ===\n{stdout}\n\
             === DUT SV ===\n{dut_sv}\n\
             === TB SV ===\n{tb_sv}",
            compile.status.code()
        );
    }

    let run = Command::new("/usr/bin/vvp")
        .arg(&vvp_path)
        .output()
        .expect("failed to execute vvp");

    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr);
    if !run.status.success() || !stdout.contains("PASS") || stdout.contains("FAIL") {
        panic!(
            "vvp simulation failed (status: {:?})\n\
             === STDOUT ===\n{stdout}\n\
             === STDERR ===\n{stderr}\n\
             === DUT SV ===\n{dut_sv}\n\
             === TB SV ===\n{tb_sv}",
            run.status.code()
        );
    }
    stdout
}

fn normalize_vvp_output(stdout: &str) -> String {
    stdout
        .lines()
        .filter(|line| !line.contains("$finish called"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn diff_sim(neo_src: &str, top_module: &str, tb_sv: &str) {
    let (_design, neo_sv_code, firrtl_code) = compile_neo(neo_src);
    verilator_lint(&neo_sv_code, top_module, false);
    let sv_out = normalize_vvp_output(&run_iverilog_tb(&neo_sv_code, tb_sv));
    let circt_sv = firtool_to_sv(&firrtl_code);
    let circt_out = normalize_vvp_output(&run_iverilog_tb(&circt_sv, tb_sv));
    assert_eq!(
        sv_out, circt_out,
        "2-way differential simulation output mismatch for `{top_module}`!\n\
         === neo-sv SV ===\n{neo_sv_code}\n\
         === firtool SV ===\n{circt_sv}"
    );
}

fn diff_sim_file(file_path: &Path, top_module: &str, tb_sv: &str) {
    let (_design, neo_sv_code, firrtl_code) = compile_neo_file(file_path);
    verilator_lint(&neo_sv_code, top_module, false);
    let sv_out = normalize_vvp_output(&run_iverilog_tb(&neo_sv_code, tb_sv));
    let circt_sv = firtool_to_sv(&firrtl_code);
    let circt_out = normalize_vvp_output(&run_iverilog_tb(&circt_sv, tb_sv));
    assert_eq!(
        sv_out, circt_out,
        "2-way differential simulation output mismatch for `{top_module}`!\n\
         === neo-sv SV ===\n{neo_sv_code}\n\
         === firtool SV ===\n{circt_sv}"
    );
}

fn examples_simple_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .join("examples/simple")
}

// =============================================================================
// 1. All 14 simple examples: Verilator --lint-only AND CIRCT firtool
// =============================================================================

#[test]
fn all_simple_examples_pass_verilator_lint_and_firtool() {
    let base = examples_simple_dir();
    let examples: &[(&str, bool)] = &[
        ("add/add.neo", false),
        ("array/array.neo", true),
        ("comb/comb.neo", false),
        ("enum/enum.neo", false),
        ("getters/getters.neo", false),
        ("imports/src/main.neo", false),
        ("interface/interface.neo", false),
        ("logic_functions/logic_functions.neo", false),
        ("module/module.neo", false),
        ("parameter_invariants/parameter_invariants.neo", true),
        ("select/select.neo", true),
        ("seq/seq.neo", false),
        ("struct/struct.neo", false),
        ("union/union.neo", true),
    ];

    for &(rel, allow_unused_undriven) in examples {
        let path = base.join(rel);
        let (design, sv, firrtl) = compile_neo_file(&path);

        assert!(
            !design.top_modules.is_empty(),
            "Example {rel} produced no top modules"
        );
        for &top_id in &design.top_modules {
            let top_mod = design.module(top_id).expect("top module exists");
            verilator_lint(&sv, &top_mod.name, allow_unused_undriven);
        }

        let circt_sv = firtool_to_sv(&firrtl);
        assert!(
            circt_sv.contains("endmodule"),
            "firtool produced empty SV for {rel}:\n{circt_sv}"
        );
    }
}

// =============================================================================
// 2. Differential Simulation 1: 1-variant union & tag-only union
// =============================================================================

#[test]
fn sim_one_variant_and_tag_only_unions() {
    let src = r#"
union Single {
  Only(Int(8)),
}

union Light {
  Red,
  Yellow,
  Green,
}

@top
module UnionEdge(t: Timing) {
  input s(t): Single,
  input light(t): Light,
  output out_s(t): Int(8),
  output out_l(t): Int(4),
} {
  comb {
    out_s = match s {
      Only(v) => v + 1#8,
    };
    out_l = match light {
      Red => 1#4,
      Yellow => 2#4,
      Green => 3#4,
    };
  }
}
"#;

    let tb = r#"
module tb;
  logic [7:0] s;
  logic [1:0] light;
  logic [7:0] out_s;
  logic [3:0] out_l;

  UnionEdge dut (
    .s(s),
    .light(light),
    .out_s(out_s),
    .out_l(out_l)
  );

  initial begin
    s = 8'd41; light = 2'd0; #1;
    if (out_s !== 8'd42) $display("FAIL: s=41 out_s=%0d", out_s);
    if (out_l !== 4'd1)  $display("FAIL: light=0 out_l=%0d", out_l);

    s = 8'd255; light = 2'd1; #1;
    if (out_s !== 8'd0)  $display("FAIL: s=255 out_s=%0d", out_s);
    if (out_l !== 4'd2)  $display("FAIL: light=1 out_l=%0d", out_l);

    s = 8'd0; light = 2'd2; #1;
    if (out_s !== 8'd1)  $display("FAIL: s=0 out_s=%0d", out_s);
    if (out_l !== 4'd3)  $display("FAIL: light=2 out_l=%0d", out_l);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "UnionEdge", tb);
}

// =============================================================================
// 3. Differential Simulation 2: 1-value all-zero enum + 1-element Array.select
// =============================================================================

#[test]
fn sim_one_value_enum_and_one_element_select() {
    let src = r#"
enum ZeroOnly {
  Z = 0,
}

struct Wrap {
  e: ZeroOnly,
  x: Int(8),
}

@top
module EnumAndSingleSelect(t: Timing) {
  input arr_wrap(t): Array(Wrap, 2),
  input arr1(t): Array(Bits(8), 1),
  output out_wrap(t): Wrap,
  output out_sel(t): Bits(8),
} {
  assign out_wrap = Wrap.{ e: ZeroOnly.Z, x: arr_wrap[0].x + arr_wrap[1].x + (arr_wrap[0].e == ZeroOnly.Z ? 1#8 : 0#8) + (arr_wrap[1].e == ZeroOnly.Z ? 0#8 : 1#8) };
  assign out_sel = arr1.select(0#0);
}
"#;

    // Wrap layout (LSB-first): bit 0 = e (ZeroOnly, width 1), bits [8:1] = x (Int(8)) -> 9 bits total.
    // Array(Wrap, 2): [8:0] = arr_wrap[0], [17:9] = arr_wrap[1] -> 18 bits total.
    let tb = r#"
module tb;
  logic [17:0] arr_wrap;
  logic [7:0]  arr1;
  logic [8:0]  out_wrap;
  logic [7:0]  out_sel;

  EnumAndSingleSelect dut (
    .arr_wrap(arr_wrap),
    .arr1(arr1),
    .out_wrap(out_wrap),
    .out_sel(out_sel)
  );

  initial begin
    // arr_wrap[0] = {x=10, e=0}, arr_wrap[1] = {x=20, e=0} => out_wrap.x = 10 + 20 + 1 + 0 = 31, out_wrap.e = 0
    arr_wrap = {8'd20, 1'b0, 8'd10, 1'b0};
    arr1 = 8'd99;
    #1;
    if (out_wrap !== {8'd31, 1'b0}) $display("FAIL: out_wrap=%h", out_wrap);
    if (out_sel !== 8'd99) $display("FAIL: out_sel=%h", out_sel);

    arr_wrap = {8'd5, 1'b0, 8'd7, 1'b0};
    arr1 = 8'hA5;
    #1;
    if (out_wrap !== {8'd13, 1'b0}) $display("FAIL: out_wrap2=%h", out_wrap);
    if (out_sel !== 8'hA5) $display("FAIL: out_sel2=%h", out_sel);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "EnumAndSingleSelect", tb);
}

// =============================================================================
// 4. Differential Simulation 3: Multi-element Array.select with OOB returning 0
// =============================================================================

#[test]
fn sim_multi_element_array_select_with_oob_zero() {
    let src = r#"
@top
module ArraySelectOob(t: Timing) {
  input arr(t): Array(Int(8), 3),
  input idx(t): Bits(2),
  output out(t): Int(8),
} {
  assign out = arr.select(idx);
}
"#;

    let tb = r#"
module tb;
  logic [23:0] arr;
  logic [1:0]  idx;
  logic [7:0]  out;

  ArraySelectOob dut (
    .arr(arr),
    .idx(idx),
    .out(out)
  );

  initial begin
    // LSB-first: arr[0]=10, arr[1]=20, arr[2]=30
    arr = {8'd30, 8'd20, 8'd10};

    idx = 2'd0; #1;
    if (out !== 8'd10) $display("FAIL: idx=0 out=%0d", out);

    idx = 2'd1; #1;
    if (out !== 8'd20) $display("FAIL: idx=1 out=%0d", out);

    idx = 2'd2; #1;
    if (out !== 8'd30) $display("FAIL: idx=2 out=%0d", out);

    idx = 2'd3; #1;
    if (out !== 8'd0)  $display("FAIL: idx=3 (OOB) out=%0d", out);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "ArraySelectOob", tb);
}

// =============================================================================
// 5. Differential Simulation 4: Tuple, Option(Int(8)), Ternary on Option(Pair)
// =============================================================================

#[test]
fn sim_tuple_option_and_ternary_option_struct() {
    let src = r#"
struct Pair {
  a: Int(8),
  b: Int(8),
}

@top
module TupleOptionTernary(t: Timing) {
  input cond(t),
  input x(t): Int(8),
  input arr(t): Array(Int(8), 2),
  input p(t): Pair,
  output out(t): Int(8),
  output out_tern(t): Int(8),
} {
  logic tup(t): Tuple(Int(8), Int(8)) = (x, x);
  logic opt(t): Option(Int(8)) = Option(Int(8)).Valid(arr[0]);
  logic chosen(t): Option(Pair) = cond ? Option(Pair).Valid(p) : Option(Pair).Invalid;

  comb {
    logic opt_v(t): Int(8) = match opt {
      Valid(v) => v,
      Invalid => 0#8,
    };
    out = tup.0 + tup.1 + opt_v + arr[0] + arr[1] + p.a + p.b;
    out_tern = match chosen {
      Valid(vp) => vp.a + vp.b,
      Invalid => 0#8,
    };
  }
}
"#;

    let tb = r#"
module tb;
  logic        cond;
  logic [7:0]  x;
  logic [15:0] arr;
  logic [15:0] p;
  logic [7:0]  out;
  logic [7:0]  out_tern;

  TupleOptionTernary dut (
    .cond(cond),
    .x(x),
    .arr(arr),
    .p(p),
    .out(out),
    .out_tern(out_tern)
  );

  initial begin
    // x=3, arr=(5<<8)|2, p=(0<<8)|7 -> out == 3+3+2+2+5+7+0 == 22
    cond = 1'b1;
    x    = 8'd3;
    arr  = (16'd5 << 8) | 16'd2;
    p    = (16'd0 << 8) | 16'd7;
    #1;
    if (out !== 8'd22) $display("FAIL: out=%0d expected 22", out);
    if (out_tern !== 8'd7) $display("FAIL: out_tern=%0d expected 7", out_tern);

    // Ternary on Option(Pair): p=(10<<8)|25, cond=1 -> 35, cond=0 -> 0
    p = (16'd10 << 8) | 16'd25;
    cond = 1'b1;
    #1;
    if (out_tern !== 8'd35) $display("FAIL: cond=1 out_tern=%0d expected 35", out_tern);

    cond = 1'b0;
    #1;
    if (out_tern !== 8'd0) $display("FAIL: cond=0 out_tern=%0d expected 0", out_tern);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "TupleOptionTernary", tb);
}

// =============================================================================
// 6. Differential Simulation 5: Composite Array(Pair, 2) writes + Array.map
// =============================================================================

#[test]
fn sim_composite_array_writes_and_map_returning_structs() {
    let src = r#"
struct Pair {
  a: Int(8),
  b: Int(8),
}

@top
module MapAndCopyPairs(t: Timing) {
  input inArr(t): Array(Int(8), 2),
  output out0(t): Int(8),
  output out1(t): Int(8),
} {
  logic mapped(t): Array(Pair, 2) = inArr.map(
    #(input el(t): Int(8)) -> output p(t): Pair => Pair.{ a: el, b: el + 1#8 }
  );
  logic copied(t): Array(Pair, 2);
  assign copied[0] = mapped[0];
  assign copied[1] = mapped[1];
  assign out0 = copied[0].a + copied[0].b;
  assign out1 = copied[1].a + copied[1].b;
}
"#;

    let tb = r#"
module tb;
  logic [15:0] inArr;
  logic [7:0]  out0;
  logic [7:0]  out1;

  MapAndCopyPairs dut (
    .inArr(inArr),
    .out0(out0),
    .out1(out1)
  );

  initial begin
    inArr = (16'd10 << 8) | 16'd4; #1;
    if (out0 !== 8'd9)  $display("FAIL: out0=%0d expected 9", out0);
    if (out1 !== 8'd21) $display("FAIL: out1=%0d expected 21", out1);

    inArr = (16'd0 << 8) | 16'd100; #1;
    if (out0 !== 8'd201) $display("FAIL: out0_2=%0d expected 201", out0);
    if (out1 !== 8'd1)   $display("FAIL: out1_2=%0d expected 1", out1);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "MapAndCopyPairs", tb);
}

// =============================================================================
// 7. Differential Simulation 6: Arithmetic, signed ops, shifts, swizzle, repeat
// =============================================================================

#[test]
fn sim_arithmetic_signed_shifts_swizzle_and_repeat() {
    let src = r#"
@top
module ArithShiftsConcatRepeat(t: Timing) {
  input a1(t): Int(1),
  input b1(t): Int(1),
  input x(t): Int(8),
  input y(t): Int(8),
  input sh(t): Int(4),
  input nib(t): Bits(4),
  output sum1(t): Int(1),
  output o_slt(t),
  output o_slte(t),
  output o_sgt(t),
  output o_sgte(t),
  output o_sext(t): Int(16),
  output o_lshr(t): Int(8),
  output o_ashr(t): Int(8),
  output o_shl(t): Int(8),
  output o_cat(t): Bits(8),
  output o_rep(t): Bits(8),
} {
  assign sum1   = a1 + b1;
  assign o_slt  = x.slt(y);
  assign o_slte = x.slte(y);
  assign o_sgt  = x.sgt(y);
  assign o_sgte = x.sgte(y);
  assign o_sext = x.sextend(16);
  assign o_lshr = x >> sh;
  assign o_ashr = x >>> sh;
  assign o_shl  = x << sh;
  assign o_cat  = nib ## (~nib);
  assign o_rep  = nib.repeat(2);
}
"#;

    let tb = r#"
module tb;
  logic        a1, b1;
  logic [7:0]  x, y;
  logic [3:0]  sh;
  logic [3:0]  nib;
  logic        sum1, o_slt, o_slte, o_sgt, o_sgte;
  logic [15:0] o_sext;
  logic [7:0]  o_lshr, o_ashr, o_shl, o_cat, o_rep;

  ArithShiftsConcatRepeat dut (
    .a1(a1), .b1(b1),
    .x(x), .y(y), .sh(sh), .nib(nib),
    .sum1(sum1),
    .o_slt(o_slt), .o_slte(o_slte), .o_sgt(o_sgt), .o_sgte(o_sgte),
    .o_sext(o_sext),
    .o_lshr(o_lshr), .o_ashr(o_ashr), .o_shl(o_shl),
    .o_cat(o_cat), .o_rep(o_rep)
  );

  initial begin
    // Test 1: Int(1)+Int(1) = 1+0=1; signed -128 (0x80) < +127 (0x7F); sext(0x80)=0xFF80;
    //         0x80 >> 1 = 0x40; 0x80 >>> 1 = 0xC0; 0x80 << 1 = 0x00; concat & repeat
    a1 = 1'b1; b1 = 1'b0;
    x = 8'h80; y = 8'h7F; sh = 4'd1; nib = 4'b1011;
    #1;
    if (sum1 !== 1'b1) $display("FAIL: 1+0=%b", sum1);
    if (o_slt !== 1'b1 || o_slte !== 1'b1 || o_sgt !== 1'b0 || o_sgte !== 1'b0)
      $display("FAIL: signed -128 vs +127: %b %b %b %b", o_slt, o_slte, o_sgt, o_sgte);
    if (o_sext !== 16'hFF80) $display("FAIL: sext(0x80)=%h", o_sext);
    if (o_lshr !== 8'h40)    $display("FAIL: 0x80>>1=%h", o_lshr);
    if (o_ashr !== 8'hC0)    $display("FAIL: 0x80>>>1=%h", o_ashr);
    if (o_shl  !== 8'h00)    $display("FAIL: 0x80<<1=%h", o_shl);
    if (o_cat  !== 8'b10110100) $display("FAIL: cat=%b", o_cat);
    if (o_rep  !== 8'b10111011) $display("FAIL: rep=%b", o_rep);

    // Test 2: Int(1)+Int(1) = 1+1=0; signed -1 (0xFF) < 0 (0x00); sext(0x7F)=0x007F;
    //         0x40 >>> 1 = 0x20; 0x05 << 2 = 0x14
    a1 = 1'b1; b1 = 1'b1;
    x = 8'hFF; y = 8'h00; sh = 4'd3; nib = 4'b0101;
    #1;
    if (sum1 !== 1'b0) $display("FAIL: 1+1=%b", sum1);
    if (o_slt !== 1'b1 || o_slte !== 1'b1 || o_sgt !== 1'b0 || o_sgte !== 1'b0)
      $display("FAIL: signed -1 vs 0: %b %b %b %b", o_slt, o_slte, o_sgt, o_sgte);
    if (o_sext !== 16'hFFFF) $display("FAIL: sext(0xFF)=%h", o_sext);
    if (o_shl  !== 8'hF8)    $display("FAIL: 0xFF<<3=%h", o_shl);
    if (o_rep  !== 8'b01010101) $display("FAIL: rep2=%b", o_rep);

    // Test 3: equal signed values (-5 vs -5), positive sext(0x7F), 0x40 >>> 1 = 0x20
    x = 8'h7F; y = 8'h7F; sh = 4'd1;
    #1;
    if (o_slt !== 1'b0 || o_slte !== 1'b1 || o_sgt !== 1'b0 || o_sgte !== 1'b1)
      $display("FAIL: signed eq: %b %b %b %b", o_slt, o_slte, o_sgt, o_sgte);
    if (o_sext !== 16'h007F) $display("FAIL: sext(0x7F)=%h", o_sext);

    x = 8'h40; y = 8'h80; sh = 4'd1;
    #1;
    if (o_slt !== 1'b0 || o_slte !== 1'b0 || o_sgt !== 1'b1 || o_sgte !== 1'b1)
      $display("FAIL: signed +64 vs -128: %b %b %b %b", o_slt, o_slte, o_sgt, o_sgte);
    if (o_ashr !== 8'h20) $display("FAIL: 0x40>>>1=%h", o_ashr);

    // Test 4: dynamic shift amount >= 8 (sh = 8 and sh = 15 -> shl == 0)
    x = 8'hFF; sh = 4'd8; #1;
    if (o_shl !== 8'h00) $display("FAIL: 0xFF<<8=%h", o_shl);
    if (o_lshr !== 8'h00) $display("FAIL: 0xFF>>8=%h", o_lshr);

    x = 8'hA5; sh = 4'd15; #1;
    if (o_shl !== 8'h00) $display("FAIL: 0xA5<<15=%h", o_shl);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "ArithShiftsConcatRepeat", tb);

    // Also differentially simulate reversed bit-select `x{0:3}` (4'b1011 -> 4'b1101)
    let rev_src = r#"
@top
module RevBits(t: Timing) {
  input x(t): Bits(4),
  output y(t): Bits(4),
} {
  assign y = x{0:3};
}
"#;
    let rev_tb = r#"
module tb;
  logic [3:0] x;
  logic [3:0] y;
  integer i;

  RevBits dut (.x(x), .y(y));

  initial begin
    for (i = 0; i < 16; i = i + 1) begin
      x = i[3:0];
      #1;
      if (y !== {x[0], x[1], x[2], x[3]})
        $display("FAIL: rev(%b)=%b", x, y);
      $display("V %0d %b", i, y);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;
    diff_sim(rev_src, "RevBits", rev_tb);
}

// =============================================================================
// 8. Differential Simulation 7: Sequential hold, seq-local comb, Reg, custom clk
// =============================================================================

#[test]
fn sim_sequential_hold_seq_local_reg_and_custom_clock() {
    // Part A: Default-clock seq with optional-else hold, seq-local comb wire, and Reg(d)
    let src_default_clk = r#"
@top
module SeqDefaultClk(t: Timing) {
  input en(t),
  input d(t): Int(8),
  output q_hold(t + 1): Int(8),
  output q_local(t + 1): Int(8),
  output q_reg(t + 1): Int(8),
} {
  assign q_reg = Reg(d);
  seq {
    logic tmp(t): Int(8) = d + 1#8;
    q_local = tmp;
    if en {
      q_hold = d;
    }
  }
}
"#;

    let tb_default_clk = r#"
module tb;
  logic       __defaultClock;
  logic       en;
  logic [7:0] d;
  logic [7:0] q_hold;
  logic [7:0] q_local;
  logic [7:0] q_reg;

  SeqDefaultClk dut (
    .__defaultClock(__defaultClock),
    .en(en),
    .d(d),
    .q_hold(q_hold),
    .q_local(q_local),
    .q_reg(q_reg)
  );

  task tick;
    begin
      #5; __defaultClock = 1'b1;
      #5; __defaultClock = 1'b0;
      #1;
    end
  endtask

  initial begin
    __defaultClock = 1'b0;

    // Cycle 1: en=1, d=10 -> q_hold=10, q_local=11 (same edge!), q_reg=10
    en = 1'b1; d = 8'd10;
    tick();
    if (q_hold  !== 8'd10) $display("FAIL c1: q_hold=%0d", q_hold);
    if (q_local !== 8'd11) $display("FAIL c1: q_local=%0d", q_local);
    if (q_reg   !== 8'd10) $display("FAIL c1: q_reg=%0d", q_reg);

    // Cycle 2: en=0, d=42 -> q_hold MUST HOLD 10, q_local=43 (same edge!), q_reg=42
    en = 1'b0; d = 8'd42;
    tick();
    if (q_hold  !== 8'd10) $display("FAIL c2: q_hold=%0d (did not hold)", q_hold);
    if (q_local !== 8'd43) $display("FAIL c2: q_local=%0d", q_local);
    if (q_reg   !== 8'd42) $display("FAIL c2: q_reg=%0d", q_reg);

    // Cycle 3: en=1, d=99 -> q_hold=99, q_local=100, q_reg=99
    en = 1'b1; d = 8'd99;
    tick();
    if (q_hold  !== 8'd99)  $display("FAIL c3: q_hold=%0d", q_hold);
    if (q_local !== 8'd100) $display("FAIL c3: q_local=%0d", q_local);
    if (q_reg   !== 8'd99)  $display("FAIL c3: q_reg=%0d", q_reg);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src_default_clk, "SeqDefaultClk", tb_default_clk);

    // Part B: Custom-clock seq my_clk (must NOT have __defaultClock port!)
    let src_custom_clk = r#"
@top
module SeqCustomClk(t: Timing) {
  input my_clk(*): Clock,
  input d(t): Int(8),
  output q(t + 1): Int(8),
} {
  seq my_clk {
    q = d + 5#8;
  }
}
"#;

    let (design, sv, firrtl) = compile_neo(src_custom_clk);
    assert!(
        design
            .modules
            .iter()
            .all(|m| !m.ports.iter().any(|p| p.is_default_clock)),
        "SeqCustomClk must NOT have __defaultClock port"
    );
    assert!(!sv.contains("__defaultClock"));
    assert!(!firrtl.contains("__defaultClock"));

    let tb_custom_clk = r#"
module tb;
  logic       my_clk;
  logic [7:0] d;
  logic [7:0] q;

  SeqCustomClk dut (
    .my_clk(my_clk),
    .d(d),
    .q(q)
  );

  initial begin
    my_clk = 1'b0;
    d = 8'd20;
    #5; my_clk = 1'b1; #5; my_clk = 1'b0; #1;
    if (q !== 8'd25) $display("FAIL c1: q=%0d", q);

    d = 8'd100;
    #5; my_clk = 1'b1; #5; my_clk = 1'b0; #1;
    if (q !== 8'd105) $display("FAIL c2: q=%0d", q);

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src_custom_clk, "SeqCustomClk", tb_custom_clk);
}

// =============================================================================
// 9. Differential Simulation 8: Hierarchy imports & interface passthrough
// =============================================================================

#[test]
fn sim_hierarchy_imports_and_interface_passthrough() {
    let base = examples_simple_dir();

    // Part A: imports/src/main.neo (AluOp: Add = 0, Sub = 1; Pair { a: Int(32), b: Int(32) })
    let imports_tb = r#"
module tb;
  logic [63:0] pair;
  logic        op;
  logic [31:0] out;

  Top dut (
    .pair(pair),
    .op(op),
    .out(out)
  );

  initial begin
    // LSB-first Pair: a = pair[31:0], b = pair[63:32]
    pair = {32'd12, 32'd30};
    op = 1'b0; // Op.Add
    #1;
    if (out !== 32'd42) $display("FAIL: Add 30+12=%0d", out);

    op = 1'b1; // Op.Sub
    #1;
    if (out !== 32'd18) $display("FAIL: Sub 30-12=%0d", out);

    pair = {32'd5, 32'd3};
    op = 1'b1; // Op.Sub (wrapping)
    #1;
    if (out !== 32'hFFFFFFFE) $display("FAIL: Sub 3-5=%h", out);

    $display("PASS");
    $finish;
  end
endmodule
"#;
    diff_sim_file(&base.join("imports/src/main.neo"), "Top", imports_tb);

    // Part B: interface/interface.neo (Provider -> SubProvider passthrough connect -> out == 1)
    let iface_tb = r#"
module tb;
  logic [31:0] out;

  Top dut (.out(out));

  initial begin
    #1;
    if (out !== 32'd1) $display("FAIL: interface out=%0d expected 1", out);
    $display("PASS");
    $finish;
  end
endmodule
"#;
    diff_sim_file(&base.join("interface/interface.neo"), "Top", iface_tb);
}

// =============================================================================
// 10. Randomized 2-Way Differential Simulation: Nested Arithmetic Right Shifts
// =============================================================================

#[test]
fn sim_randomized_nested_ashr() {
    let src = r#"
@top
module NestedAshr(t: Timing) {
  input x(t): Int(8),
  input s(t): Int(4),
  input y(t): Int(8),
  output o_add(t): Int(8),
  output o_and(t): Int(8),
  output o_xor(t): Int(8),
  output o_sub(t): Int(8),
} {
  assign o_add = (x >>> s) + y;
  assign o_and = (x >>> s) & y;
  assign o_xor = (x >>> s) ^ y;
  assign o_sub = (x >>> s) - y;
}
"#;

    let tb = r#"
module tb;
  logic [7:0] x, y;
  logic [3:0] s;
  logic [7:0] o_add, o_and, o_xor, o_sub;
  logic [31:0] rng;
  logic signed [7:0] sx;
  logic [7:0] shifted, exp_add, exp_and, exp_xor, exp_sub;
  integer i;

  NestedAshr dut (
    .x(x), .s(s), .y(y),
    .o_add(o_add), .o_and(o_and), .o_xor(o_xor), .o_sub(o_sub)
  );

  initial begin
    rng = 32'h12345678;
    for (i = 0; i < 64; i = i + 1) begin
      rng = rng ^ (rng << 13);
      rng = rng ^ (rng >> 17);
      rng = rng ^ (rng << 5);

      if (i == 0) begin
        x = 8'h80; s = 4'd1; y = 8'h05;
      end else if (i == 1) begin
        x = 8'h80; s = 4'd8; y = 8'h01;
      end else if (i == 2) begin
        x = 8'hFF; s = 4'd15; y = 8'h7F;
      end else if (i == 3) begin
        x = 8'h7F; s = 4'd3; y = 8'hAA;
      end else begin
        x = rng[7:0];
        s = rng[11:8];
        y = rng[19:12];
      end

      #1;
      sx = x;
      shifted = sx >>> s;
      exp_add = shifted + y;
      exp_and = shifted & y;
      exp_xor = shifted ^ y;
      exp_sub = shifted - y;

      if (o_add !== exp_add) $display("FAIL i=%0d add: x=%h s=%0d y=%h got=%h exp=%h", i, x, s, y, o_add, exp_add);
      if (o_and !== exp_and) $display("FAIL i=%0d and: x=%h s=%0d y=%h got=%h exp=%h", i, x, s, y, o_and, exp_and);
      if (o_xor !== exp_xor) $display("FAIL i=%0d xor: x=%h s=%0d y=%h got=%h exp=%h", i, x, s, y, o_xor, exp_xor);
      if (o_sub !== exp_sub) $display("FAIL i=%0d sub: x=%h s=%0d y=%h got=%h exp=%h", i, x, s, y, o_sub, exp_sub);
      $display("R %0d %h %h %h %h", i, o_add, o_and, o_xor, o_sub);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "NestedAshr", tb);
}

// =============================================================================
// 11. Randomized 2-Way Differential Simulation: Conditional `seq`-local writes
// =============================================================================

#[test]
fn sim_randomized_seq_local_conditional_writes() {
    let src = r#"
@top
module SeqLocalCond(t: Timing) {
  input c(t),
  input sel(t): Bits(2),
  input a(t): Int(8),
  input b(t): Int(8),
  output o_ifelse(t + 1): Int(8),
  output o_single(t + 1): Int(8),
  output o_init(t + 1): Int(8),
  output o_case(t + 1): Int(8),
} {
  seq {
    logic tmp(t): Int(8);
    if c {
      tmp = a + 1#8;
    } else {
      tmp = b + 2#8;
    };
    o_ifelse = tmp;

    logic tmp2(t): Int(8);
    if c {
      tmp2 = a;
    };
    o_single = tmp2;

    logic tmp3(t): Int(8) = a + b;
    o_init = tmp3;

    logic tmp4(t): Int(8);
    case sel {
      "00" => { tmp4 = a; },
      "01" => { tmp4 = b; },
      "10" => { tmp4 = a + b; },
      _ => { tmp4 = a ^ b; },
    };
    o_case = tmp4;
  }
}
"#;

    let tb = r#"
module tb;
  logic       __defaultClock;
  logic       c;
  logic [1:0] sel;
  logic [7:0] a, b;
  logic [7:0] o_ifelse, o_single, o_init, o_case;
  logic [31:0] rng;
  logic [7:0] exp_ifelse, exp_single, exp_init, exp_case;
  integer i;

  SeqLocalCond dut (
    .__defaultClock(__defaultClock),
    .c(c), .sel(sel), .a(a), .b(b),
    .o_ifelse(o_ifelse),
    .o_single(o_single),
    .o_init(o_init),
    .o_case(o_case)
  );

  task tick;
    begin
      #5; __defaultClock = 1'b1;
      #5; __defaultClock = 1'b0;
      #1;
    end
  endtask

  initial begin
    __defaultClock = 1'b0;
    rng = 32'hCAFEBABE;

    for (i = 0; i < 40; i = i + 1) begin
      rng = rng ^ (rng << 13);
      rng = rng ^ (rng >> 17);
      rng = rng ^ (rng << 5);

      c   = rng[0];
      sel = rng[2:1];
      a   = rng[15:8];
      b   = rng[23:16];

      exp_ifelse = c ? (a + 8'd1) : (b + 8'd2);
      exp_single = c ? a : 8'd0;
      exp_init   = a + b;
      case (sel)
        2'b00: exp_case = a;
        2'b01: exp_case = b;
        2'b10: exp_case = a + b;
        default: exp_case = a ^ b;
      endcase

      tick();
      if (o_ifelse !== exp_ifelse) $display("FAIL i=%0d ifelse got=%h exp=%h", i, o_ifelse, exp_ifelse);
      if (o_single !== exp_single) $display("FAIL i=%0d single got=%h exp=%h", i, o_single, exp_single);
      if (o_init   !== exp_init)   $display("FAIL i=%0d init   got=%h exp=%h", i, o_init, exp_init);
      if (o_case   !== exp_case)   $display("FAIL i=%0d case   got=%h exp=%h", i, o_case, exp_case);
      $display("C %0d %h %h %h %h", i, o_ifelse, o_single, o_init, o_case);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "SeqLocalCond", tb);
}

// =============================================================================
// 12. 2-Way Differential Simulation: Invalid/unmatched enum & 3-variant union
// =============================================================================

#[test]
fn sim_invalid_unmatched_enum_and_union_encodings() {
    let src = r#"
enum TriEnum {
  E0 = 0,
  E1 = 1,
  E2 = 2,
}

union TriUnion {
  U0(Int(8)),
  U1(Int(8)),
  U2,
}

@top
module InvalidEncodings(t: Timing) {
  input e(t): TriEnum,
  input u(t): TriUnion,
  output o_enum(t): Int(8),
  output o_union(t): Int(8),
} {
  comb {
    o_enum = case e {
      TriEnum.E0 => 8#8,
      TriEnum.E1 => 16#8,
      TriEnum.E2 => 24#8,
    };
    o_union = match u {
      U0(v) => v + 1#8,
      U1(v) => v + 2#8,
      U2 => 99#8,
    };
  }
}
"#;

    // TriEnum is 2 bits; TriUnion is {data[7:0], tag[1:0]} = 10 bits total.
    let tb = r#"
module tb;
  logic [1:0] e;
  logic [9:0] u;
  logic [7:0] o_enum;
  logic [7:0] o_union;
  logic [31:0] rng;
  logic [7:0] payload;
  logic [1:0] tag;
  logic [7:0] exp_enum, exp_union;
  integer i;

  InvalidEncodings dut (
    .e(e), .u(u),
    .o_enum(o_enum), .o_union(o_union)
  );

  initial begin
    rng = 32'h87654321;

    // Explicitly check invalid tag=3 and invalid enum=3 across 64 randomized payloads.
    for (i = 0; i < 64; i = i + 1) begin
      rng = rng ^ (rng << 13);
      rng = rng ^ (rng >> 17);
      rng = rng ^ (rng << 5);

      payload = rng[7:0];
      e   = (i < 16) ? 2'd3 : rng[9:8];
      tag = (i < 16) ? 2'd3 : rng[11:10];
      u   = {payload, tag};
      #1;

      case (e)
        2'd0: exp_enum = 8'd8;
        2'd1: exp_enum = 8'd16;
        2'd2: exp_enum = 8'd24;
        default: exp_enum = 8'd0;
      endcase
      case (tag)
        2'd0: exp_union = payload + 8'd1;
        2'd1: exp_union = payload + 8'd2;
        2'd2: exp_union = 8'd99;
        default: exp_union = 8'd0;
      endcase

      if (o_enum  !== exp_enum)  $display("FAIL i=%0d e=%0d got=%h exp=%h", i, e, o_enum, exp_enum);
      if (o_union !== exp_union) $display("FAIL i=%0d tag=%0d payload=%h got=%h exp=%h", i, tag, payload, o_union, exp_union);
      $display("U %0d %h %h", i, o_enum, o_union);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "InvalidEncodings", tb);
}

// =============================================================================
// 13. 2-Way Differential Simulation: SV-keyword ports & `_t0` instance name
// =============================================================================

#[test]
fn sim_sv_keyword_ports_and_t0_instance() {
    let src = r#"
module SubMod(t: Timing) {
  input class(t): Int(8),
  input event(t): Int(8),
  output fork(t): Int(8),
} {
  assign fork = class + event;
}

@top
module KeywordPorts(t: Timing) {
  input class(t): Int(8),
  input event(t): Int(8),
  output fork(t): Int(8),
} {
  mod _t0 = SubMod(t);
  assign _t0.class = class;
  assign _t0.event = event;
  assign fork = (_t0.fork >>> 1#4) + class;
}
"#;

    // `class`, `event`, `fork` sanitize deterministically to `class_`, `event_`, `fork_`
    // in both neo-sv and neo-firrtl.
    let tb = r#"
module tb;
  logic [7:0] class_in, event_in, fork_out;
  logic [31:0] rng;
  logic signed [7:0] s_sub;
  logic [7:0] sub_fork, shifted, exp_fork;
  integer i;

  KeywordPorts dut (
    .class_(class_in),
    .event_(event_in),
    .fork_(fork_out)
  );

  initial begin
    rng = 32'hA5A55A5A;
    for (i = 0; i < 64; i = i + 1) begin
      rng = rng ^ (rng << 13);
      rng = rng ^ (rng >> 17);
      rng = rng ^ (rng << 5);

      class_in = rng[7:0];
      event_in = rng[15:8];
      #1;

      sub_fork = class_in + event_in;
      s_sub    = sub_fork;
      shifted  = s_sub >>> 1;
      exp_fork = shifted + class_in;

      if (fork_out !== exp_fork)
        $display("FAIL i=%0d class=%h event=%h got=%h exp=%h", i, class_in, event_in, fork_out, exp_fork);
      $display("K %0d %h", i, fork_out);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "KeywordPorts", tb);
}
