use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::{ClockMode, ElabOptions, elaborate, elaborate_with_options};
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

fn resolve_tool(name: &str, fallbacks: &[&str]) -> PathBuf {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    for fb in fallbacks {
        let candidate = PathBuf::from(fb);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

fn verilator_lint(sv: &str, top_module: &str, allow_unused_undriven: bool) {
    let dir = TempDir::new("vlint");
    let sv_path = dir.path().join("dut.sv");
    fs::write(&sv_path, sv).expect("write dut.sv");

    let verilator = resolve_tool("verilator", &["/usr/bin/verilator", "/usr/local/bin/verilator"]);
    let mut cmd = Command::new(&verilator);
    cmd.arg("--lint-only")
        .arg("-Wall")
        .arg("--top-module")
        .arg(top_module)
        .arg("-Wno-DECLFILENAME");
    if allow_unused_undriven {
        cmd.arg("-Wno-UNUSEDSIGNAL").arg("-Wno-UNDRIVEN");
    }
    cmd.arg(&sv_path);

    let output = cmd.output().unwrap_or_else(|e| {
        panic!("failed to execute verilator (`{}`): {e}", verilator.display())
    });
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

    let firtool = resolve_tool("firtool", &["/usr/local/bin/firtool", "/usr/bin/firtool"]);
    let output = Command::new(&firtool)
        .arg("--format=fir")
        .arg("--verilog")
        .arg("--disable-all-randomization")
        .arg("--lowering-options=disallowLocalVariables,disallowPackedArrays")
        .arg(&fir_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute firtool (`{}`): {e}", firtool.display()));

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

    let iverilog = resolve_tool("iverilog", &["/usr/bin/iverilog", "/usr/local/bin/iverilog"]);
    let compile = Command::new(&iverilog)
        .arg("-g2012")
        .arg("-o")
        .arg(&vvp_path)
        .arg(&dut_path)
        .arg(&tb_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute iverilog (`{}`): {e}", iverilog.display()));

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

    let vvp = resolve_tool("vvp", &["/usr/bin/vvp", "/usr/local/bin/vvp"]);
    let run = Command::new(&vvp)
        .arg(&vvp_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute vvp (`{}`): {e}", vvp.display()));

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
        ("array/array.neo", false),
        ("comb/comb.neo", false),
        ("enum/enum.neo", false),
        ("getters/getters.neo", false),
        ("imports/src/main.neo", false),
        ("interface/interface.neo", false),
        ("logic_functions/logic_functions.neo", false),
        ("module/module.neo", false),
        ("parameter_invariants/parameter_invariants.neo", false),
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
  input s(t): Single;
  input light(t): Light;
  output out_s(t): Int(8);
  output out_l(t): Int(4);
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
  input arr_wrap(t): Array(Wrap, 2);
  input arr1(t): Array(Bits(8), 1);
  output out_wrap(t): Wrap;
  output out_sel(t): Bits(8);
} {
  assign out_wrap = Wrap.{ e: ZeroOnly.Z, x: arr_wrap[0].x + arr_wrap[1].x + (arr_wrap[0].e == ZeroOnly.Z ? 1#8 : 0#8) + (arr_wrap[1].e == ZeroOnly.Z ? 0#8 : 1#8) };
  assign out_sel = arr1.select(0#0);
}
"#;

    // Wrap layout (LSB-first): bit 0 = e (ZeroOnly, width 1), bits [8:1] = x (Int(8)) -> 9 bits total.
    // Array(Wrap, 2): [8:0] = arr_wrap[0], [17:9] = arr_wrap[1] -> 18 bits total.
    let tb = r#"
module tb ;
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
  input arr(t): Array(Int(8), 3);
  input idx(t): Bits(2);
  output out(t): Int(8);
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
  input cond(t);
  input x(t): Int(8);
  input arr(t): Array(Int(8), 2);
  input p(t): Pair;
  output out(t): Int(8);
  output out_tern(t): Int(8);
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
  input inArr(t): Array(Int(8), 2);
  output out0(t): Int(8);
  output out1(t): Int(8);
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
  input a1(t): Int(1);
  input b1(t): Int(1);
  input x(t): Int(8);
  input y(t): Int(8);
  input sh(t): Int(4);
  input nib(t): Bits(4);
  output sum1(t): Int(1);
  output o_slt(t);
  output o_slte(t);
  output o_sgt(t);
  output o_sgte(t);
  output o_sext(t): Int(16);
  output o_lshr(t): Int(8);
  output o_ashr(t): Int(8);
  output o_shl(t): Int(8);
  output o_cat(t): Bits(8);
  output o_rep(t): Bits(8);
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
  input x(t): Bits(4);
  output y(t): Bits(4);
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
    // Part A: `seq t.clock` with optional-else hold, seq-local comb wire, and Reg(d)
    let src_default_clk = r#"
@top
module SeqDefaultClk(t: Timing) {
  input en(t);
  input d(t): Int(8);
  output reg q_hold(t + 1): Int(8);
  output reg q_local(t + 1): Int(8);
  output q_reg(t + 1): Int(8);
} {
  assign q_reg = Reg(d);
  seq t.clock {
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
  logic       t_clk;
  logic       en;
  logic [7:0] d;
  logic [7:0] q_hold;
  logic [7:0] q_local;
  logic [7:0] q_reg;

  SeqDefaultClk dut (
    .t_clk(t_clk),
    .en(en),
    .d(d),
    .q_hold(q_hold),
    .q_local(q_local),
    .q_reg(q_reg)
  );

  task tick;
    begin
      #5; t_clk = 1'b1;
      #5; t_clk = 1'b0;
      #1;
    end
  endtask

  initial begin
    t_clk = 1'b0;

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

    // Part B: `seq my_clk` on a `Clock` parameter
    let src_custom_clk = r#"
@top
module SeqCustomClk(my_clk: Clock) {
  input d(Dynamic(my_clk)): Int(8);
  output reg q(Dynamic(my_clk)): Int(8);
} {
  seq my_clk {
    q = d + 5#8;
  }
}
"#;

    let (design, sv, firrtl) = compile_neo(src_custom_clk);
    assert_eq!(
        design.modules[0].ports.first().map(|p| p.name.as_str()),
        Some("my_clk"),
        "SeqCustomClk's only clock port is `my_clk`"
    );
    assert!(!sv.contains("t_clk"));
    assert!(!firrtl.contains("t_clk"));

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
module tb ;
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
  input x(t): Int(8);
  input s(t): Int(4);
  input y(t): Int(8);
  output o_add(t): Int(8);
  output o_and(t): Int(8);
  output o_xor(t): Int(8);
  output o_sub(t): Int(8);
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
  input c(t);
  input sel(t): Bits(2);
  input a(t): Int(8);
  input b(t): Int(8);
  output reg o_ifelse(t + 1): Int(8);
  output reg o_single(t + 1): Int(8);
  output reg o_init(t + 1): Int(8);
  output reg o_case(t + 1): Int(8);
} {
  seq t.clock {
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
    } else {
      tmp2 = 0#8;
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
  logic       t_clk;
  logic       c;
  logic [1:0] sel;
  logic [7:0] a, b;
  logic [7:0] o_ifelse, o_single, o_init, o_case;
  logic [31:0] rng;
  logic [7:0] exp_ifelse, exp_single, exp_init, exp_case;
  integer i;

  SeqLocalCond dut (
    .t_clk(t_clk),
    .c(c), .sel(sel), .a(a), .b(b),
    .o_ifelse(o_ifelse),
    .o_single(o_single),
    .o_init(o_init),
    .o_case(o_case)
  );

  task tick;
    begin
      #5; t_clk = 1'b1;
      #5; t_clk = 1'b0;
      #1;
    end
  endtask

  initial begin
    t_clk = 1'b0;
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
  input e(t): TriEnum;
  input u(t): TriUnion;
  output o_enum(t): Int(8);
  output o_union(t): Int(8);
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
  input class(t): Int(8);
  input event(t): Int(8);
  output fork(t): Int(8);
} {
  assign fork = class + event;
}

@top
module KeywordPorts(t: Timing) {
  input class(t): Int(8);
  input event(t): Int(8);
  output fork(t): Int(8);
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

#[test]
fn sim_branch_locals_and_wildcard_priority() {
    let src = r#"
@top
module HardeningCombo(clk_in: Clock) {
  input en(Dynamic(clk_in)): Bits(1);
  input sel(Dynamic(clk_in)): Bits(2);
  input x(Dynamic(clk_in)): Int(8);
  input x_w(Dynamic(clk_in)): Int(8);
  output reg branch_out(Dynamic(clk_in)): Int(8);
  output wild_out(Dynamic(clk_in)): Int(8);
} {
  // 1. Asymmetric branch-local logic wires inside seq (used to infer Verilator LATCH).
  seq clk_in {
    if en {
      logic t1(Dynamic(clk_in)): Int(8) = x + 1#8;
      branch_out = t1;
    } else {
      logic t2(Dynamic(clk_in)): Int(8) = x + 2#8;
      branch_out = t2;
    }
  }

  // 2. Non-trailing wildcard in case (arms after `_` must stay shadowed).
  assign wild_out = case sel {
    1#2 => x_w + 10#8,
    _ => x_w + 20#8,
    0#2 => x_w + 99#8,
  };
}
"#;

    let tb = r#"
module tb ;
  logic clk_in, en;
  logic [1:0] sel;
  logic [7:0] x;
  logic [7:0] branch_out, wild_out;
  integer i;
  logic [7:0] exp_wild, exp_branch;

  HardeningCombo dut (
    .clk_in(clk_in),
    .en(en),
    .sel(sel),
    .x(x),
    .x_w(x),
    .branch_out(branch_out),
    .wild_out(wild_out)
  );

  initial begin
    clk_in = 0;
    en = 0;
    sel = 2'd0;
    x = 8'd0;
    #1;

    for (i = 0; i < 16; i = i + 1) begin
      x = 8'd10 + i[7:0];
      en = i[0];
      sel = i[1:0];
      #1;

      exp_wild = (sel == 2'd1) ? (x + 8'd10) : (x + 8'd20);
      if (wild_out !== exp_wild)
        $display("FAIL wild i=%0d sel=%0d got=%0d exp=%0d", i, sel, wild_out, exp_wild);

      clk_in = 1;
      #1;
      clk_in = 0;
      #1;

      exp_branch = en ? (x + 8'd1) : (x + 8'd2);
      if (branch_out !== exp_branch)
        $display("FAIL branch_out i=%0d got=%0d exp=%0d", i, branch_out, exp_branch);

      $display("H %0d %h %h", i, branch_out, wild_out);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "HardeningCombo", tb);
}

#[test]
fn sim_firrtl_split_signal_intra_word_dependency() {
    // Intra-struct partial-slice dependency (`pkt.hi` reads `pkt.lo`).
    // Previously caused `firtool` to reject the emitted FIRRTL with a false combinational cycle.
    let src = r#"
struct Pair {
  lo: Int(4),
  hi: Int(4),
}

@top
module SplitSliceRead(t: Timing) {
  input a(t): Int(4);
  output pkt(t): Pair;
} {
  assign pkt.lo = a;
  assign pkt.hi = pkt.lo + 4#4;
}
"#;

    let tb = r#"
module tb;
  logic [3:0] a;
  logic [7:0] pkt;
  integer i;

  SplitSliceRead dut (
    .a(a),
    .pkt(pkt)
  );

  initial begin
    for (i = 0; i < 16; i = i + 1) begin
      a = i[3:0];
      #1;
      if (pkt[3:0] !== a || pkt[7:4] !== ((a + 4'd4) & 4'hF))
        $display("FAIL i=%0d a=%h pkt=%h", i, a, pkt);
      $display("S %0d %h", i, pkt);
    end
    $display("PASS");
    $finish;
  end
endmodule
"#;

    let (_design, neo_sv_code, firrtl_code) = compile_neo(src);
    let circt_sv = firtool_to_sv(&firrtl_code);
    verilator_lint(&circt_sv, "SplitSliceRead", false);
    let sv_out = normalize_vvp_output(&run_iverilog_tb(&neo_sv_code, tb));
    let circt_out = normalize_vvp_output(&run_iverilog_tb(&circt_sv, tb));
    assert_eq!(sv_out, circt_out);
}

#[test]
fn sim_chained_multi_bit_select_lhs_and_multi_timing_top() {
    let src = r#"
@top
module ChainedLhs(t1: Timing, t2: Timing) {
  input val(t1): Bits(4);
  input hi(t1): Bits(2);
  input mid(t2): Bits(2);
  output out(t1): Bits(8);
  output rev_out(t1): Bits(8);
  output passthru(t2): Bits(2);
} {
  // Chained bit-select on a multi-range bit-select LHS:
  // `out{7:4, 1:0}` is 6 bits: virtual [5:2] = out[7:4], virtual [1:0] = out[1:0].
  // `{5:4}` targets out[7:6]; `{3:0}` targets out[5:4] (val[3:2]) and out[1:0] (val[1:0]).
  assign out{7:4, 1:0}{5:4} = hi;
  assign out{7:4, 1:0}{3:0} = val;
  assign out{3:2} = 2#2;

  // Chained bit-select on a reversed bit-select LHS:
  // `rev_out{0:7}` maps virtual [7:0] -> rev_out[0], rev_out[1], ..., rev_out[7] (MSB-first).
  // `{7:4}` targets rev_out[0..3]; `{3:0}` targets rev_out[4..7].
  assign rev_out{0:7}{7:4} = val;
  assign rev_out{0:7}{3:0} = ~val;

  assign passthru = mid;
}
"#;

    let tb = r#"
module tb ;
  logic [3:0] val, nval;
  logic [1:0] hi, mid, passthru;
  logic [7:0] out, rev_out;
  logic [7:0] exp_out, exp_rev;
  integer i;

  ChainedLhs dut (
    .val(val),
    .hi(hi),
    .mid(mid),
    .out(out),
    .rev_out(rev_out),
    .passthru(passthru)
  );

  initial begin
    for (i = 0; i < 16; i = i + 1) begin
      val = i[3:0];
      nval = ~val;
      hi = i[1:0];
      mid = i[3:2];
      #1;

      exp_out = {hi, val[3:2], 2'b10, val[1:0]};
      exp_rev = {nval[0], nval[1], nval[2], nval[3], val[0], val[1], val[2], val[3]};
      if (out !== exp_out)
        $display("FAIL out i=%0d got=%h exp=%h", i, out, exp_out);
      if (rev_out !== exp_rev)
        $display("FAIL rev_out i=%0d got=%h exp=%h", i, rev_out, exp_rev);
      if (passthru !== mid)
        $display("FAIL passthru i=%0d got=%b exp=%b", i, passthru, mid);
      $display("C %0d %h %h %b", i, out, rev_out, passthru);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "ChainedLhs", tb);
}

#[test]
fn all_advanced_examples_pass_check_verilator_lint_and_firtool() {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .join("examples/advanced");
    let examples = [
        "alu_pipeline/alu_pipeline.neo",
        "fsm_handshake/fsm_handshake.neo",
        "sync_fifo/sync_fifo.neo",
        "multi_clock/multi_clock.neo",
    ];

    let provider = PhysicalSourceProvider::new();
    for rel in examples {
        let path = base.join(rel);
        let mut ws = Workspace::new();
        let (_cfg, prog) = ws
            .load_project(&path, &provider, None)
            .unwrap_or_else(|e| panic!("load_project failed for {rel}: {e}"));
        let checked = check_program(&prog);
        assert!(
            checked.diagnostics.is_empty(),
            "expected zero errors and zero warnings for {rel}, got: {:?}",
            checked.diagnostics
        );
        let elab = elaborate(&prog, &checked);
        assert!(
            elab.diagnostics.is_empty(),
            "unexpected elab diagnostics for {rel}: {:?}",
            elab.diagnostics
        );
        let design = elab.design.expect("elaborated design");
        verify_design(&design).unwrap_or_else(|e| panic!("verify_design failed for {rel}: {e:?}"));
        let top_name = design
            .top_modules
            .first()
            .and_then(|&id| design.module(id))
            .expect("top module")
            .name
            .clone();
        let sv = emit_sv(&design, &SvOptions::default());
        verilator_lint(&sv, &top_name, false);
        let firrtl = emit_firrtl(&design, &FirrtlOptions::default())
            .unwrap_or_else(|e| panic!("emit_firrtl failed for {rel}: {e}"));
        let circt_sv = firtool_to_sv(&firrtl);
        assert!(
            circt_sv.contains(&format!("module {top_name}")),
            "circt output missing module {top_name} for {rel}"
        );
    }
}

#[test]
fn sim_mixed_comb_seq_overlapping_slices_and_single_pass_case_reg() {
    let src = r#"
@top
module MixedSliceRegs(t: Timing) {
  input en(t): Bits(1);
  input sel(t + 1): Bits(1);
  input lo(t + 1): Bits(4);
  input a(t): Bits(4);
  input b(t): Bits(2);
  output out(Dynamic(t.clock)): Bits(8);
  output reg obs(Dynamic(t.clock)): Bits(4);
  output case_out(t + 1): Bits(4);
} {
  // Upper nibble is a register; lower nibble is combinational.
  reg hi(Dynamic(t.clock)): Bits(4);
  assign out{3:0} = lo;
  assign out{7:4} = hi;

  // Overlapping conditional sequential writes to the register:
  // when en=1, writes hi = a; when en=0, updates hi{3:2} = b and explicitly holds hi{1:0}.
  // Also reads hi on RHS in seq.
  seq t.clock {
    if en {
      hi = a;
    } else {
      hi{3:2} = b;
      hi{1:0} = hi{1:0};
    };
    obs = hi;
  }

  // Single-pass case rvalue containing Reg(...) in arm 0.
  assign case_out = case sel {
    0#1 => Reg(a),
    _ => lo,
  };
}
"#;

    let tb = r#"
module tb ;
  logic clock, en, sel;
  logic [3:0] lo, a, obs, case_out;
  logic [1:0] b;
  logic [7:0] out;
  logic [3:0] exp_hi, exp_obs, exp_reg_a, exp_case;
  integer i;

  MixedSliceRegs dut (
    .t_clk(clock),
    .en(en),
    .sel(sel),
    .lo(lo),
    .a(a),
    .b(b),
    .out(out),
    .obs(obs),
    .case_out(case_out)
  );

  initial begin
    clock = 0;
    en = 1;
    sel = 0;
    lo = 4'h0;
    a = 4'hA;
    b = 2'b00;
    #1;

    // Seed registers with known values (en=1 writes out[7:4]=4'hA, reg_a=4'hA).
    clock = 1; #1; clock = 0; #1;
    exp_hi = 4'hA;
    exp_reg_a = 4'hA;
    // One more tick to seed obs from out[7:4].
    en = 1;
    a = 4'h5;
    #1;
    clock = 1; #1; clock = 0; #1;
    exp_obs = exp_hi;
    exp_hi = 4'h5;
    exp_reg_a = 4'h5;

    for (i = 0; i < 16; i = i + 1) begin
      en = i[0];
      sel = i[1];
      lo = i[3:0];
      a = (i[3:0] ^ 4'h9);
      b = i[3:2];
      #1;

      exp_case = (sel == 1'b0) ? exp_reg_a : lo;
      if (out !== {exp_hi, lo})
        $display("FAIL pre i=%0d out=%h exp=%h", i, out, {exp_hi, lo});
      if (obs !== exp_obs)
        $display("FAIL pre i=%0d obs=%h exp=%h", i, obs, exp_obs);
      if (case_out !== exp_case)
        $display("FAIL pre i=%0d case_out=%h exp=%h", i, case_out, exp_case);

      // Next-state expectations on posedge clock.
      exp_obs = exp_hi;
      if (en)
        exp_hi = a;
      else
        exp_hi = {b, exp_hi[1:0]};
      exp_reg_a = a;

      clock = 1; #1; clock = 0; #1;

      $display("M %0d %h %h %h", i, out, obs, case_out);
    end

    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "MixedSliceRegs", tb);
}

#[test]
fn sim_in_place_comb_nested_case_match_and_branch_locals() {
    let src = r#"
union Maybe8 {
  None,
  Some(Int(8)),
}

@top
module InPlaceCombSim(t: Timing) {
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
"#;

    let tb = r#"
module tb;
  logic [7:0] a, b, out1, out2;
  logic c, sel;
  logic [8:0] u;
  logic [7:0] tmp, exp1, exp2;
  integer i;

  InPlaceCombSim dut (
    .a(a),
    .b(b),
    .c(c),
    .sel(sel),
    .u(u),
    .out1(out1),
    .out2(out2)
  );

  initial begin
    for (i = 0; i < 32; i = i + 1) begin
      a = 8'd10 + i[7:0];
      b = 8'd40 + (i[7:0] << 1);
      c = i[0];
      sel = i[1];
      // Union tag in LSB: 0 = None, 1 = Some(payload in [8:1])
      u = { (8'd5 + i[7:0]), i[2] };
      #1;

      tmp = a + 8'd1;
      if (c) begin
        if (sel == 1'b0)
          exp1 = tmp + 8'd2;
        else if (u[0] == 1'b1)
          exp1 = u[8:1] + tmp;
        else
          exp1 = tmp + (sel ? 8'd3 : 8'd4);
        exp2 = tmp + b + 8'd1;
      end else begin
        exp1 = b;
        exp2 = a;
      end

      if (out1 !== exp1)
        $display("FAIL out1 i=%0d got=%0d exp=%0d", i, out1, exp1);
      if (out2 !== exp2)
        $display("FAIL out2 i=%0d got=%0d exp=%0d", i, out2, exp2);
      $display("I %0d %h %h", i, out1, out2);
    end
    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "InPlaceCombSim", tb);
}

#[test]
fn sim_sync_async_and_tag_only_resets() {
    let src = r#"
union Slot {
  @reset Empty,
  Full(Bits(8)),
}

module Stage(clk: Clock) {
  input en(Dynamic(clk)): Bits(1);
  input d(Dynamic(clk)): Bits(8);
  output reg count(Dynamic(clk)): Int(8) = 0#8;
  output reg slot(Dynamic(clk)): Slot;
  output reg data(Dynamic(clk)): Bits(8);
} {
  seq clk {
    if en {
      count = count + 1#8;
      slot = .Full(d);
    };
    data = d;
  }
}

@top
module ResetTop(a: Clock(reset: async, active: low), s: Clock(reset: sync)) {
  input en_a(Dynamic(a)): Bits(1);
  input d_a(Dynamic(a)): Bits(8);
  input en_s(Dynamic(s)): Bits(1);
  input d_s(Dynamic(s)): Bits(8);
  output count_a(Dynamic(a)): Int(8);
  output tag_a(Dynamic(a)): Bits(1);
  output count_s(Dynamic(s)): Int(8);
  output tag_s(Dynamic(s)): Bits(1);
  output pay_a(Dynamic(a)): Bits(8);
  output pay_s(Dynamic(s)): Bits(8);
  output data_a(Dynamic(a)): Bits(8);
  output data_s(Dynamic(s)): Bits(8);
} {
  mod ka = Stage(a);
  mod ks = Stage(s);
  assign {
    ka.en = en_a;
    ka.d = d_a;
    ks.en = en_s;
    ks.d = d_s;
    count_a = ka.count;
    count_s = ks.count;
    tag_a = match ka.slot { Full(_) => 1, Empty => 0 };
    tag_s = match ks.slot { Full(_) => 1, Empty => 0 };
    pay_a = match ka.slot { Full(p) => p, Empty => "00000000" };
    pay_s = match ks.slot { Full(p) => p, Empty => "00000000" };
    data_a = ka.data;
    data_s = ks.data;
  }
}
"#;

    let tb = r#"
module tb;
  logic a, a_rst_n, s, s_rst, en;
  logic [7:0] d;
  logic [7:0] ca, cs;
  logic ta, ts;
  logic [7:0] pa, ps, da, ds;

  ResetTop dut (
    .a(a),
    .a_rst_n(a_rst_n),
    .s(s),
    .s_rst(s_rst),
    .en_a(en),
    .d_a(d),
    .en_s(en),
    .d_s(d),
    .count_a(ca),
    .tag_a(ta),
    .count_s(cs),
    .tag_s(ts),
    .pay_a(pa),
    .pay_s(ps),
    .data_a(da),
    .data_s(ds)
  );

  task tick;
    begin
      #5; a = 1'b1; s = 1'b1;
      #5; a = 1'b0; s = 1'b0;
      #1;
    end
  endtask

  initial begin
    a = 0; s = 0; en = 0; d = 8'd7;
    a_rst_n = 1; s_rst = 0;
    #1;
    // Assert both resets. The async (active-low) reset acts without a clock edge.
    a_rst_n = 0; s_rst = 1;
    #1;
    if (ca !== 8'd0) $display("FAIL async reset count_a=%0d", ca);
    if (ta !== 1'b0) $display("FAIL async reset tag_a=%b", ta);
    tick();
    if (cs !== 8'd0) $display("FAIL sync reset count_s=%0d", cs);
    if (ts !== 1'b0) $display("FAIL sync reset tag_s=%b", ts);

    // Release and count three cycles.
    a_rst_n = 1; s_rst = 0; en = 1;
    tick(); tick(); tick();
    if (ca !== 8'd3) $display("FAIL count_a=%0d", ca);
    if (cs !== 8'd3) $display("FAIL count_s=%0d", cs);
    if (ta !== 1'b1) $display("FAIL tag_a=%b", ta);
    if (ts !== 1'b1) $display("FAIL tag_s=%b", ts);
    if (pa !== 8'd7 || ps !== 8'd7) $display("FAIL payload %0d %0d", pa, ps);
    if (da !== 8'd7 || ds !== 8'd7) $display("FAIL data %0d %0d", da, ds);

    // Assert both resets between edges: only the async one acts immediately.
    en = 0;
    a_rst_n = 0; s_rst = 1;
    #1;
    if (ca !== 8'd0) $display("FAIL async reset is immediate: count_a=%0d", ca);
    if (cs !== 8'd3) $display("FAIL sync reset waits for the edge: count_s=%0d", cs);
    tick();
    if (cs !== 8'd0) $display("FAIL sync reset count_s=%0d", cs);
    if (ts !== 1'b0) $display("FAIL sync reset tag_s=%b", ts);

    $display("H %0d %0d %b %b", ca, cs, ta, ts);
    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "ResetTop", tb);
}

#[test]
fn sim_tag_only_split_during_active_reset_and_struct_field_named_invalid() {
    let src = r#"
union MyOpt {
  @reset Invalid,
  Valid(Int(8)),
}

struct Cfg {
  Invalid: MyOpt,
}

@top
module ResetEdgeTop(clk: Clock(reset: async)) {
  input en(Dynamic(clk)): Bits(1);
  input d(Dynamic(clk)): Int(8);
  output reg slot(Dynamic(clk)): MyOpt;
  output from_cfg(Dynamic(clk)): MyOpt;
  output reg neg_r(Dynamic(clk)): Int(8) = 0#8 - 1#8;
  output slot_tag(Dynamic(clk)): Bits(1);
  output slot_raw(Dynamic(clk)): Bits(9);
  output cfg_val(Dynamic(clk)): Int(8);
} {
  let cfg = Cfg.{ Invalid: MyOpt.Valid(42#8) };
  reg cfg_reg(Dynamic(clk)): MyOpt = cfg.Invalid;
  seq clk {
    if en {
      slot = .Valid(d);
      cfg_reg = .Invalid;
      neg_r = d;
    };
  }
  assign from_cfg = cfg_reg;
  assign slot_tag = match slot { Valid(_) => 1, Invalid => 0 };
  assign slot_raw = slot.castTo(Bits(9));
  assign cfg_val = match cfg_reg { Valid(v) => v, Invalid => 0#8 };
}
"#;

    let tb = r#"
module tb;
  logic clk, clk_rst, en;
  logic [7:0] d, neg_r, cfg_val;
  logic [8:0] slot_raw;
  logic [8:0] slot, from_cfg;
  logic slot_tag;

  ResetEdgeTop dut (
    .clk(clk),
    .clk_rst(clk_rst),
    .en(en),
    .d(d),
    .slot(slot),
    .from_cfg(from_cfg),
    .neg_r(neg_r),
    .slot_tag(slot_tag),
    .slot_raw(slot_raw),
    .cfg_val(cfg_val)
  );

  task tick;
    begin
      #5; clk = 1'b1;
      #5; clk = 1'b0;
      #1;
    end
  endtask

  initial begin
    clk = 0; clk_rst = 1; en = 1; d = 8'd99;
    #1;
    // `cfg.Invalid` holds `.Valid(42)`: payload 42 must be reset too, not dropped!
    if (cfg_val !== 8'd42) $display("FAIL cfg_val=%0d", cfg_val);
    if (neg_r !== 8'hff) $display("FAIL neg_r=%0h", neg_r);
    if (slot_tag !== 1'b0) $display("FAIL slot_tag=%b", slot_tag);

    // Clock edge while async reset is asserted and en=1:
    // tag stays 0 (reset), while unreset payload register captures d=99 in BOTH SV and FIRRTL!
    tick();
    if (slot_tag !== 1'b0) $display("FAIL slot_tag during rst=%b", slot_tag);
    if (slot_raw[8:1] !== 8'd99) $display("FAIL payload during rst=%0d", slot_raw[8:1]);

    // Release reset and clock with d=17.
    clk_rst = 0; d = 8'd17;
    tick();
    if (slot_tag !== 1'b1) $display("FAIL slot_tag after=%b", slot_tag);
    if (slot_raw[8:1] !== 8'd17) $display("FAIL payload after=%0d", slot_raw[8:1]);
    if (cfg_val !== 8'd0) $display("FAIL cfg_val after=%0d", cfg_val);
    if (neg_r !== 8'd17) $display("FAIL neg_r after=%0d", neg_r);

    $display("H %0d %0d %0h %b", cfg_val, slot_raw[8:1], neg_r, slot_tag);
    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "ResetEdgeTop", tb);
}

#[test]
fn sim_for_loop_ripple_adder_and_module_if() {
    let src = r#"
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

module RippleAdder(w: UInt, negate: Bool, t: Timing) {
  input a(t): Bits(w);
  input b(t): Bits(w);
  input cin(t): Bits(1);
  output sum(t): Bits(w);
  output cout(t): Bits(1);
} {
  logic carry(t): Array(Bits(1), w + 1);
  logic raw_sum(t): Bits(w);
  assign carry[0] = cin;
  for i in 0..w {
    mod fa = FullAdder(t);
    assign fa.a = a{i};
    assign fa.b = b{i};
    assign fa.cin = carry[i];
    assign raw_sum{i} = fa.sum;
    assign carry[i + 1] = fa.cout;
  }
  assign cout = carry[w];
  if negate {
    assign sum = ~raw_sum;
  } else {
    assign sum = raw_sum;
  }
}

@top
module ForSimTop(t: Timing) {
  input a(t): Bits(4);
  input b(t): Bits(4);
  input cin(t): Bits(1);
  output sum(t): Bits(4);
  output nsum(t): Bits(4);
  output cout(t): Bits(1);
  output ncout(t): Bits(1);
  output rev_bits(t): Bits(4);
} {
  mod add_p = RippleAdder(4, false, t);
  mod add_n = RippleAdder(4, true, t);
  assign {
    add_p.a = a;
    add_p.b = b;
    add_p.cin = cin;
    sum = add_p.sum;
    cout = add_p.cout;
    add_n.a = a;
    add_n.b = b;
    add_n.cin = cin;
    nsum = add_n.sum;
    ncout = add_n.cout;
  }
  comb {
    for i in 0..4 {
      rev_bits{i} = a{3 - i};
    }
  }
}
"#;

    let tb = r#"
module tb;
  logic [3:0] a, b, sum, nsum, rev_bits;
  logic cin, cout, ncout;
  logic [4:0] exp;
  logic [3:0] exp_rev;
  integer i;

  ForSimTop dut (
    .a(a),
    .b(b),
    .cin(cin),
    .sum(sum),
    .nsum(nsum),
    .cout(cout),
    .ncout(ncout),
    .rev_bits(rev_bits)
  );

  initial begin
    for (i = 0; i < 32; i = i + 1) begin
      a = i[3:0];
      b = (i[3:0] * 3) & 4'hF;
      cin = i[4];
      #1;
      exp = {1'b0, a} + {1'b0, b} + {4'b0, cin};
      exp_rev = {a[0], a[1], a[2], a[3]};
      if ({cout, sum} !== exp)
        $display("FAIL sum i=%0d a=%h b=%h cin=%b got=%b exp=%b", i, a, b, cin, {cout, sum}, exp);
      if (nsum !== ~exp[3:0] || ncout !== exp[4])
        $display("FAIL nsum i=%0d got=%h/%b exp=%h/%b", i, nsum, ncout, ~exp[3:0], exp[4]);
      if (rev_bits !== exp_rev)
        $display("FAIL rev i=%0d got=%h exp=%h", i, rev_bits, exp_rev);
      $display("R %0d %h %h %b %b %h", i, sum, nsum, cout, ncout, rev_bits);
    end
    $display("PASS");
    $finish;
  end
endmodule
"#;

    diff_sim(src, "ForSimTop", tb);
}

#[test]
fn sim_decoded_write_ports() {
    for n in [1usize, 3, 4] {
        let width = n.next_power_of_two().trailing_zeros();
        let src = format!(
            r#"
struct Entry {{ valid: Bits(1), data: Bits(8) }}
@top module Top(clk: Clock(reset: sync)) {{
  input addr(Dynamic(clk)): Bits({width});
  input en(Dynamic(clk));
  input d(Dynamic(clk)): Bits(8);
  output q(Dynamic(clk)): Entry;
}} {{
  reg bank(Dynamic(clk)): Array(Entry, {n}) = 0;
  seq clk {{ if en {{ bank.write(addr, .{{ valid: 1, data: d }}); }}; }}
  assign q = bank.select(addr);
}}"#
        );
        let port = if n == 1 { "" } else { ".addr(addr)," };
        let tb = format!(
            r#"
module tb;
 logic clk=0, rst=1, en=0;
 logic [1:0] addr=0;
 logic [7:0] d;
 wire [8:0] q;
 Top dut({port}.clk(clk),.clk_rst(rst),.en(en),.d(d),.q(q));
 task tick; #1;clk=1;#1;clk=0;endtask
 initial begin
   tick; rst=0; en=1;
   for(integer i=0;i<{n};i=i+1) begin
     addr=i;d=i+10;#1;if(q!==0)$fatal;tick;
     if(q!=={{d,1'b1}})$fatal;
   end
   if({n}==3) begin addr=3;tick;if(q!==0)$fatal;end
   en=0;d=0;
   for(integer i=0;i<{n};i=i+1) begin
     addr=i;tick;if(q!==(2*i+21))$fatal;
   end
   $display("PASS");
 end
endmodule"#
        );
        diff_sim(&src, "Top", &tb);
    }
}

#[test]
fn sim_collection_and_arithmetic_operations() {
    let src = r#"
@top module Top(t: Timing) {
 input x(t): Int(4);
 input y(t): Int(4);
 input idx(t): Bits(2);
 input xs(t): Array(Int(4),4);
 output count(t): Int(3);
 output first(t): Bits(4);
 output enc(t): Option(Bits(2));
 output oh(t): Bits(4);
 output single(t);
 output part(t): Bits(3);
 output low(t): Int(2);
 output sum(t): Int(5);
 output product(t): Int(8);
 output quot(t): Int(4);
 output remainder_v(t): Int(4);
 output picked(t): Int(4);
 output pairs(t): Array(Tuple(Int(4),Int(4)),4);
 output reduced(t): Int(4);
 output folded(t): Int(4);
 output mapped(t): Array(Int(4),4);
} {
 let add = #(input a(t): Int(4), input b(t): Int(4)) -> output z(t): Int(4) => a + b;
 let sub = #(input a(t): Int(4), input b(t): Int(4)) -> output z(t): Int(4) => a - b;
 let inc = #(input i(t): Bits(2), input a(t): Int(4)) -> output z(t): Int(4) => a + i.zextend(4).asInt();
 assign {
  count = x.popCount();
  first = x.firstOne();
  enc = x.priorityEncode();
  oh = idx.oneHot(4);
  single = x.selectBit(idx);
  part = x.selectSlice(idx,3);
  low = x.truncate(2);
  sum = x.wideAdd(y);
  product = x.fullMul(y);
  quot = x.sdiv(y);
  remainder_v = x.srem(y);
  picked = xs.selectOneHot(oh);
  pairs = xs.zip(xs);
  reduced = xs.reduce(add);
  folded = xs.fold(1#4,sub);
  mapped = xs.mapIndexed(inc);
 }
}"#;
    diff_sim(
        src,
        "Top",
        r#"
module tb;
 logic [3:0] x,y;
 logic [1:0] idx;
 logic [15:0] xs=16'h4321;
 wire [2:0] count,enc,part;
 wire [3:0] first,oh,quot,remainder_v,picked,reduced,folded;
 wire single;
 wire [1:0] low;
 wire [4:0] sum;
 wire [7:0] product;
 wire [31:0] pairs;
 wire [15:0] mapped;
 Top dut(.*);
 initial begin
  for(integer i=0;i<16;i=i+1) for(integer j=1;j<16;j=j+1) begin
    x=i;y=j;idx=j;#1;
    if (first!==(x & -x) || count!==$countones(x) || enc[0] !== (x!=0)) $fatal;
    if (enc[0] && (4'b1<<enc[2:1])!==first) $fatal;
    if (single!==x[idx] || oh!==(4'b1<<idx) || part!==((i>>idx)&7) || low!==x[1:0]) $fatal;
    if (sum!==i+j || product!==i*j || $signed(quot)!==($signed(x)/$signed(y)) || $signed(remainder_v)!==($signed(x)%$signed(y))) $fatal;
    if (picked!==idx+1 || pairs!==32'h44332211 || reduced!==10 || folded!==7 || mapped!==16'h7531) $fatal;
  end
  $display("PASS");
 end
endmodule"#,
    );
}

#[test]
fn sim_priority_chain() {
    let src = r#"module Pick(n: UInt, clk: Clock) where n >= 2 {
 input ready(Dynamic(clk)): Bits(n);
 output valid(Dynamic(clk));
 output grant(Dynamic(clk)): Bits(n);
 output idx(Dynamic(clk)): Bits(clog2(n));
} {
 logic seen(Dynamic(clk)): Bits(n + 1);
 logic pick(Dynamic(clk)): Array(Bits(clog2(n)), n + 1);
 assign seen{0} = 0;
 assign pick[0] = 0.toBits(clog2(n));
 for i in 0..n {
  assign grant{i} = ready{i} && (!seen{i});
  assign seen{i + 1} = seen{i} || ready{i};
  assign pick[i+1] = grant{i} ? i.toBits(clog2(n)) : pick[i];
 }
 assign valid = seen{n};
 assign idx = pick[n];
}
@top
module Top(clk: Clock) {
 input ready(Dynamic(clk)): Bits(8);
 output valid(Dynamic(clk));
 output grant(Dynamic(clk)): Bits(8);
 output idx(Dynamic(clk)): Bits(3);
} {
 mod p = Pick(8,clk);
 assign { p.ready = ready; valid = p.valid; grant = p.grant; idx = p.idx; }
}"#;
    diff_sim(
        src,
        "Top",
        r#"
module tb;
logic [7:0] ready;
wire valid; wire [7:0] grant; wire [2:0] idx;
Top dut(.*);
initial begin
 for(integer i=0;i<256;i=i+1) begin
 ready=i; #1;
 if(valid !== (i!=0) || grant !== (ready & -ready) || (valid && ((8'b1<<idx) !== grant))) $fatal;
 end
 $display("PASS priority 256 masks");
end
endmodule"#,
    );
}

#[test]
fn sim_synchronize_and_with_reset_from() {
    // End-to-end 2-way differential test (neo-sv vs firtool+firrtl) + verilator lint:
    // Exercises Synchronize (default 2-stage, 3-stage, gated) and withResetFrom
    // (async active-low @top reset source, child async reset, 2-cycle sync release).
    let src = r#"
module ResettableCounter(clk: Clock) where clk.hasReset {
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
module CrossingsTop(
  clk_a: Clock(reset: async, active: low),
  clk_b: Clock,
) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input flag_in(Dynamic(clk_a)): Bits(1);
  input en_b(Dynamic(clk_b)): Bits(1);
  input inc_b(Dynamic(clk_b)): Bits(1);
  output reg sync2_q(Dynamic(clk_b)): Bits(1) noreset;
  output reg sync3_q(Dynamic(clk_b)): Bits(1) noreset;
  output reg syncg_q(Dynamic(clk_b)): Bits(1) noreset;
  output reg local_r(Dynamic(clk_b_r)): Int(8) = 5#8;
  output inline_r(Dynamic(clk_b)): Int(8);
  output child_cnt(Dynamic(clk_b)): Int(8);
} {
  reg src_reg(Dynamic(clk_a)): Bits(1) = 0#1;
  reg r_inline(Dynamic(clk_b.withResetFrom(clk_a))): Int(8) = 2#8;
  mod counter = ResettableCounter(clk_b_r);
  assign counter.inc = inc_b;
  assign inline_r = r_inline;
  assign child_cnt = counter.cnt;

  let g_b = clk_b.gate(en_b);
  seq clk_a {
    src_reg = flag_in;
  }
  seq clk_b {
    sync2_q = Synchronize(src_reg, clk_b);
    sync3_q = Synchronize(src_reg, clk_b, stages: 3);
    syncg_q = Synchronize(src_reg, g_b);
  }
  seq clk_b_r {
    if inc_b {
      local_r = local_r + 1#8;
      r_inline = r_inline + 1#8;
    }
  }
}
"#;

    let tb = r#"
module tb;
  logic clk_a, clk_a_rst_n, clk_b, flag_in, en_b, inc_b;
  wire sync2_q, sync3_q, syncg_q;
  wire [7:0] local_r, inline_r, child_cnt;

  CrossingsTop dut (
    .clk_a(clk_a),
    .clk_a_rst_n(clk_a_rst_n),
    .clk_b(clk_b),
    .flag_in(flag_in),
    .en_b(en_b),
    .inc_b(inc_b),
    .sync2_q(sync2_q),
    .sync3_q(sync3_q),
    .syncg_q(syncg_q),
    .local_r(local_r),
    .inline_r(inline_r),
    .child_cnt(child_cnt)
  );

  task tick_a;
    begin #5; clk_a = 1'b1; #5; clk_a = 1'b0; #1; end
  endtask

  task tick_b;
    begin #5; clk_b = 1'b1; #5; clk_b = 1'b0; #1; end
  endtask

  initial begin
    clk_a = 0; clk_b = 0;
    clk_a_rst_n = 1; flag_in = 0; en_b = 1; inc_b = 0;
    #1;

    // Assert async reset: propagates immediately through _clk_b_rst_sync_1
    // to `local_r` (= 5), `r_inline` (= 2), and `counter.cnt` (= 0).
    clk_a_rst_n = 0;
    #1;
    if (local_r !== 8'd5 || inline_r !== 8'd2 || child_cnt !== 8'd0)
      $display("FAIL async assert: local_r=%0d inline_r=%0d child_cnt=%0d", local_r, inline_r, child_cnt);

    // Tick clk_b while reset is held: reset stays asserted.
    inc_b = 1;
    tick_b();
    if (local_r !== 8'd5 || inline_r !== 8'd2 || child_cnt !== 8'd0)
      $display("FAIL reset held: local_r=%0d inline_r=%0d child_cnt=%0d", local_r, inline_r, child_cnt);

    // Release clk_a_rst_n: takes 2 clk_b edges to synchronously release reset.
    clk_a_rst_n = 1;
    #1;
    tick_b(); // sync_0 <= 0, sync_1 <= 1 -> still in reset after edge
    if (local_r !== 8'd5 || inline_r !== 8'd2 || child_cnt !== 8'd0)
      $display("FAIL release cycle 1: local_r=%0d inline_r=%0d child_cnt=%0d", local_r, inline_r, child_cnt);
    tick_b(); // sync_1 <= 0, but local_r/cnt saw sync_1==1 before edge -> still reset
    if (local_r !== 8'd5 || inline_r !== 8'd2 || child_cnt !== 8'd0)
      $display("FAIL release cycle 2: local_r=%0d inline_r=%0d child_cnt=%0d", local_r, inline_r, child_cnt);
    tick_b(); // now reset is released -> counters advance!
    if (local_r !== 8'd6 || inline_r !== 8'd3 || child_cnt !== 8'd1)
      $display("FAIL post-release advance: local_r=%0d inline_r=%0d child_cnt=%0d", local_r, inline_r, child_cnt);

    // Flush zeros cleanly through all Synchronize chains, then launch 1 on clk_a.
    tick_b(); tick_b(); tick_b(); tick_b();
    if (sync2_q !== 1'b0 || sync3_q !== 1'b0 || syncg_q !== 1'b0)
      $display("FAIL flush zeros: %b %b %b", sync2_q, sync3_q, syncg_q);
    flag_in = 1;
    tick_a(); // src_reg <= 1
    en_b = 0;
    tick_b(); // sync2 stage1 <= 1 (syncg frozen)
    tick_b(); // sync2 stage2 <= 1, sync2_q still captures pre-edge stage2=0!
    if (sync2_q !== 1'b0) $display("FAIL sync2 premature=%b", sync2_q);
    tick_b(); // sync2_q captures stage2=1! sync3 stage3 <= 1, sync3_q captures 0
    if (sync2_q !== 1'b1 || sync3_q !== 1'b0 || syncg_q !== 1'b0)
      $display("FAIL sync step 3: %b %b %b", sync2_q, sync3_q, syncg_q);
    tick_b(); // sync3_q captures stage3=1! syncg still frozen
    if (sync3_q !== 1'b1 || syncg_q !== 1'b0)
      $display("FAIL sync step 4: %b %b", sync3_q, syncg_q);

    en_b = 1;
    tick_b(); tick_b(); tick_b();
    if (syncg_q !== 1'b1) $display("FAIL gated sync never arrived");

    $display("PASS crossings %0d %0d %0d %b %b %b", local_r, inline_r, child_cnt, sync2_q, sync3_q, syncg_q);
    $finish;
  end
endmodule
"#;

    diff_sim(src, "CrossingsTop", tb);

    // Also test a sync `@top` reset source driving `withResetFrom`:
    // asserting `clk_a_rst` resets the synchronized registers on `clk_b` immediately (async assert).
    let sync_src = r#"
@top
module SyncSrcCrossTop(clk_a: Clock(reset: sync), clk_b: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input d_a(Dynamic(clk_a)): Int(8);
  output reg q_a(Dynamic(clk_a)): Int(8) = 1#8;
  output reg q_b(Dynamic(clk_b_r)): Int(8) = 9#8;
} {
  seq clk_a { q_a = d_a; }
  seq clk_b_r { q_b = q_b + 1#8; }
}
"#;
    let sync_tb = r#"
module tb;
  logic clk_a, clk_a_rst, clk_b;
  logic [7:0] d_a;
  wire [7:0] q_a, q_b;

  SyncSrcCrossTop dut (
    .clk_a(clk_a), .clk_a_rst(clk_a_rst), .clk_b(clk_b), .d_a(d_a), .q_a(q_a), .q_b(q_b)
  );

  initial begin
    clk_a = 0; clk_b = 0; d_a = 8'd42; clk_a_rst = 1'b1;
    #1;
    if (q_b !== 8'd9) $display("FAIL sync-src immediate async assert q_b=%0d", q_b);
    #5; clk_a = 1'b1; #5; clk_a = 1'b0; #1;
    if (q_a !== 8'd1) $display("FAIL q_a reset=%0d", q_a);
    clk_a_rst = 1'b0;
    #5; clk_a = 1'b1; clk_b = 1'b1; #5; clk_a = 1'b0; clk_b = 1'b0; #1;
    #5; clk_b = 1'b1; #5; clk_b = 1'b0; #1;
    if (q_b !== 8'd9) $display("FAIL sync-src 2-cycle release q_b=%0d", q_b);
    #5; clk_b = 1'b1; #5; clk_b = 1'b0; #1;
    if (q_a !== 8'd42 || q_b !== 8'd10) $display("FAIL post-release q_a=%0d q_b=%0d", q_a, q_b);
    $display("PASS sync_src %0d %0d", q_a, q_b);
    $finish;
  end
endmodule
"#;
    diff_sim(sync_src, "SyncSrcCrossTop", sync_tb);
}

#[test]
fn sim_divided_clocks_and_aligned_crossings() {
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

module Upsample(ts: Timing, fast: Clock)
where ts.clock == fast.divide(2) {
  input x(ts): Int(8);
  output reg y(ts.on(fast) + 1): Int(8) = 0#8;
  output comb_out(ts.on(fast)): Int(8);
} {
  seq fast {
    y = x;
  }
  assign comb_out = x;
}

@top
module DivSimTop(
  fast: Clock(reset: sync),
  aux: Clock,
) {
  let slow = fast.divide(2);
  let ts = Timing(slow);
  input en(Dynamic(fast)): Bits(1);
  input x(Dynamic(fast)): Int(8);
  input x_s(ts.on(fast)): Int(8);
  output out_down(Dynamic(fast)): Int(8);
  output out_up_reg(Dynamic(fast)): Int(8);
  output out_up_comb(Dynamic(fast)): Int(8);
  output out_p1(Dynamic(fast)): Int(8);
  output out_m3(Dynamic(fast)): Int(8);
  output out_c4(Dynamic(fast)): Int(8);
  output out_d4_p2(Dynamic(fast)): Int(8);
  output out_dg(Dynamic(fast)): Int(8);
  output out_gd(Dynamic(fast)): Int(8);
  output out_reg(Dynamic(fast)): Int(8);
  output out_aux(Dynamic(aux)): Int(8);
} {
  mod down = Downsample(ts, fast);
  assign down.x = x_s;

  mod up = Upsample(ts + 1, fast);
  assign up.x = down.y;

  let d2_p1 = fast.divide(2, phase: 1);
  reg r_p1(Dynamic(d2_p1)): Int(8) = 0#8;
  seq d2_p1 { r_p1 = x; }

  let m3 = fast.divide(3, phase: 1);
  reg r_m3(Dynamic(m3)): Int(8) = 0#8;
  seq m3 { r_m3 = x; }

  let c4 = slow.divide(2);
  reg r_c4(Dynamic(c4)): Int(8) = 0#8;
  seq c4 { r_c4 = x; }

  let d4_p2 = fast.divide(4, phase: 2);
  reg r_d4_p2(Dynamic(d4_p2)): Int(8) = 0#8;
  seq d4_p2 { r_d4_p2 = x; }

  let dg = slow.gate(en);
  let gd = fast.gate(en).divide(2);
  reg r_dg(Dynamic(dg)): Int(8) = 0#8;
  reg r_gd(Dynamic(gd)): Int(8) = 0#8;
  seq dg { r_dg = x; }
  seq gd { r_gd = x; }

  logic slow_in(ts): Int(8) = x_s;
  assign out_reg = Reg(slow_in, reset: 0#8);

  let aux_r = aux.divide(2).withResetFrom(fast);
  reg r_aux(Dynamic(aux_r)): Int(8) = 5#8;
  seq aux_r { r_aux = r_aux + 1#8; }

  assign {
    out_down = down.y;
    out_up_reg = up.y;
    out_up_comb = up.comb_out;
    out_p1 = r_p1;
    out_m3 = r_m3;
    out_c4 = r_c4;
    out_d4_p2 = r_d4_p2;
    out_dg = r_dg;
    out_gd = r_gd;
    out_aux = r_aux;
  }
}
"#;

    let tb = r#"
module tb;
  logic fast, fast_rst, aux, en;
  logic [7:0] x, x_s;
  wire [7:0] out_down, out_up_reg, out_up_comb, out_p1, out_m3, out_c4, out_d4_p2, out_dg, out_gd, out_reg, out_aux;

  DivSimTop dut (
    .fast(fast),
    .fast_rst(fast_rst),
    .aux(aux),
    .en(en),
    .x(x),
    .x_s(x_s),
    .out_down(out_down),
    .out_up_reg(out_up_reg),
    .out_up_comb(out_up_comb),
    .out_p1(out_p1),
    .out_m3(out_m3),
    .out_c4(out_c4),
    .out_d4_p2(out_d4_p2),
    .out_dg(out_dg),
    .out_gd(out_gd),
    .out_reg(out_reg),
    .out_aux(out_aux)
  );

  task tick_fast;
    begin
      #5; fast = 1'b1; #5; fast = 1'b0; #1;
    end
  endtask

  task tick_aux;
    begin
      #5; aux = 1'b1; #5; aux = 1'b0; #1;
    end
  endtask

  task check_vals(
    input int cyc,
    input logic [7:0] e_down,
    input logic [7:0] e_up_reg,
    input logic [7:0] e_up_comb,
    input logic [7:0] e_p1,
    input logic [7:0] e_m3,
    input logic [7:0] e_c4,
    input logic [7:0] e_d4_p2,
    input logic [7:0] e_dg,
    input logic [7:0] e_gd,
    input logic [7:0] e_reg
  );
    begin
      if (out_down !== e_down || out_up_reg !== e_up_reg || out_up_comb !== e_up_comb ||
          out_p1 !== e_p1 || out_m3 !== e_m3 || out_c4 !== e_c4 || out_d4_p2 !== e_d4_p2 ||
          out_dg !== e_dg || out_gd !== e_gd || out_reg !== e_reg) begin
        $display("FAIL cyc=%0d got=(%0d,%0d,%0d,%0d,%0d,%0d,%0d,%0d,%0d,%0d) exp=(%0d,%0d,%0d,%0d,%0d,%0d,%0d,%0d,%0d,%0d)",
          cyc, out_down, out_up_reg, out_up_comb, out_p1, out_m3, out_c4, out_d4_p2, out_dg, out_gd, out_reg,
          e_down, e_up_reg, e_up_comb, e_p1, e_m3, e_c4, e_d4_p2, e_dg, e_gd, e_reg);
      end
    end
  endtask

  initial begin
    fast = 0; aux = 0; fast_rst = 1; en = 0; x = 0; x_s = 0;
    tick_fast();
    fast_rst = 0;

    // Cycle 0 (en=0, x=1): div2_p0, div4_p0 active; dg & gd disabled.
    x = 8'd1; x_s = 8'd1; en = 1'b0; tick_fast();
    check_vals(0, 8'd1, 8'd0, 8'd1, 8'd0, 8'd0, 8'd1, 8'd0, 8'd0, 8'd0, 8'd1);

    // Cycle 1 (en=1, x=11): div2_p1, div3_p1, gd(cnt=0) active.
    x = 8'd11; x_s = 8'd11; en = 1'b1; tick_fast();
    check_vals(1, 8'd1, 8'd1, 8'd1, 8'd11, 8'd11, 8'd1, 8'd0, 8'd0, 8'd11, 8'd1);

    // Cycle 2 (en=1, x=21): div2_p0, div4_p2, dg active; gd(cnt=1) holds.
    x = 8'd21; x_s = 8'd21; en = 1'b1; tick_fast();
    check_vals(2, 8'd21, 8'd1, 8'd21, 8'd11, 8'd11, 8'd1, 8'd21, 8'd21, 8'd11, 8'd21);

    // Cycle 3 (en=1, x=31): div2_p1, gd(cnt=0) active.
    x = 8'd31; x_s = 8'd31; en = 1'b1; tick_fast();
    check_vals(3, 8'd21, 8'd21, 8'd21, 8'd31, 8'd11, 8'd1, 8'd21, 8'd21, 8'd31, 8'd21);

    // Cycle 4 (en=1, x=41): div2_p0, div3_p1, div4_p0, dg active.
    x = 8'd41; x_s = 8'd41; en = 1'b1; tick_fast();
    check_vals(4, 8'd41, 8'd21, 8'd41, 8'd31, 8'd41, 8'd41, 8'd21, 8'd41, 8'd31, 8'd41);

    // Cycle 5 (en=0, x=51): div2_p1 active; gd disabled so gd_cnt stays 0.
    x = 8'd51; x_s = 8'd51; en = 1'b0; tick_fast();
    check_vals(5, 8'd41, 8'd41, 8'd41, 8'd51, 8'd41, 8'd41, 8'd21, 8'd41, 8'd31, 8'd41);

    // Cycle 6 (en=1, x=61): div2_p0, div4_p2, dg active; gd(cnt=0) captures 61 and flips gd_cnt->1.
    x = 8'd61; x_s = 8'd61; en = 1'b1; tick_fast();
    check_vals(6, 8'd61, 8'd41, 8'd61, 8'd51, 8'd41, 8'd41, 8'd61, 8'd61, 8'd61, 8'd61);

    // Cycle 7 (en=1, x=71): div2_p1, div3_p1 active; gd(cnt=1) holds 61 and flips gd_cnt->0.
    x = 8'd71; x_s = 8'd71; en = 1'b1; tick_fast();
    check_vals(7, 8'd61, 8'd61, 8'd61, 8'd71, 8'd71, 8'd41, 8'd61, 8'd61, 8'd61, 8'd61);

    // Verify aux.divide(2).withResetFrom(fast): 2 release edges stay 5, then even aux ticks increment.
    tick_aux(); tick_aux();
    if (out_aux !== 8'd5) $display("FAIL aux release=%0d", out_aux);
    tick_aux(); // aux edge 0 after release -> r_aux = 6, aux_div2_cnt = 1
    if (out_aux !== 8'd6) $display("FAIL aux step 0=%0d", out_aux);
    tick_aux(); // aux edge 1 after release -> hold 6, aux_div2_cnt = 0
    if (out_aux !== 8'd6) $display("FAIL aux step 1=%0d", out_aux);
    tick_aux(); // aux edge 2 after release -> r_aux = 7
    if (out_aux !== 8'd7) $display("FAIL aux step 2=%0d", out_aux);

    $display("PASS divsim %0d %0d %0d %0d %0d %0d", out_down, out_m3, out_c4, out_dg, out_gd, out_aux);
    $finish;
  end
endmodule
"#;

    diff_sim(src, "DivSimTop", tb);
}

#[test]
fn sim_module_clock_outputs_clock_mode_and_external_pll_osc() {
    let compile_mode =
        |source: &str, top: &str, mode: ClockMode, ext_stub: Option<&str>| -> String {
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
            let res =
                elaborate_with_options(&prog, &checked, None, ElabOptions { clock_mode: mode });
            if !res.diagnostics.is_empty() || res.design.is_none() {
                let fmt = DiagnosticFormatter::new(false);
                panic!(
                    "Elab errors:\n{}",
                    fmt.format_all(&res.diagnostics, ws.source_db())
                );
            }
            let design = res.design.unwrap();
            verify_design(&design).expect("verify_design");
            let sv = emit_sv(&design, &SvOptions::default());
            let lint_sv = match ext_stub {
                Some(stub) => format!("{sv}\n{stub}"),
                None => sv.clone(),
            };
            verilator_lint(&lint_sv, top, false);
            sv
        };

    // A. RTL `ClockDiv` + `gate(en)` with syncReset in Enable vs Clock mode.
    let src_div = r#"
module ClockDiv(clk_in: Clock) {
  output clk_out: Clock = clk_in.divide(4);
  output reg tick_cnt(Dynamic(clk_out)): Int(8) = 0#8;
} {
  seq clk_out { tick_cnt = tick_cnt + 1#8; }
}

@top
module DivModeTop(clk: Clock(reset: sync)) {
  let td = Timing(clk.divide(4));
  input en(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(8);
  input x_s(td.on(clk)): Int(8);
  output out_div(Dynamic(clk)): Int(8);
  output out_cnt(Dynamic(clk)): Int(8);
  output out_gate(Dynamic(clk)): Int(8);
} {
  mod d = ClockDiv(clk);
  reg cap(td + 1): Int(8) = 0#8;
  seq d.clk_out { cap = x_s; }

  let g = clk.gate(en);
  reg rg(Dynamic(g)): Int(8) = 0x5a#8;
  seq g { rg = x; }

  assign out_div = cap;
  assign out_cnt = d.tick_cnt;
  assign out_gate = rg;
}
"#;
    let sv_en = compile_mode(src_div, "DivModeTop", ClockMode::Enable, None);
    let sv_clk = compile_mode(src_div, "DivModeTop", ClockMode::Clock, None);
    assert!(!sv_en.contains("module neo_clock_gate"));
    assert!(sv_clk.contains("module neo_clock_gate"));

    let tb_div = r#"
module tb;
  logic clk = 0;
  logic clk_rst = 1;
  logic en = 0;
  logic [7:0] x = 8'd0;
  logic [7:0] x_s = 8'd0;
  logic [7:0] out_div, out_cnt, out_gate;

  DivModeTop dut(
    .clk(clk), .clk_rst(clk_rst), .en(en), .x(x), .x_s(x_s),
    .out_div(out_div), .out_cnt(out_cnt), .out_gate(out_gate)
  );

  task tick; begin #5; clk = 1; #5; clk = 0; #1; end endtask

  initial begin
    // Even with en=0 during syncReset, gated register must reset to 8'h5a!
    x = 8'hff; x_s = 8'hff; en = 0; tick();
    if (out_gate !== 8'h5a || out_cnt !== 8'd0 || out_div !== 8'd0)
      $display("FAIL rst gate=%h cnt=%0d div=%0d", out_gate, out_cnt, out_div);
    clk_rst = 0;

    for (int i = 0; i < 12; i++) begin
      x = 8'(i * 7 + 3);
      x_s = 8'(i * 11 + 5);
      en = (i % 3 == 1);
      tick();
      $display("CYC %0d div=%0d cnt=%0d gate=%0d", i, out_div, out_cnt, out_gate);
    end
    if (out_cnt !== 8'd3) $display("FAIL final cnt=%0d", out_cnt);
    $display("PASS");
    $finish;
  end
endmodule
"#;
    let out_en = normalize_vvp_output(&run_iverilog_tb(&sv_en, tb_div));
    let out_clk = normalize_vvp_output(&run_iverilog_tb(&sv_clk, tb_div));
    assert_eq!(
        out_en, out_clk,
        "Enable vs Clock mode trace mismatch:\nENABLE:\n{out_en}\nCLOCK:\n{out_clk}"
    );

    // B. External Verilog `Pll` (both initial toggle phases) with 1-cycle `syncReset`,
    //    verifying `ensure_sync_reset_stretcher` resets registers on `pll.clk_out` regardless of phase.
    let src_pll = r#"
module Pll(clk_in: Clock) {
  output clk_out: Clock(family: clk_in, divide: 2);
} {
  external(clk_in, clk_out);
}

@top
module PllTop(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): Int(8);
  output out(Dynamic(clk)): Int(8);
} {
  mod pll = Pll(clk);
  reg q(Dynamic(pll.clk_out)): Int(8) = 55#8;
  seq pll.clk_out { q = d; }
  assign out = q;
}
"#;
    let pll_lint_stub = r#"
module Pll(input logic clk_in, output logic clk_out);
  logic phase = 1'b0;
  assign clk_out = phase;
  always @(posedge clk_in) phase <= ~phase;
endmodule
"#;
    let sv_pll = compile_mode(src_pll, "PllTop", ClockMode::Enable, Some(pll_lint_stub));
    for init_q in [0u8, 1u8] {
        let ext_and_tb = format!(
            r#"
module Pll(input logic clk_in, output logic clk_out);
  logic phase = 1'b{init_q};
  assign clk_out = phase;
  always @(posedge clk_in) phase <= ~phase;
endmodule

module tb;
  logic clk = 0;
  logic clk_rst = 1;
  logic [7:0] d = 8'd99;
  logic [7:0] out;
  PllTop dut(.clk(clk), .clk_rst(clk_rst), .d(d), .out(out));
  task tick; begin #5; clk = 1; #5; clk = 0; #1; end endtask
  initial begin
    // Single 1-cycle sync reset pulse on clk.
    clk_rst = 1; tick();
    clk_rst = 0;
    // Allow 1 more clk cycle while stretcher is active so both PLL phases see a rising edge.
    tick();
    if (out !== 8'd55) $display("FAIL phase={init_q} post-reset out=%0d", out);
    // Steady state: stretcher releases, d captures on subsequent PLL edges.
    d = 8'd88; tick(); tick(); tick(); tick();
    if (out !== 8'd88) $display("FAIL phase={init_q} steady out=%0d", out);
    $display("PASS pll_{init_q}");
    $finish;
  end
endmodule
"#
        );
        run_iverilog_tb(&sv_pll, &ext_and_tb);
    }

    // C. External Verilog `Osc` + `withResetFrom(sys)`: async assert, 2-cycle sync release.
    let src_osc = r#"
module Osc() {
  output clk_out: Clock;
} {
  external(clk_out);
}

@top
module OscTop(sys: Clock(reset: sync)) {
  output out_sync(Dynamic(sys)): Bits(1);
} {
  mod osc = Osc();
  let c_osc = osc.clk_out.withResetFrom(sys);
  reg r(Dynamic(c_osc)): Int(8) = 33#8;
  seq c_osc { r = r + 1#8; }
  let r_changed = if r == 33#8 { 0#1 } else { 1#1 };
  assign out_sync = Synchronize(r_changed, sys);
}
"#;
    let osc_lint_stub = r#"
/* verilator lint_off UNDRIVEN */
module Osc(output logic clk_out);
  logic osc_drv;
  assign clk_out = osc_drv;
endmodule
/* verilator lint_on UNDRIVEN */
"#;
    let sv_osc = compile_mode(src_osc, "OscTop", ClockMode::Enable, Some(osc_lint_stub));
    let tb_osc = r#"
module Osc(output logic clk_out);
  initial clk_out = 1'b0;
  always #7 clk_out = ~clk_out;
endmodule

module tb;
  logic sys = 0;
  logic sys_rst = 0;
  logic out_sync;
  OscTop dut(.sys(sys), .sys_rst(sys_rst), .out_sync(out_sync));
  initial begin
    // Async assert resets immediately while sys edge occurs.
    #1 sys_rst = 1;
    #1;
    if (dut.r !== 8'd33) $display("FAIL async assert r=%0d", dut.r);
    // Sync release needs sys edge to clear sys_rst, then 2 posedges of osc.clk_out before incrementing.
    #2 sys = 1; #2 sys = 0;
    sys_rst = 0;
    @(posedge dut.osc_clk_out); #1;
    if (dut.r !== 8'd33) $display("FAIL release stage 1 r=%0d", dut.r);
    @(posedge dut.osc_clk_out); #1;
    if (dut.r !== 8'd33) $display("FAIL release stage 2 r=%0d", dut.r);
    @(posedge dut.osc_clk_out); #1;
    if (dut.r !== 8'd34) $display("FAIL post-release r=%0d", dut.r);
    $display("PASS osc");
    $finish;
  end
endmodule
"#;
    run_iverilog_tb(&sv_osc, tb_osc);
}

#[test]
fn sim_multibit_cdc_gray_handshake_and_async_fifo() {
    let src = r#"
struct Pkt {
  tag: Bits(4),
  data: Int(12),
}

@top
module MultibitCdcTop(clk_a: Clock(reset: sync), clk_b: Clock(reset: async)) {
  input cnt_en(Dynamic(clk_a)): Bits(1);
  input hs_push(Dynamic(clk_a)): Bits(1);
  input hs_tag(Dynamic(clk_a)): Bits(4);
  input hs_data(Dynamic(clk_a)): Int(12);
  input hs_deq_rdy(Dynamic(clk_b)): Bits(1);
  input f2_push(Dynamic(clk_a)): Bits(1);
  input f2_data(Dynamic(clk_a)): Bits(8);
  input f2_deq_rdy(Dynamic(clk_b)): Bits(1);
  input f4_push(Dynamic(clk_a)): Bits(1);
  input f4_data(Dynamic(clk_a)): Int(8);
  input f4_deq_rdy(Dynamic(clk_b)): Bits(1);
  input ft_push(Dynamic(clk_a)): Bits(1);
  input ft_deq_rdy(Dynamic(clk_b)): Bits(1);

  output gray8(Dynamic(clk_b)): Int(8);
  output hs_enq_rdy(Dynamic(clk_a)): Bits(1);
  output hs_vld(Dynamic(clk_b)): Bits(1);
  output hs_out_tag(Dynamic(clk_b)): Bits(4);
  output hs_out_data(Dynamic(clk_b)): Int(12);
  output f2_enq_rdy(Dynamic(clk_a)): Bits(1);
  output f2_vld(Dynamic(clk_b)): Bits(1);
  output f2_out_data(Dynamic(clk_b)): Bits(8);
  output f4_enq_rdy(Dynamic(clk_a)): Bits(1);
  output f4_vld(Dynamic(clk_b)): Bits(1);
  output f4_out_data(Dynamic(clk_b)): Int(8);
  output ft_enq_rdy(Dynamic(clk_a)): Bits(1);
  output ft_vld(Dynamic(clk_b)): Bits(1);
} {
  reg cnt(Dynamic(clk_a)): Int(8) = 0#8;
  seq clk_a {
    if cnt_en {
      cnt = cnt + 1#8;
    };
  }
  assign gray8 = GraySync(cnt, clk_b);

  mod hs = HandshakeSync(Pkt, clk_a, clk_b);
  assign {
    hs.enq.req = if hs_push { .Valid(Pkt.{ tag: hs_tag, data: hs_data }) } else { .Invalid };
    hs.deq.ready = hs_deq_rdy;
    hs_enq_rdy = hs.enq.ready;
    hs_vld = match hs.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
    hs_out_tag = match hs.deq.req { Valid(p) => p.tag, Invalid => 0#4 };
    hs_out_data = match hs.deq.req { Valid(p) => p.data, Invalid => 0#12 };
  }

  mod f2 = AsyncFifo(Bits(8), 2, clk_a, clk_b);
  assign {
    f2.enq.req = if f2_push { .Valid(f2_data) } else { .Invalid };
    f2.deq.ready = f2_deq_rdy;
    f2_enq_rdy = f2.enq.ready;
    f2_vld = match f2.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
    f2_out_data = match f2.deq.req { Valid(d) => d, Invalid => 0#8 };
  }

  mod f4 = AsyncFifo(Int(8), 4, clk_a, clk_b, stages: 3);
  assign {
    f4.enq.req = if f4_push { .Valid(f4_data) } else { .Invalid };
    f4.deq.ready = f4_deq_rdy;
    f4_enq_rdy = f4.enq.ready;
    f4_vld = match f4.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
    f4_out_data = match f4.deq.req { Valid(d) => d, Invalid => 0#8 };
  }

  mod ft = AsyncFifo(Bits(0), 4, clk_a, clk_b);
  assign {
    ft.enq.req = if ft_push { .Valid(0#0) } else { .Invalid };
    ft.deq.ready = ft_deq_rdy;
    ft_enq_rdy = ft.enq.ready;
    ft_vld = match ft.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
  }
}
"#;

    let tb = r#"
module tb;
  logic clk_a = 0, clk_a_rst = 1;
  logic clk_b = 0, clk_b_rst = 1;
  logic cnt_en = 0;
  logic hs_push = 0, hs_deq_rdy = 0;
  logic [3:0] hs_tag = 0;
  logic [11:0] hs_data = 0;
  logic f2_push = 0, f2_deq_rdy = 0;
  logic [7:0] f2_data = 0;
  logic f4_push = 0, f4_deq_rdy = 0;
  logic [7:0] f4_data = 0;
  logic ft_push = 0, ft_deq_rdy = 0;

  wire [7:0] gray8;
  wire hs_enq_rdy, hs_vld;
  wire [3:0] hs_out_tag;
  wire [11:0] hs_out_data;
  wire f2_enq_rdy, f2_vld;
  wire [7:0] f2_out_data;
  wire f4_enq_rdy, f4_vld;
  wire [7:0] f4_out_data;
  wire ft_enq_rdy, ft_vld;

  MultibitCdcTop dut(.*);

  task tick_a; begin #5; clk_a = 1; #5; clk_a = 0; #1; end endtask
  task tick_b; begin #5; clk_b = 1; #5; clk_b = 0; #1; end endtask

  integer i, prev_gray, hs_rx, f2_rx, f4_rx, tok_rx;
  integer hs_wait, f2_step, f4_step;

  initial begin
    #1;
    tick_a(); tick_b(); tick_a(); tick_b();
    clk_a_rst = 0; clk_b_rst = 0;
    #1;

    // 1. GraySync: increment counter across differing clock toggles, verify monotonic & final match.
    prev_gray = 0;
    cnt_en = 1;
    for (i = 0; i < 12; i = i + 1) begin
      tick_a();
      if ((i % 2) == 0) begin
        tick_b();
        if (gray8 < prev_gray) $display("FAIL gray non-monotonic: prev=%0d cur=%0d", prev_gray, gray8);
        prev_gray = gray8;
      end
    end
    cnt_en = 0;
    tick_a(); // flush `12` from cnt into GraySync's source launch register
    for (i = 0; i < 5; i = i + 1) begin
      tick_b();
      if (gray8 < prev_gray) $display("FAIL gray settle non-monotonic: prev=%0d cur=%0d", prev_gray, gray8);
      prev_gray = gray8;
    end
    if (gray8 !== 8'd12) $display("FAIL gray settle: got %0d", gray8);

    // 2. HandshakeSync: send 6 struct packets under deq backpressure & interleaved clocks.
    hs_rx = 0;
    for (i = 0; i < 6; i = i + 1) begin
      hs_push = 1;
      hs_tag = i[3:0];
      hs_data = 12'd100 + i[11:0];
      tick_a();
      hs_push = 0;
      if (hs_enq_rdy !== 1'b0) $display("FAIL hs_enq_rdy stayed high while in flight");
      hs_wait = 0;
      hs_deq_rdy = 0;
      while (!hs_vld && hs_wait < 20) begin
        tick_b();
        hs_wait = hs_wait + 1;
      end
      if (!hs_vld) $display("FAIL hs timeout waiting for req %0d", i);
      // Hold one extra clk_b with ready=0 before accepting.
      tick_b();
      if (hs_out_tag !== i[3:0] || hs_out_data !== (12'd100 + i[11:0]))
        $display("FAIL hs payload %0d: tag=%0d data=%0d", i, hs_out_tag, hs_out_data);
      hs_deq_rdy = 1;
      tick_b();
      hs_deq_rdy = 0;
      hs_rx = hs_rx + 1;
      hs_wait = 0;
      while (!hs_enq_rdy && hs_wait < 20) begin
        tick_a();
        hs_wait = hs_wait + 1;
      end
      if (!hs_enq_rdy) $display("FAIL hs timeout waiting for ack %0d", i);
    end
    if (hs_rx !== 6) $display("FAIL hs count %0d", hs_rx);

    // 3. AsyncFifo depth = 2: test full condition, reject-on-full, and 8 items across wrap-arounds.
    f2_deq_rdy = 0;
    f2_push = 1; f2_data = 8'd10; tick_a();
    f2_push = 1; f2_data = 8'd11; tick_a();
    f2_push = 1; f2_data = 8'd99; tick_a(); // must not see ready
    if (f2_enq_rdy !== 1'b0) $display("FAIL f2 not full at depth=2");
    f2_push = 0;
    for (i = 0; i < 4; i = i + 1) tick_b();
    f2_deq_rdy = 1;
    for (i = 0; i < 2; i = i + 1) begin
      if (!f2_vld || f2_out_data !== (8'd10 + i[7:0]))
        $display("FAIL f2 first batch %0d: vld=%b data=%0d", i, f2_vld, f2_out_data);
      tick_b();
    end
    if (f2_vld !== 1'b0) $display("FAIL f2 not empty after 2 pops");
    f2_deq_rdy = 0;
    for (i = 0; i < 4; i = i + 1) tick_a();
    f2_rx = 0;
    for (f2_step = 0; f2_step < 6; f2_step = f2_step + 1) begin
      hs_wait = 0;
      while (!f2_enq_rdy && hs_wait < 10) begin
        tick_a();
        hs_wait = hs_wait + 1;
      end
      if (!f2_enq_rdy) $display("FAIL f2 unexpected full timeout at step %0d", f2_step);
      f2_push = 1;
      f2_data = 8'd20 + f2_step[7:0];
      tick_a();
      f2_push = 0;
      tick_b(); tick_b(); tick_b();
      if (f2_vld) begin
        if (f2_out_data !== (8'd20 + f2_rx[7:0]))
          $display("FAIL f2 wrap item %0d got %0d", f2_rx, f2_out_data);
        f2_deq_rdy = 1; tick_b(); f2_deq_rdy = 0;
        f2_rx = f2_rx + 1;
      end
    end
    if (f2_rx !== 6) $display("FAIL f2 wrap count %0d", f2_rx);

    // 4. AsyncFifo depth = 4 (stages: 3): fill to 4, verify full, drain all, and mixed-rate stream.
    f4_deq_rdy = 0;
    for (i = 0; i < 4; i = i + 1) begin
      if (!f4_enq_rdy) $display("FAIL f4 premature full at %0d", i);
      f4_push = 1; f4_data = 8'hA0 + i[7:0]; tick_a();
    end
    f4_push = 0;
    if (f4_enq_rdy !== 1'b0) $display("FAIL f4 not full at depth=4");
    for (i = 0; i < 5; i = i + 1) tick_b();
    f4_deq_rdy = 1;
    for (i = 0; i < 4; i = i + 1) begin
      if (!f4_vld || f4_out_data !== (8'hA0 + i[7:0]))
        $display("FAIL f4 drain %0d: vld=%b data=%0h", i, f4_vld, f4_out_data);
      tick_b();
    end
    if (f4_vld !== 1'b0) $display("FAIL f4 not empty");
    f4_deq_rdy = 0;
    for (i = 0; i < 5; i = i + 1) tick_a();
    f4_rx = 0;
    f4_step = 0;
    for (i = 0; i < 40 && f4_rx < 8; i = i + 1) begin
      if (f4_step < 8 && f4_enq_rdy) begin
        f4_push = 1;
        f4_data = 8'h40 + f4_step[7:0];
        f4_step = f4_step + 1;
      end else begin
        f4_push = 0;
      end
      tick_a();
      f4_push = 0;
      f4_deq_rdy = ((i % 2) == 0);
      if (f4_vld && f4_deq_rdy) begin
        if (f4_out_data !== (8'h40 + f4_rx[7:0]))
          $display("FAIL f4 stream %0d got %0h", f4_rx, f4_out_data);
        f4_rx = f4_rx + 1;
      end
      tick_b();
    end
    f4_deq_rdy = 1;
    for (i = 0; i < 16; i = i + 1) begin
      if (f4_vld) begin
        if (f4_out_data !== (8'h40 + f4_rx[7:0]))
          $display("FAIL f4 tail %0d got %0h", f4_rx, f4_out_data);
        f4_rx = f4_rx + 1;
      end
      tick_b();
    end
    if (f4_step !== 8 || f4_rx !== 8) $display("FAIL f4 total tx=%0d rx=%0d", f4_step, f4_rx);

    // 5. AsyncFifo Bits(0) token FIFO: 3 pushes -> 3 pops.
    ft_deq_rdy = 0;
    ft_push = 1;
    tick_a(); tick_a(); tick_a();
    ft_push = 0;
    for (i = 0; i < 4; i = i + 1) tick_b();
    tok_rx = 0;
    ft_deq_rdy = 1;
    for (i = 0; i < 5; i = i + 1) begin
      if (ft_vld) tok_rx = tok_rx + 1;
      tick_b();
    end
    if (tok_rx !== 3 || ft_vld !== 1'b0) $display("FAIL token fifo: rx=%0d vld=%b", tok_rx, ft_vld);

    $display("PASS multibit cdc");
    $finish;
  end
endmodule
"#;
    diff_sim(src, "MultibitCdcTop", tb);
}

#[test]
fn sim_dual_clock_memory() {
    let src = r#"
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
module DualRamSimTop(wr_clk: Clock, rd_clk: Clock) {
  input we(Dynamic(wr_clk)): Bits(2);
  input wa(Dynamic(wr_clk)): Bits(4);
  input wd(Dynamic(wr_clk)): Bits(16);
  input ra(Dynamic(rd_clk)): Bits(4);
  output q_sync(Dynamic(rd_clk)): Bits(16);
  output q_comb(Dynamic(rd_clk)): Bits(16);
} {
  mod rs = DualRam(wr_clk, rd_clk, true);
  mod rc = DualRam(wr_clk, rd_clk, false);
  comb {
    rs.waddr[0] = wa;
    rs.wdata[0] = wd;
    rs.wmask[0] = we;
    rs.raddr[0] = ra;
    rc.waddr[0] = wa;
    rc.wdata[0] = wd;
    rc.wmask[0] = we;
    rc.raddr[0] = ra;
  }
  assign {
    q_sync = rs.rdata[0];
    q_comb = rc.rdata[0];
  }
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
        .expect("load_program failed");
    let checked = check_program(&prog);
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);
    let res = elaborate(&prog, &checked);
    let design = res.design.expect("elaborate failed");
    verify_design(&design).expect("verify_design failed");
    let sv = emit_sv(&design, &SvOptions::default());
    verilator_lint(&sv, "DualRamSimTop", false);

    let tb = r#"
module tb;
  logic wr_clk = 0, rd_clk = 0;
  logic [1:0] we = 0;
  logic [3:0] wa = 0, ra = 0;
  logic [15:0] wd = 0;
  wire [15:0] q_sync, q_comb;

  DualRamSimTop dut(.*);

  task tick_wr; begin #5; wr_clk = 1; #5; wr_clk = 0; #1; end endtask
  task tick_rd; begin #5; rd_clk = 1; #5; rd_clk = 0; #1; end endtask

  integer i;
  logic [15:0] exp;

  initial begin
    #1;
    // Write 16 distinct entries on wr_clk with byte-mask tests on slot 3.
    for (i = 0; i < 16; i = i + 1) begin
      we = 2'b11;
      wa = i[3:0];
      wd = 16'h1000 + (i[15:0] * 16'h0103);
      tick_wr();
    end
    // Partial low-byte then high-byte write on slot 3.
    we = 2'b01; wa = 4'd3; wd = 16'hAA55; tick_wr();
    we = 2'b10; wa = 4'd3; wd = 16'hBE00; tick_wr();
    we = 2'b00;

    // Verify async-read immediately upon changing `ra`, and sync-read after one `posedge rd_clk`.
    for (i = 0; i < 16; i = i + 1) begin
      exp = (i == 3) ? 16'hBE55 : (16'h1000 + (i[15:0] * 16'h0103));
      ra = i[3:0];
      #1;
      if (q_comb !== exp) $display("FAIL q_comb addr=%0d got=%0h exp=%0h", i, q_comb, exp);
      tick_rd();
      if (q_sync !== exp) $display("FAIL q_sync addr=%0d got=%0h exp=%0h", i, q_sync, exp);
    end
    $display("PASS dual clock memory");
    $finish;
  end
endmodule
"#;
    run_iverilog_tb(&sv, tb);
}
