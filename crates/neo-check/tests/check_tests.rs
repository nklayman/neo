use std::path::{Path, PathBuf};

use neo_check::{CheckOptions, CheckedProgram, check_program, check_program_with_options};
use neo_diag::{DiagnosticFormatter, Severity};
use neo_workspace::{MemorySourceProvider, PhysicalSourceProvider, Workspace};

fn check_single(src: &str) -> CheckedProgram {
    check_single_with_opts(src, &CheckOptions::default())
}

fn check_single_with_opts(src: &str, opts: &CheckOptions) -> CheckedProgram {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program failed");
    check_program_with_options(&prog, opts)
}

fn check_multi(files: &[(&str, &str)], entry: &str) -> CheckedProgram {
    let mut provider = MemorySourceProvider::new();
    for (path, text) in files {
        provider = provider.with_file(path, *text);
    }
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(Path::new(entry), Path::new("/proj/src"), &provider)
        .expect("load_program failed");
    check_program(&prog)
}

fn error_codes(checked: &CheckedProgram) -> Vec<&'static str> {
    checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| d.code)
        .collect()
}

fn warning_codes(checked: &CheckedProgram) -> Vec<&'static str> {
    checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .map(|d| d.code)
        .collect()
}

// =============================================================================
// 1. All 17 `.neo` files in `/workspaces/neo-rust/examples/simple/`
// =============================================================================

#[test]
fn all_17_simple_examples_check_with_zero_errors() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let examples_dir = manifest_dir
        .ancestors()
        .nth(2)
        .expect("repo root")
        .join("examples/simple");

    let mut neo_files = Vec::new();
    collect_neo_files(&examples_dir, &mut neo_files);
    neo_files.sort();
    assert_eq!(
        neo_files.len(),
        17,
        "Expected 17 .neo files in {}, found {}: {:?}",
        examples_dir.display(),
        neo_files.len(),
        neo_files
    );

    let provider = PhysicalSourceProvider;
    for file_path in &neo_files {
        let mut ws = Workspace::new();
        let (_cfg, prog) = ws
            .load_project(file_path, &provider, None)
            .unwrap_or_else(|e| panic!("Failed to load {}: {e}", file_path.display()));
        let checked = check_program(&prog);
        let errors: Vec<_> = checked
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        if !errors.is_empty() {
            let fmt = DiagnosticFormatter::new(false);
            let rendered = fmt.format_all(
                &errors.into_iter().cloned().collect::<Vec<_>>(),
                ws.source_db(),
            );
            panic!(
                "Example {} failed with error diagnostics:\n{rendered}",
                file_path.display()
            );
        }
    }
}

fn collect_neo_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_neo_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("neo") {
            out.push(path);
        }
    }
}

// =============================================================================
// 2. Z3 `where` invariants pass / fail & solver scope cleanup
// =============================================================================

#[test]
fn where_invariant_pass_and_fail() {
    let ok = check_single(
        r#"
module AddWidths(a: UInt, b: UInt, total: UInt)
  where total == a + b {
  input x: Bits(a);
  input y: Bits(b);
  output z: Bits(total);
} {
  assign z = x ## y;
}

@top
module Top() {} {
  mod ok = AddWidths(4, 8, 12);
  assign ok.x = 0#4;
  assign ok.y = 0#8;
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    let fail = check_single(
        r#"
module AddWidths(a: UInt, b: UInt, total: UInt)
  where total == a + b {
  input x: Bits(a);
  input y: Bits(b);
  output z: Bits(total);
} {
  assign z = x ## y;
}

@top
module Top() {} {
  mod bad = AddWidths(4, 8, 10);
}
"#,
    );
    assert!(
        error_codes(&fail).contains(&"argument_invariant_error"),
        "{:?}",
        fail.diagnostics
    );
}

#[test]
fn where_assumptions_do_not_leak_between_declarations() {
    let checked = check_single(
        r#"
module First(n: UInt) where n >= 16 {
  input a: Bits(n);
  output b: Bits(16);
} {
  assign b = a{15:0};
}

module Second(n: UInt) {
  input a: Bits(n);
  output b: Bits(16);
} {
  assign b = a{15:0};
}
"#,
    );
    assert!(
        error_codes(&checked).contains(&"select_out_of_bounds"),
        "Assumptions from First leaked into Second: {:?}",
        checked.diagnostics
    );
}

// =============================================================================
// 3. Array bounds & `.select` pass / fail
// =============================================================================

#[test]
fn array_bounds_pass_and_fail() {
    let ok = check_single(
        r#"
module ArrOk(len: UInt) where len >= 4 {
  input x: Int(8);
  output y: Int(8);
} {
  logic a: Array(Int(8), len);
  assign a[0] = x;
  for i in 1..3 { assign a[i] = x; }
  assign a[3] = x;
  for i in 4..len { assign a[i] = x; }
  assign y = a[len - 1];
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    let fail = check_single(
        r#"
module ArrFail(len: UInt) {
  output y: Int(8);
} {
  logic a: Array(Int(8), 4);
  assign y = a[4];
}
"#,
    );
    assert!(
        error_codes(&fail).contains(&"index_out_of_bounds"),
        "{:?}",
        fail.diagnostics
    );

    // Array.select with len == 1 requires 0-bit index, len == 8 requires 3-bit index
    let select_ok = check_single(
        r#"
module Sel(t: Timing) {
  input arr1(t): Array(Bits(8), 1);
  input idx0(t): Bits(0);
  input arr8(t): Array(Bits(8), 8);
  input idx3(t): Bits(3);
  output o1(t): Bits(8);
  output o8(t): Bits(8);
} {
  assign o1 = arr1.select(idx0);
  assign o8 = arr8.select(idx3);
}
"#,
    );
    assert!(
        error_codes(&select_ok).is_empty(),
        "{:?}",
        select_ok.diagnostics
    );

    let select_bad = check_single(
        r#"
module SelBad(t: Timing) {
  input arr8(t): Array(Bits(8), 8);
  input idx4(t): Bits(4);
  output o8(t): Bits(8);
} {
  assign o8 = arr8.select(idx4);
}
"#,
    );
    assert!(
        error_codes(&select_bad).contains(&"type_mismatch"),
        "{:?}",
        select_bad.diagnostics
    );
}

// =============================================================================
// 4. `seq` +1 cycle timing, clocks, and `comb` vs `seq` missing `else`
// =============================================================================

#[test]
fn seq_timing_plus_one_pass_and_fail_and_clock_validation() {
    let ok = check_single(
        r#"
module SeqOk(t: Timing, clk: Clock) {
  input en(t);
  input d(t): Int(16);
  input d_c(Dynamic(clk)): Int(16);
  output reg q(t + 1): Int(16);
  output reg q_c(Dynamic(clk)): Int(16);
} {
  seq t.clock {
    logic tmp(t): Int(16) = d + 1#16;
    if en {
      q = tmp;
    }
  }
  seq clk {
    q_c = d_c + 1#16;
  }
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    // Assigning `t` signal into `t` output inside `seq` fails (seq produces `t + 1`)
    let bad_timing = check_single(
        r#"
module SeqBadTiming(t: Timing) {
  input d(t): Int(16);
  output reg q(t): Int(16);
} {
  seq t.clock {
    q = d;
  }
}
"#,
    );
    assert!(
        error_codes(&bad_timing).contains(&"timing_mismatch"),
        "{:?}",
        bad_timing.diagnostics
    );

    // Non-Clock passed to `seq` fails
    let bad_clk = check_single(
        r#"
module SeqBadClk(t: Timing) {
  input not_clk(t): Bits(1);
  input d(t): Int(8);
  output reg q(t + 1): Int(8);
} {
  seq not_clk {
    q = d;
  }
}
"#,
    );
    assert!(
        error_codes(&bad_clk).contains(&"invalid_clock"),
        "{:?}",
        bad_clk.diagnostics
    );

    // Dynamic into SingleCycle is forbidden (Q6)
    let dyn_into_sc = check_single(
        r#"
module DynFail(t: Timing) {
  input d(Dynamic(t.clock)): Int(8);
  output o(t): Int(8);
} {
  assign o = d;
}
"#,
    );
    assert!(
        error_codes(&dyn_into_sc).contains(&"timing_mismatch"),
        "{:?}",
        dyn_into_sc.diagnostics
    );
}

#[test]
fn comb_missing_else_errors_while_seq_missing_else_succeeds() {
    let comb_missing = check_single(
        r#"
module CombLatch(t: Timing) {
  input sel(t);
  input a(t): Int(8);
  output out(t): Int(8);
} {
  comb {
    if sel {
      out = a;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&comb_missing).contains(&"inconsistent_conditional_assignments"),
        "{:?}",
        comb_missing.diagnostics
    );

    let seq_hold = check_single(
        r#"
module SeqHold(t: Timing) {
  input sel(t);
  input a(t): Int(8);
  output reg out(t + 1): Int(8);
} {
  seq t.clock {
    if sel {
      out = a;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&seq_hold).is_empty(),
        "{:?}",
        seq_hold.diagnostics
    );
}

// =============================================================================
// 5. `match` exhaustiveness, unknown variant, duplicate arm, payload checks
// =============================================================================

#[test]
fn match_exhaustiveness_and_variant_errors() {
    let non_exhaustive = check_single(
        r#"
union U {
  A,
  B(Int(8)),
  C(Bits(4)),
}
module M(t: Timing) {
  input x(t): U;
  output out(t): Int(8);
} {
  comb {
    out = match x {
      A => 0#8,
      B(v) => v,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&non_exhaustive).contains(&"non_exhaustive_match"),
        "{:?}",
        non_exhaustive.diagnostics
    );

    let wildcard_ok = check_single(
        r#"
union U {
  A,
  B(Int(8)),
  C(Bits(4)),
}
module M(t: Timing) {
  input x(t): U;
  output out(t): Int(8);
} {
  comb {
    out = match x {
      B(v) => v,
      _ => 0#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&wildcard_ok).is_empty(),
        "{:?}",
        wildcard_ok.diagnostics
    );

    let unknown_var = check_single(
        r#"
union U {
  A,
  B(Int(8)),
}
module M(t: Timing) {
  input x(t): U;
  output out(t): Int(8);
} {
  comb {
    out = match x {
      A => 0#8,
      B(v) => v,
      Z => 1#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&unknown_var).contains(&"unknown_variant"),
        "{:?}",
        unknown_var.diagnostics
    );

    let empty_u = check_single("union Empty {}");
    assert!(
        error_codes(&empty_u).contains(&"empty_union"),
        "{:?}",
        empty_u.diagnostics
    );
}

// =============================================================================
// 6. Option, Decoupled, Tuple, Ternary, Clock, castTo, sextend, slt, width, etc.
// =============================================================================

#[test]
fn builtins_option_decoupled_tuple_ternary_methods_and_width() {
    let checked = check_single(
        r#"
struct Pair {
  lo: Bits(4),
  hi: Bits(4),
}

module Builtins(t: Timing, clk: Clock) {
  input sel(t);
  input x(t): Int(8);
  input y(t): Int(8);
  input opt(t): Option(Int(8));
  provides bus: Decoupled(Int(8), t.clock);
  output out_ext(t): Int(16);
  output out_zext(t): Int(16);
  output out_cmp(t);
  output out_tern(t): Int(8);
  output out_cast(t): Pair;
  output out_tup(t): Tuple(Int(8), Bits(1));
  output out_opt(t): Int(8);
  output out_bits(t): Bits(Pair.width);
} {
  let w = Option(Int(8)).width;
  logic opt_bits: Bits(w) = Option(Int(8)).Valid(5#8).castTo(Bits(w));
  logic inv_opt: Option(Int(8)) = Option(Int(8)).Invalid;
  logic inv_opt2: Option(Int(8)) = .Invalid();
  logic from_nat: Bits(8) = (10).toBits(8);
  logic from_bool: Bits(1) = true.toBits();
  logic bs: Bits(4) = "0101";
  logic rep: Bits(8) = bs.repeat(2);
  let dup = (n) => n + n;
  logic doubled: Bits(dup(4)) = rep;

  assign {
    out_ext = x.sextend(16);
    out_zext = x.zextend(16);
    out_cmp = x.slt(y) && (x.slte(y) || x.sgt(y)) && x.sgte(y);
    out_tern = sel ? x : y;
    out_cast = x.castTo(Pair);
    out_tup = (x, sel);
    out_bits = x.castTo(Bits(Pair.width));
    bus.req = opt;
  }

  comb {
    out_opt = match opt {
      Valid(v) => v,
      Invalid => 0#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&checked).is_empty(),
        "Unexpected errors: {:?}",
        checked.diagnostics
    );

    // `castTo` with mismatched bit width must error
    let bad_cast = check_single(
        r#"
module BadCast(t: Timing) {
  input x(t): Int(8);
  output y(t): Bits(16);
} {
  assign y = x.castTo(Bits(16));
}
"#,
    );
    assert!(
        error_codes(&bad_cast).contains(&"type_mismatch"),
        "{:?}",
        bad_cast.diagnostics
    );

    // Logical `&&` requires width-1 operands on BOTH sides
    let bad_and = check_single(
        r#"
module BadAnd(t: Timing) {
  input a(t): Bits(1);
  input b(t): Bits(4);
  output out(t);
} {
  assign out = a && b;
}
"#,
    );
    assert!(
        error_codes(&bad_and).contains(&"type_mismatch"),
        "{:?}",
        bad_and.diagnostics
    );

    // Definite and symbolic truncated constants are BOTH errors.
    let trunc = check_single(
        r#"
module Trunc() {
  output out: Int(4);
} {
  assign out = 255#4;
}
"#,
    );
    assert!(
        error_codes(&trunc).contains(&"truncated_constant"),
        "{:?}",
        trunc.diagnostics
    );

    let sym_trunc = check_single(
        r#"
module SymTrunc(w: UInt) {
  output out: Int(w);
} {
  assign out = 255#w;
}
"#,
    );
    assert!(
        error_codes(&sym_trunc).contains(&"possible_truncated_constant"),
        "{:?}",
        sym_trunc.diagnostics
    );

    let sym_trunc_ok = check_single(
        r#"
module SymTruncOk(w: UInt) where w >= 8 {
  output out: Int(w);
} {
  assign out = 255#w;
}
"#,
    );
    assert!(
        error_codes(&sym_trunc_ok).is_empty(),
        "{:?}",
        sym_trunc_ok.diagnostics
    );

    // `toInt` / `toBits` of a symbolic value must be proven to fit for every parameter value.
    let conversion = |sig: &str, value: &str, method: &str, ty: &str, width: &str| {
        check_single(&format!(
            "module M{sig} {{\n  output out: {ty}({width});\n}} {{\n  assign out = {value}.{method}({width});\n}}\n"
        ))
    };
    for (method, ty) in [("toInt", "Int"), ("toBits", "Bits")] {
        for (sig, value, width) in [
            ("(n: UInt, w: UInt) where w >= 1", "n", "w"),
            ("(n: UInt) where n >= 1", "n", "clog2(n)"),
            ("(n: UInt)", "n", "8"),
        ] {
            let res = conversion(sig, value, method, ty, width);
            assert_eq!(
                error_codes(&res),
                vec!["possible_truncated_constant"],
                "{value}.{method}({width}): {:?}",
                res.diagnostics
            );
        }
        for (sig, value, width) in [
            ("(n: UInt)", "n", "clog2(n + 1)"),
            ("(n: UInt) where n >= 1", "(n - 1)", "clog2(n)"),
            ("(n: UInt)", "n", "n"),
            ("(w: UInt) where w >= 1", "1", "w"),
        ] {
            let res = conversion(sig, value, method, ty, width);
            assert!(
                error_codes(&res).is_empty(),
                "{value}.{method}({width}): {:?}",
                res.diagnostics
            );
        }
    }
    for (bound, fits) in [(255, true), (256, false)] {
        let res = check_single(&format!(
            "module M(n: UInt) where n <= {bound} {{\n  output out: Int(8);\n}} {{\n  assign out = n.toInt(8);\n}}\n"
        ));
        assert_eq!(error_codes(&res).is_empty(), fits, "{:?}", res.diagnostics);
    }

    // Hardware division / modulo by constant zero is rejected; non-zero and runtime divisors pass.
    let hw_div_zero = check_single(
        r#"
module HwDivZero(t: Timing) {
  input x(t): Int(8);
  output q(t): Int(8);
  output r(t): Int(8);
} {
  assign q = x / 0#8;
  assign r = x % 0#8;
}
"#,
    );
    assert_eq!(
        error_codes(&hw_div_zero)
            .iter()
            .filter(|&&c| c == "division_by_zero")
            .count(),
        2,
        "{:?}",
        hw_div_zero.diagnostics
    );

    let hw_div_ok = check_single(
        r#"
module HwDivOk(t: Timing) {
  input x(t): Int(8);
  input y(t): Int(8);
  output q(t): Int(8);
  output r(t): Int(8);
} {
  assign q = x / 2#8;
  assign r = x % y;
}
"#,
    );
    assert!(
        error_codes(&hw_div_ok).is_empty(),
        "{:?}",
        hw_div_ok.diagnostics
    );
}

// =============================================================================
// 7. `connect` passthrough vs same-direction error
// =============================================================================

#[test]
fn connect_passthrough_ok_and_same_direction_error() {
    let ok = check_single(
        r#"
interface Bus(t: Timing) {
  input req(t): Bits(8);
  output resp(t): Bits(8);
}

module Leaf(t: Timing) {
  provides b: Bus(t);
} {
  assign b.resp = b.req;
}

module Wrapper(t: Timing) {
  provides b: Bus(t);
} {
  mod leaf = Leaf(t);
  connect(leaf.b, b);
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    // Two providers connected together -> `connect_same_direction`
    let bad_same_dir = check_single(
        r#"
interface Bus(t: Timing) {
  input req(t): Bits(8);
  output resp(t): Bits(8);
}

module Leaf(t: Timing) {
  provides b: Bus(t);
} {
  assign b.resp = b.req;
}

module Top(t: Timing) {} {
  mod l1 = Leaf(t);
  mod l2 = Leaf(t);
  connect(l1.b, l2.b);
}
"#,
    );
    assert!(
        error_codes(&bad_same_dir).contains(&"connect_same_direction"),
        "{:?}",
        bad_same_dir.diagnostics
    );

    // Self-connection `connect(a, a)` -> `connect_same_direction`
    let bad_self = check_single(
        r#"
interface Bus(t: Timing) {
  input req(t): Bits(8);
  output resp(t): Bits(8);
}
module M(t: Timing) {
  provides a: Bus(t);
} {
  connect(a, a);
}
"#,
    );
    assert!(
        error_codes(&bad_self).contains(&"connect_same_direction"),
        "{:?}",
        bad_self.diagnostics
    );
}

// =============================================================================
// 8. Imports: `private_import`, `unknown_import`, no cascading `unknown_identifier`
// =============================================================================

#[test]
fn private_and_unknown_imports_report_clean_diagnostics_without_cascades() {
    let checked = check_multi(
        &[
            (
                "/proj/src/lib.neo",
                "pub enum PubE { A = 0 }\nenum PrivE { X = 0 }\n",
            ),
            (
                "/proj/src/main.neo",
                r#"
import lib::PrivE;
import lib::Missing;

module Top() {
  input a: PrivE;
  input b: Missing;
} {}
"#,
            ),
        ],
        "/proj/src/main.neo",
    );
    let codes = error_codes(&checked);
    assert!(codes.contains(&"private_import"), "{:?}", checked.diagnostics);
    assert!(codes.contains(&"unknown_import"), "{:?}", checked.diagnostics);
    assert!(
        !codes.contains(&"unknown_identifier"),
        "Failed imports should bind Invalid placeholders to suppress unknown_identifier: {:?}",
        checked.diagnostics
    );
}

// =============================================================================
// 9. Multi-assignment, unassignable target, undriven_output error, recursive getter
// =============================================================================

#[test]
fn multi_assignment_and_undriven_output_error() {
    let multi = check_single(
        r#"
struct S {
  a: Int(8),
  b: Int(8),
}
module M(t: Timing) {
  input x(t): Int(8);
  output s(t): S;
  output arr(t): Array(Int(8), 4);
} {
  assign s.a = x;
  assign s.a = x;
  assign arr[1] = x;
  assign arr[1] = x;
}
"#,
    );
    let multi_count = error_codes(&multi)
        .iter()
        .filter(|&&c| c == "multi_assignment")
        .count();
    assert_eq!(multi_count, 2, "{:?}", multi.diagnostics);

    // An undriven output is a hard error.
    let undriven = check_single(
        r#"
module Undriven(t: Timing) {
  output out(t): Int(8);
} {}
"#,
    );
    assert!(
        error_codes(&undriven).contains(&"undriven_output"),
        "{:?}",
        undriven.diagnostics
    );

    // Recursive getter cycle detection
    let rec = check_single(
        r#"
struct Bad {
  a: Int(8),
  get x: Int(8) => this.y,
  get y: Int(8) => this.x,
}
"#,
    );
    assert!(
        error_codes(&rec).contains(&"recursive_getter"),
        "{:?}",
        rec.diagnostics
    );
}

// =============================================================================
// 10. Z3 `solver_unknown` handling (fail closed on resource limit)
// =============================================================================

#[test]
fn solver_unknown_emits_error_on_tiny_rlimit() {
    // Non-linear Fermat-style invariant with rlimit=1 triggers Z3 Unknown.
    let src = r#"
module Hard(a: UInt, b: UInt, c: UInt)
  where a >= 1, b >= 1, c >= 1, a * a * a + b * b * b != c * c * c {
  output out: Bits(1);
} {
  assign out = 0;
}

module Caller(x: UInt, y: UInt, z: UInt) where x >= 1, y >= 1, z >= 1 {} {
  mod h = Hard(x, y, z);
}
"#;
    let opts = CheckOptions {
        z3_timeout_ms: 2000,
        z3_rlimit: Some(1),
        ..CheckOptions::default()
    };
    let checked = check_single_with_opts(src, &opts);
    assert!(
        error_codes(&checked).contains(&"solver_unknown"),
        "Expected solver_unknown with rlimit=1, got {:?}",
        checked.diagnostics
    );
}

// =============================================================================
// 11. Symbol table & reference links (LSP documentSymbol / definition)
// =============================================================================

#[test]
fn symbol_table_and_references_are_populated() {
    let checked = check_single(
        r#"
pub struct Vec2 {
  x: Int(16),
  y: Int(16),
}

@top
module Top(t: Timing) {
  input v(t): Vec2;
  output out(t): Int(16);
} {
  assign out = v.x + v.y;
}
"#,
    );
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);
    assert_eq!(checked.file_symbols.len(), 1);
    let table = checked.file_symbols.values().next().unwrap();
    assert!(table.declarations.contains_key("Vec2"));
    assert!(table.exports.contains_key("Vec2"));
    assert!(table.declarations.contains_key("Top"));
    assert!(!table.exports.contains_key("Top"));
    // Should have references for `Vec2`, `t`, `out`, `v`, `x`, `y`, etc.
    assert!(
        checked.references.len() >= 5,
        "Expected symbol references to be recorded, got {:?}",
        checked.references
    );
}

// =============================================================================
// 12. Symbolic bit widths, unassignable targets, nested blocks, struct literals
// =============================================================================

#[test]
fn bit_widths_and_edge_case_diagnostics() {
    // Verify symbolic & concrete `.width` across all composite types (Q12 included)
    let widths = check_single(
        r#"
enum SingleZero { Z = 0 }
enum ThreeVals { A = 0, B = 1, C = 2 }
union SingleVariant { Only(Bits(5)) }
union TagOnly { X, Y, Z }
union Mixed(w: UInt) { A, B(Bits(w)), C(Int(8)) }
struct Rec { a: Bits(3), b: Int(5) }

module WidthCheck(w: UInt) where w == 12 {
  output e1: Bits(SingleZero.width);
  output e2: Bits(ThreeVals.width);
  output u1: Bits(SingleVariant.width);
  output u2: Bits(TagOnly.width);
  output u3: Bits(Mixed(w).width);
  output opt: Bits(Option(Rec).width);
  output tup: Bits(Tuple(Bits(3), Int(5)).width);
  output arr: Bits(Array(Rec, 2).width);
} {
  assign {
    e1 = 0#1;
    e2 = 0#2;
    u1 = 0#5;
    u2 = 0#2;
    u3 = 0#14;
    opt = 0#9;
    tup = 0#8;
    arr = 0#16;
  }
}
"#,
    );
    assert!(error_codes(&widths).is_empty(), "{:?}", widths.diagnostics);

    // Unassignable target (input port) and nested logic block
    let bad = check_single(
        r#"
module Bad(t: Timing) {
  input inp(t): Int(8);
  output out(t): Int(8);
} {
  assign inp = 0#8;
  comb {
    comb {
      out = inp;
    }
  }
}
"#,
    );
    let codes = error_codes(&bad);
    assert!(codes.contains(&"unassignable_target"), "{:?}", bad.diagnostics);
    assert!(codes.contains(&"nested_logic_block"), "{:?}", bad.diagnostics);

    // Leading-dot struct literal + missing/unknown fields
    let slit_ok = check_single(
        r#"
struct S { a: Int(8), b: Bits(1) }
module M(t: Timing) {
  input a(t): Int(8);
  output out(t): S;
} {
  assign out = .{ a, b: 1 };
}
"#,
    );
    assert!(error_codes(&slit_ok).is_empty(), "{:?}", slit_ok.diagnostics);

    let slit_bad = check_single(
        r#"
struct S { a: Int(8), b: Bits(1) }
module M(t: Timing) {
  output out(t): S;
} {
  assign out = S.{ a: 1#8, nope: 0 };
}
"#,
    );
    let scodes = error_codes(&slit_bad);
    assert!(scodes.contains(&"unknown_field"), "{:?}", slit_bad.diagnostics);
    assert!(
        scodes.contains(&"missing_struct_fields"),
        "{:?}",
        slit_bad.diagnostics
    );
}

// =============================================================================
// 13. Q1 (`UInt` >= 0 + `where`, checked arithmetic, consumer bounds) & Q3 (2-state)
// =============================================================================

#[test]
fn uint_allows_zero_where_rejects_zero_and_legacy_int_types_are_unknown() {
    // `UInt` allows 0, zero-based array indexing with `where x < n`, `0#0`, `Bits(0)`, `Array(T, 0)`
    let ok = check_single(
        r#"
module ZeroOk(i: UInt) where i == 0 {
  output empty: Bits(i);
  output arr0: Array(Int(8), i);
} {
  assign empty = 0#0;
  assign arr0 = arr0;
}

module Indexed(n: UInt, x: UInt) where x < n {
  input arr: Array(Int(8), n);
  output out: Int(8);
} {
  assign out = arr[x];
}

module PosTarget(p: UInt) where p >= 1 {
  output out: Bits(p);
} {
  assign out = 0#p;
}

@top
module Top() {} {
  mod z = ZeroOk(0);
  mod idx0 = Indexed(4, 0);
  for j in 0..4 { assign idx0.arr[j] = 0#8; }
  mod p1 = PosTarget(1);
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    // `where p >= 1` rejects 0 at call sites
    let pos_zero = check_single(
        r#"
module PosTarget(p: UInt) where p >= 1 {
  output out: Bits(p);
} {
  assign out = 0#p;
}

@top
module Top() {} {
  mod bad = PosTarget(0);
}
"#,
    );
    assert!(
        error_codes(&pos_zero).contains(&"argument_invariant_error"),
        "{:?}",
        pos_zero.diagnostics
    );

    // Passing unconstrained `UInt` to `where p >= 1` is rejected
    let uint_to_pos = check_single(
        r#"
module PosTarget(p: UInt) where p >= 1 {
  output out: Bits(p);
} {
  assign out = 0#p;
}

module Caller(u: UInt) {} {
  mod bad = PosTarget(u);
}
"#,
    );
    assert!(
        error_codes(&uint_to_pos).contains(&"argument_invariant_error"),
        "{:?}",
        uint_to_pos.diagnostics
    );

    // `Nat` and `Pos` are no longer valid parameter types
    for legacy in ["Nat", "Pos"] {
        let rejected = check_single(&format!(
            "module Legacy(w: {legacy}) {{\n  output out: Bits(w);\n}} {{\n  assign out = 0#w;\n}}\n"
        ));
        assert!(
            error_codes(&rejected).contains(&"unknown_parameter_type"),
            "{legacy}: {:?}",
            rejected.diagnostics
        );
    }
}

#[test]
fn uint_checked_subtraction_underflow_and_div_mod_by_zero() {
    // Unconstrained `UInt` subtraction `n - 1` fails with `uint_underflow`
    let underflow = check_single(
        r#"
module Foo(n: UInt) {
  output dummy: Bits(1);
} {
  logic a: Array(Int(8), n);
  for i in 0..n - 1 { assign a[i] = 0#8; }
  assign a[n - 1] = 0#8;
  assign dummy = 0;
}
"#,
    );
    assert!(
        error_codes(&underflow).contains(&"uint_underflow"),
        "{:?}",
        underflow.diagnostics
    );

    // `n: UInt` with `where n >= 1` allows `n - 1`
    let pos_sub_ok = check_single(
        r#"
module FooWhere(n: UInt) where n >= 1 {
  output dummy: Bits(1);
} {
  logic a: Array(Int(8), n);
  for i in 0..n - 1 { assign a[i] = 0#8; }
  assign a[n - 1] = 0#8;
  assign dummy = 0;
}
"#,
    );
    assert!(
        error_codes(&pos_sub_ok).is_empty(),
        "{:?}",
        pos_sub_ok.diagnostics
    );

    // Division and modulo by unconstrained `UInt` fail with `division_by_zero`
    let div_zero = check_single(
        r#"
module DivBad(a: UInt, b: UInt) {
  output x: Bits(a / b);
  output y: Bits(a % b);
} {
  assign x = 0#(a / b);
  assign y = 0#(a % b);
}
"#,
    );
    let div_zero_count = error_codes(&div_zero)
        .iter()
        .filter(|&&c| c == "division_by_zero")
        .count();
    assert!(div_zero_count >= 2, "{:?}", div_zero.diagnostics);

    // Division and modulo by `b >= 1` succeed
    let div_pos_ok = check_single(
        r#"
module DivOk(a: UInt, b: UInt) where b >= 1 {
  output x: Bits(a / b);
  output y: Bits(a % b);
} {
  assign x = 0#(a / b);
  assign y = 0#(a % b);
}
"#,
    );
    assert!(
        error_codes(&div_pos_ok).is_empty(),
        "{:?}",
        div_pos_ok.diagnostics
    );
}

#[test]
fn clog2_repeat_and_array_select_consumer_bounds() {
    // `clog2(0)` and `clog2(unconstrained UInt)` are rejected; `clog2` with `where n >= 1` succeeds
    let clog2_zero = check_single(
        r#"
module ClogZero() {
  output x: Bits(clog2(0));
} {
  assign x = 0#0;
}
"#,
    );
    assert!(
        error_codes(&clog2_zero).contains(&"invalid_argument"),
        "{:?}",
        clog2_zero.diagnostics
    );

    let clog2_uint = check_single(
        r#"
module ClogUInt(n: UInt) {
  output x: Bits(clog2(n));
} {
  assign x = 0#0;
}
"#,
    );
    assert!(
        error_codes(&clog2_uint).contains(&"invalid_argument"),
        "{:?}",
        clog2_uint.diagnostics
    );

    let clog2_pos_ok = check_single(
        r#"
module ClogPos(n: UInt) where n >= 1 {
  output x: Bits(clog2(n));
} {
  assign x = 0#(clog2(n));
}
"#,
    );
    assert!(
        error_codes(&clog2_pos_ok).is_empty(),
        "{:?}",
        clog2_pos_ok.diagnostics
    );

    // `.repeat(n)` requires `n >= 1` and receiver width `>= 1`
    let repeat_zero_width = check_single(
        r#"
module RepZeroWidth() {
  input x: Bits(0);
  output y: Bits(0);
} {
  assign y = x.repeat(2);
}
"#,
    );
    assert!(
        error_codes(&repeat_zero_width).contains(&"argument_invariant_error"),
        "{:?}",
        repeat_zero_width.diagnostics
    );

    let repeat_zero_count = check_single(
        r#"
module RepZeroCount() {
  input x: Bits(4);
  output y: Bits(0);
} {
  assign y = x.repeat(0);
}
"#,
    );
    assert!(
        error_codes(&repeat_zero_count).contains(&"argument_invariant_error"),
        "{:?}",
        repeat_zero_count.diagnostics
    );

    // `Array.select` requires `n >= 1`, even though `Array(T, 0)` is a valid type
    let select_empty = check_single(
        r#"
module SelEmpty() {
  input arr: Array(Bits(8), 0);
  input idx: Bits(0);
  output out: Bits(8);
} {
  assign out = arr.select(idx);
}
"#,
    );
    assert!(
        error_codes(&select_empty).contains(&"argument_invariant_error"),
        "{:?}",
        select_empty.diagnostics
    );
}

#[test]
fn strict_two_state_bit_strings_reject_x_and_z() {
    let ok = check_single(
        r#"
module TwoState() {
  output a: Bits(4);
  output b: Bits(0);
} {
  assign a = "0101";
  assign b = "";
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    for bad_lit in ["\"01xz\"", "\"1x0\"", "\"0z1\"", "\"012\""] {
        let src = format!(
            "module BadBS() {{ output a: Bits(4); }} {{ assign a = {bad_lit}; }}"
        );
        let checked = check_single(&src);
        assert!(
            error_codes(&checked).contains(&"invalid_bit_string"),
            "Expected invalid_bit_string for {bad_lit}, got {:?}",
            checked.diagnostics
        );
    }
}

// =============================================================================
// 14. Track 9: Clock-Domain Crossing (CDC) Verification
// =============================================================================

#[test]
fn cdc_same_domain_and_constants_pass() {
    let ok = check_single(
        r#"
module Pipe(t: Timing) {
  input d(t): Int(8);
  output q(t): Int(8);
} {
  assign q = d + 1#8;
}

@top
module CdcOk(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input in_a(Dynamic(clk_a)): Int(8);
  input in_b(Dynamic(clk_b)): Int(8);
  output reg out_a(Dynamic(clk_a)): Int(8);
  output reg out_b(Dynamic(clk_b)): Int(8);
  output out_def(Dynamic(clk)): Int(8);
} {
  let ta = Timing(clk_a);
  let td = Timing(clk);

  logic a0(ta): Int(8) = 5#8;
  reg a1(ta + 1): Int(8);
  logic d0(td): Int(8) = 7#8;
  reg d1(td + 1): Int(8);

  mod p = Pipe(ta);
  assign p.d = a0;

  seq clk_a {
    a1 = p.q + 1#8;
    out_a = in_a + 2#8;
  }

  seq clk_b {
    out_b = in_b + 3#8;
  }

  seq clk {
    d1 = d0;
  }

  assign out_def = Reg(d0) + 9#8 + d1;
}
"#,
    );
    assert!(
        error_codes(&ok).is_empty(),
        "Expected zero errors for valid multi-clock design, got {:?}",
        ok.diagnostics
    );
}

#[test]
fn cdc_cross_domain_reads_combines_writes_and_reg_emit_errors() {
    // 1. Combining signals from clk_a and clk_b -> `clock_domain_mismatch`
    let combine_bad = check_single(
        r#"
module CombineBad(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): Int(8);
  input y(Dynamic(clk_b)): Int(8);
  output z(Dynamic(clk)): Int(8);
} {
  assign z = x + y;
}
"#,
    );
    assert!(
        error_codes(&combine_bad).contains(&"clock_domain_mismatch"),
        "{:?}",
        combine_bad.diagnostics
    );

    // 2. Assigning clk_a signal to clk_b output -> `clock_domain_mismatch`
    let assign_bad = check_single(
        r#"
module AssignBad(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): Int(8);
  output y(Dynamic(clk_b)): Int(8);
} {
  assign y = x;
}
"#,
    );
    assert!(
        error_codes(&assign_bad).contains(&"clock_domain_mismatch"),
        "{:?}",
        assign_bad.diagnostics
    );

    // 3. Reading clk_a signal inside `seq clk_b` -> `clock_domain_mismatch`
    let seq_read_bad = check_single(
        r#"
module SeqReadBad(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): Int(8);
  output reg y(Dynamic(clk_b)): Int(8);
} {
  seq clk_b {
    y = x;
  }
}
"#,
    );
    assert!(
        error_codes(&seq_read_bad).contains(&"clock_domain_mismatch"),
        "{:?}",
        seq_read_bad.diagnostics
    );
    assert!(
        !error_codes(&seq_read_bad).contains(&"seq_block_clock_mismatch"),
        "{:?}",
        seq_read_bad.diagnostics
    );

    // 4. Writing clk_a target inside `seq clk_b` -> `seq_block_clock_mismatch`
    let seq_write_bad = check_single(
        r#"
module SeqWriteBad(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_b)): Int(8);
  output reg y(Dynamic(clk_a)): Int(8);
} {
  seq clk_b {
    y = x;
  }
}
"#,
    );
    assert!(
        error_codes(&seq_write_bad).contains(&"seq_block_clock_mismatch"),
        "{:?}",
        seq_write_bad.diagnostics
    );

    // 5. Default `seq` vs custom clock (read & write)
    let default_vs_custom = check_single(
        r#"
module DefaultVsCustom(clk: Clock, clk_a: Clock) {
  input x(Dynamic(clk_a)): Int(8);
  output reg y(Dynamic(clk_a)): Int(8);
} {
  let td = Timing(clk);
  logic d(td): Int(8) = 1#8;
  reg dq(td + 1): Int(8);
  seq clk {
    y = 0#8;
    dq = x;
  }
}
"#,
    );
    let codes = error_codes(&default_vs_custom);
    assert!(
        codes.contains(&"seq_block_clock_mismatch"),
        "{:?}",
        default_vs_custom.diagnostics
    );
    assert!(
        codes.contains(&"clock_domain_mismatch"),
        "{:?}",
        default_vs_custom.diagnostics
    );

    // 6. `Reg(clk_a_sig)` -> `clock_domain_mismatch`
    let reg_bad = check_single(
        r#"
module RegBad(clk: Clock, clk_a: Clock) {
  input x(Dynamic(clk_a)): Int(8);
  output y(Dynamic(clk)): Int(8);
} {
  assign y = Reg(x);
}
"#,
    );
    assert!(
        error_codes(&reg_bad).contains(&"clock_domain_mismatch"),
        "{:?}",
        reg_bad.diagnostics
    );
}

#[test]
fn clock_domain_and_timing_display() {
    use neo_check::{ClockDomain, TimingVal};

    neo_z3::with_default_context(|ctx| {
        let clk_a = ClockDomain::Clock {
            id: 1,
            name: "clk_a".to_string(),
            expr: ctx.fresh_int("clk_a"),
            param: Some("clk_a".to_string()),
            has_reset: ctx.bool_val(false),
            family: None,
            reset_source: None,
        };
        let clk_b = ClockDomain::Clock {
            id: 2,
            name: "clk_b".to_string(),
            expr: ctx.fresh_int("clk_b"),
            param: Some("clk_b".to_string()),
            has_reset: ctx.bool_val(false),
            family: None,
            reset_source: None,
        };
        assert_eq!(clk_a.to_string(), "clk_a");
        assert_eq!(clk_a.describe_domain(), "clock domain `clk_a`");
        assert_eq!(clk_a.describe_clock(), "`clk_a`");
        assert!(ClockDomain::compatible(&clk_a, &clk_a.clone()));
        assert!(!ClockDomain::compatible(&clk_a, &clk_b));
        assert!(ClockDomain::compatible(&clk_a, &ClockDomain::Any));

        let dyn_a = TimingVal::Dynamic { clock: clk_a };
        assert_eq!(dyn_a.display_with_clock(), "Dynamic(clk_a)");
    });
}

// =============================================================================
// 15. Track 9: Full `case` Exhaustiveness & Arm Diagnostics
// =============================================================================

#[test]
fn case_exhaustiveness_enums_narrow_wide_and_arm_warnings() {
    // 1. Exhaustive enum passes with zero errors and zero warnings
    let enum_ok = check_single(
        r#"
enum Color { R = 0, G = 1, B = 2 }
module EnumOk(t: Timing) {
  input c(t): Color;
  output out(t): Int(8);
} {
  comb {
    out = case c {
      Color.R => 1#8,
      Color.G => 2#8,
      .B => 3#8,
    };
  }
}
"#,
    );
    assert!(error_codes(&enum_ok).is_empty(), "{:?}", enum_ok.diagnostics);
    assert!(
        warning_codes(&enum_ok).is_empty(),
        "{:?}",
        enum_ok.diagnostics
    );

    // 2. Missing enum variant fails `non_exhaustive_case`
    let enum_missing = check_single(
        r#"
enum Color { R = 0, G = 1, B = 2 }
module EnumMissing(t: Timing) {
  input c(t): Color;
  output out(t): Int(8);
} {
  comb {
    case c {
      Color.R => out = 1#8,
      Color.G => out = 2#8,
    }
  }
}
"#,
    );
    assert!(
        error_codes(&enum_missing).contains(&"non_exhaustive_case"),
        "{:?}",
        enum_missing.diagnostics
    );

    // 3. Exhaustive 2-bit Bits(2) (0#2..3#2) passes cleanly
    let bits2_ok = check_single(
        r#"
module Bits2Ok(t: Timing) {
  input x(t): Bits(2);
  output out(t): Int(8);
} {
  comb {
    out = case x {
      0#2 => 10#8,
      1#2 => 20#8,
      "10" => 30#8,
      3#2 => 40#8,
    };
  }
}
"#,
    );
    assert!(error_codes(&bits2_ok).is_empty(), "{:?}", bits2_ok.diagnostics);
    assert!(
        warning_codes(&bits2_ok).is_empty(),
        "{:?}",
        bits2_ok.diagnostics
    );

    // 4. Missing 2-bit value fails `non_exhaustive_case`
    let bits2_missing = check_single(
        r#"
module Bits2Missing(t: Timing) {
  input x(t): Bits(2);
  output out(t): Int(8);
} {
  comb {
    out = case x {
      0#2 => 10#8,
      1#2 => 20#8,
      2#2 => 30#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&bits2_missing).contains(&"non_exhaustive_case"),
        "{:?}",
        bits2_missing.diagnostics
    );

    // 5. Duplicate arm (`duplicate_case_arm`) + unreachable `_` (`unreachable_wildcard`)
    let dup_and_unreachable = check_single(
        r#"
enum Flag { Off = 0, On = 1 }
module DupAndUnreach(t: Timing) {
  input f(t): Flag;
  output out(t): Int(8);
} {
  comb {
    out = case f {
      Flag.Off => 0#8,
      Flag.Off => 1#8,
      Flag.On => 2#8,
      _ => 3#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&dup_and_unreachable).is_empty(),
        "{:?}",
        dup_and_unreachable.diagnostics
    );
    let warns = warning_codes(&dup_and_unreachable);
    assert!(
        warns.contains(&"duplicate_case_arm"),
        "{:?}",
        dup_and_unreachable.diagnostics
    );
    assert!(
        warns.contains(&"unreachable_wildcard"),
        "{:?}",
        dup_and_unreachable.diagnostics
    );

    // 6. Non-trailing `_` emits `non_trailing_wildcard` warning
    let non_trailing = check_single(
        r#"
module NonTrailing(t: Timing) {
  input x(t): Int(8);
  output out(t): Int(8);
} {
  comb {
    out = case x {
      _ => 0#8,
      1#8 => 1#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&non_trailing).is_empty(),
        "{:?}",
        non_trailing.diagnostics
    );
    assert!(
        warning_codes(&non_trailing).contains(&"non_trailing_wildcard"),
        "{:?}",
        non_trailing.diagnostics
    );

    // 7. Wide Int(8) / Int(32) without `_` fails `non_exhaustive_case`, passes with `_`
    let wide_fail = check_single(
        r#"
module WideFail(t: Timing) {
  input a(t): Int(8);
  input b(t): Int(32);
  output oa(t): Int(8);
  output ob(t): Int(8);
} {
  comb {
    oa = case a {
      0#8 => 1#8,
      1#8 => 2#8,
    };
    ob = case b {
      0#32 => 1#8,
    };
  }
}
"#,
    );
    let non_ex_count = error_codes(&wide_fail)
        .iter()
        .filter(|&&c| c == "non_exhaustive_case")
        .count();
    assert_eq!(non_ex_count, 2, "{:?}", wide_fail.diagnostics);

    let wide_ok = check_single(
        r#"
module WideOk(t: Timing) {
  input a(t): Int(8);
  input b(t): Int(32);
  output oa(t): Int(8);
  output ob(t): Int(8);
} {
  comb {
    oa = case a {
      0#8 => 1#8,
      _ => 2#8,
    };
    ob = case b {
      0#32 => 1#8,
      _ => 0#8,
    };
  }
}
"#,
    );
    assert!(error_codes(&wide_ok).is_empty(), "{:?}", wide_ok.diagnostics);
    assert!(warning_codes(&wide_ok).is_empty(), "{:?}", wide_ok.diagnostics);
}

// =============================================================================
// 16. Track 9: Complete Undriven-Sink Warnings
// =============================================================================

#[test]
fn undriven_sinks_errors_fire_when_undriven_and_clear_when_driven() {
    // 1. Undriven sinks produce errors even when warnings are allowed.
    let undriven = check_single(
        r#"
interface Bus(t: Timing) {
  input req(t): Int(8);
  output resp(t): Int(8);
}

module Child(t: Timing) {
  input x(t): Int(8);
  provides b: Bus(t);
  output y(t): Int(8);
} {
  assign y = x;
  assign b.resp = b.req;
}

module Parent(t: Timing) {
  provides p: Bus(t);
  consumes c: Bus(t);
  output a(t): Int(8);
  output b(t): Int(8);
} {
  mod sub = Child(t);
  logic dangling(t): Int(8);

  let fn = #[a, b](input v(t): Int(8)) => {
    a = v;
  };
  comb {
    fn#(1#8);
  }
}
"#,
    );
    let errors = error_codes(&undriven);
    let warns = warning_codes(&undriven);
    assert!(
        errors.contains(&"undriven_interface_field"),
        "Expected undriven_interface_field: {:?}",
        undriven.diagnostics
    );
    assert!(
        errors.contains(&"undriven_submodule_input"),
        "Expected undriven_submodule_input: {:?}",
        undriven.diagnostics
    );
    assert!(
        errors.contains(&"undriven_logic"),
        "Expected undriven_logic: {:?}",
        undriven.diagnostics
    );
    assert!(
        warns.contains(&"unused_logic_fn_assign"),
        "Expected unused_logic_fn_assign: {:?}",
        undriven.diagnostics
    );

    // 2. When every sink is driven or connected, ZERO warnings are emitted!
    let clean = check_single(
        r#"
interface Bus(t: Timing) {
  input req(t): Int(8);
  output resp(t): Int(8);
}

module Child(t: Timing) {
  input x(t): Int(8);
  provides b: Bus(t);
  output y(t): Int(8);
} {
  assign y = x;
  assign b.resp = b.req;
}

module Parent(t: Timing) {
  input inp(t): Int(8);
  provides p: Bus(t);
  consumes c: Bus(t);
  output a(t): Int(8);
  output b(t): Int(8);
} {
  mod sub = Child(t);
  logic tmp(t): Int(8);

  assign sub.x = inp;
  connect(sub.b, p);
  assign c.req = sub.y;
  assign tmp = c.resp;

  let fn = #[a, b](input v(t): Int(8)) => {
    a = v;
    b = v + 1#8;
  };
  comb {
    fn#(tmp);
  }
}
"#,
    );
    assert!(
        error_codes(&clean).is_empty(),
        "Unexpected errors: {:?}",
        clean.diagnostics
    );
    assert!(
        warning_codes(&clean).is_empty(),
        "Expected zero warnings when all sinks are driven/connected, got {:?}",
        clean.diagnostics
    );
}

#[test]
fn hovers_include_type_timing_and_clock_domain_and_dot_targets_list_members() {
    let src = r#"
struct Pair {
  a: Int(8),
  b: Int(8),
  get sum: Int(8) => a + b,
}

module Sub(t: Timing) {
  input pair(t): Pair;
  input op(t): Bits(2);
  output out(t): Int(8);
} {
  assign out = pair.sum;
}

@top
module Top(w: UInt, clk_a: Clock) {
  input x(Dynamic(clk_a)): Int(8);
  input p: Pair;
  output y(Dynamic(clk_a)): Int(8);
} {
  let t_a = Timing(clk_a);
  reg reg_x(Dynamic(clk_a)): Int(8);
  mod alu = Sub(Dynamic(clk_a));

  seq clk_a {
    reg_x = x;
  }

  assign alu.pair = p;
  assign alu.op = 0#2;
  assign y = reg_x + alu.out;
  logic ext: Int(16) = p.a.zextend(16);
}
"#;

    let checked = check_single(src);
    assert!(
        error_codes(&checked).is_empty(),
        "Unexpected errors: {:?}",
        checked.diagnostics
    );

    // 1. Verify hover on `x` includes resolved type `Int(8)` AND custom clock domain `clk_a`.
    let x_use_offset = src.find("reg_x = x;").unwrap() + "reg_x = ".len();
    let x_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= x_use_offset && x_use_offset < h.span.end)
        .expect("hover on `x`");
    assert!(
        x_hover.title.contains("Int(8)"),
        "expected Int(8) in hover title, got: {x_hover:?}"
    );
    assert!(
        x_hover.detail.contains("Dynamic(clk_a)") && x_hover.detail.contains("width: 8"),
        "expected Dynamic(clk_a) and width: 8 in hover detail, got: {x_hover:?}"
    );

    // 2. Verify hover on `UInt` param `w`.
    let w_decl_offset = src.find("module Top(w: UInt").unwrap() + "module Top(".len();
    let w_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= w_decl_offset && w_decl_offset < h.span.end)
        .expect("hover on `w`");
    assert!(
        w_hover.title.contains("w: UInt"),
        "expected `w: UInt`, got: {w_hover:?}"
    );

    // 3. Verify hover on `t_a` includes `clk_a`.
    let ta_decl_offset = src.find("let t_a =").unwrap() + "let ".len();
    let ta_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= ta_decl_offset && ta_decl_offset < h.span.end)
        .expect("hover on `t_a`");
    assert!(
        ta_hover.detail.contains("clk_a"),
        "expected clk_a in t_a hover, got: {ta_hover:?}"
    );

    // 4. Verify `dot_targets` for struct `pair` lists fields `a`, `b`, getter `sum`, and `castTo`.
    let pair_use_pos = src.find("pair.sum").unwrap();
    let pair_dot = checked
        .dot_targets
        .iter()
        .find(|d| d.expr_span.start == pair_use_pos && d.expr_span.end == pair_use_pos + 4)
        .expect("dot_target for `pair`");
    let pair_labels: Vec<&str> = pair_dot.members.iter().map(|m| m.label.as_str()).collect();
    assert!(pair_labels.contains(&"a"), "{pair_labels:?}");
    assert!(pair_labels.contains(&"b"), "{pair_labels:?}");
    assert!(pair_labels.contains(&"sum"), "{pair_labels:?}");
    assert!(pair_labels.contains(&"castTo"), "{pair_labels:?}");

    // 5. Verify `dot_targets` for submodule `alu` lists ports `pair`, `op`, `out`.
    let alu_use_pos = src.find("alu.out").unwrap();
    let alu_dot = checked
        .dot_targets
        .iter()
        .find(|d| d.expr_span.start == alu_use_pos && d.expr_span.end == alu_use_pos + 3)
        .expect("dot_target for `alu`");
    let alu_labels: Vec<&str> = alu_dot.members.iter().map(|m| m.label.as_str()).collect();
    assert!(alu_labels.contains(&"pair"), "{alu_labels:?}");
    assert!(alu_labels.contains(&"op"), "{alu_labels:?}");
    assert!(alu_labels.contains(&"out"), "{alu_labels:?}");

    // 6. Verify `dot_targets` for `Int(8)` (`p.a`) lists built-in methods `zextend`, `sextend`, `slt`, `castTo`.
    let pa_pos = src.find("p.a.zextend").unwrap();
    let pa_dot = checked
        .dot_targets
        .iter()
        .find(|d| d.expr_span.start == pa_pos && d.expr_span.end == pa_pos + 3)
        .expect("dot_target for `p.a`");
    let pa_labels: Vec<&str> = pa_dot.members.iter().map(|m| m.label.as_str()).collect();
    assert!(pa_labels.contains(&"zextend"), "{pa_labels:?}");
    assert!(pa_labels.contains(&"sextend"), "{pa_labels:?}");
    assert!(pa_labels.contains(&"slt"), "{pa_labels:?}");
    assert!(pa_labels.contains(&"castTo"), "{pa_labels:?}");
}

// =============================================================================
// 17. Soundness & Stack-Safety Fixes
// =============================================================================

#[test]
fn reversed_bit_select_passes_and_out_of_bounds_fails() {
    // Reversed bit-select `x{0:3}` on `Int(8)` -> `Int(4)` and on `Bits(8)` -> `Bits(4)`,
    // plus reversed LHS bit-selects and symbolic bounds.
    let ok = check_single(
        r#"
module RevSelectOk(t: Timing, w: UInt) where w >= 8 {
  input xi(t): Int(8);
  input xb(t): Bits(8);
  input xs(t): Int(w);
  output oi(t): Int(4);
  output ob(t): Bits(4);
  output o1(t): Bits(1);
  output olhs(t): Bits(8);
} {
  assign oi = xi{0:3} + 1#4;
  assign ob = xb{0:3};
  assign o1 = xi{3:3};
  assign olhs{0:3} = xb{3:0};
  assign olhs{4:7} = xb{7:4};
  logic sym_rev(t): Int(4) = xs{0:3};
}
"#,
    );
    assert!(
        error_codes(&ok).is_empty(),
        "Expected reversed bit-select to pass, got: {:?}",
        ok.diagnostics
    );

    // Out-of-bounds reversed select `xi{0:8}` on 8-bit still fails `select_out_of_bounds`
    let oob = check_single(
        r#"
module RevSelectOob(t: Timing) {
  input xi(t): Int(8);
  output oi(t): Int(9);
} {
  assign oi = xi{0:8};
}
"#,
    );
    assert!(
        error_codes(&oob).contains(&"select_out_of_bounds"),
        "Expected select_out_of_bounds for xi{{0:8}}, got: {:?}",
        oob.diagnostics
    );
}

#[test]
fn comb_read_before_write_rejected_and_write_before_read_accepted() {
    // 1. Direct read-before-write in a single `comb` block -> `comb_read_before_write`
    let rbw = check_single(
        r#"
module CombRbw(t: Timing) {
  input a(t): Int(8);
  output y(t): Int(8);
} {
  logic x(t): Int(8);
  comb {
    y = x + 1#8;
    x = a;
  }
}
"#,
    );
    assert!(
        error_codes(&rbw).contains(&"comb_read_before_write"),
        "Expected comb_read_before_write, got: {:?}",
        rbw.diagnostics
    );

    // 2. Read in a branch followed by write after `if` -> `comb_read_before_write`
    let rbw_branch = check_single(
        r#"
module CombRbwBranch(t: Timing) {
  input c(t);
  input a(t): Int(8);
  input b(t): Int(8);
  output y(t): Int(8);
} {
  logic x(t): Int(8);
  comb {
    if c {
      y = x;
    } else {
      y = a;
    }
    x = b;
  }
}
"#,
    );
    assert!(
        error_codes(&rbw_branch).contains(&"comb_read_before_write"),
        "Expected comb_read_before_write across branch, got: {:?}",
        rbw_branch.diagnostics
    );

    // 3. Write-before-read, branch-local write-before-read, and disjoint struct fields pass!
    let wbr_ok = check_single(
        r#"
struct Pair {
  a: Int(8),
  b: Int(8),
}
module CombWbrOk(t: Timing) {
  input c(t);
  input a(t): Int(8);
  input b(t): Int(8);
  output y1(t): Int(8);
  output y2(t): Int(8);
  output y3(t): Int(8);
  output p(t): Pair;
} {
  logic tmp1(t): Int(8);
  logic tmp2(t): Int(8);
  comb {
    tmp1 = a;
    y1 = tmp1 + 1#8;

    if c {
      tmp2 = a;
      y2 = tmp2;
    } else {
      tmp2 = b;
      y2 = tmp2;
    };

    p.a = a;
    y3 = p.a;
    p.b = b;
  }
}
"#,
    );
    assert!(
        error_codes(&wbr_ok).is_empty(),
        "Expected write-before-read in comb to pass, got: {:?}",
        wbr_ok.diagnostics
    );
}

#[test]
fn statement_form_if_case_match_guard_timing_checked() {
    // 1. Statement-form `if` in `comb` with `sel(t + 3)` controlling `out(t)` -> `timing_mismatch`
    let comb_if = check_single(
        r#"
module CombIfGuard(t: Timing) {
  input sel(t + 3);
  input a(t): Int(8);
  input b(t): Int(8);
  output out(t): Int(8);
} {
  comb {
    if sel {
      out = a;
    } else {
      out = b;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&comb_if).contains(&"timing_mismatch"),
        "Expected timing_mismatch for comb if guard, got: {:?}",
        comb_if.diagnostics
    );

    // 2. Statement-form `if` in `seq` with `sel(t + 1)` controlling `out(t + 1)` -> `timing_mismatch`
    //    (because in `seq`, `sel(t + 1)` advances to `t + 2`, which mismatches `out(t + 1)`!)
    let seq_if = check_single(
        r#"
module SeqIfGuard(t: Timing) {
  input sel(t + 1);
  input a(t): Int(8);
  output reg out(t + 1): Int(8);
} {
  seq t.clock {
    if sel {
      out = a;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&seq_if).contains(&"timing_mismatch"),
        "Expected timing_mismatch for seq if guard, got: {:?}",
        seq_if.diagnostics
    );

    // 3. Statement-form `case` in `comb` with late scrutinee -> `timing_mismatch`
    let comb_case = check_single(
        r#"
module CombCaseGuard(t: Timing) {
  input sel(t + 2): Bits(1);
  input a(t): Int(8);
  input b(t): Int(8);
  output out(t): Int(8);
} {
  comb {
    case sel {
      0#1 => out = a,
      1#1 => out = b,
    }
  }
}
"#,
    );
    assert!(
        error_codes(&comb_case).contains(&"timing_mismatch"),
        "Expected timing_mismatch for comb case scrutinee, got: {:?}",
        comb_case.diagnostics
    );

    // 4. Statement-form `match` in `comb` with late scrutinee -> `timing_mismatch`
    let comb_match = check_single(
        r#"
module CombMatchGuard(t: Timing) {
  input opt(t + 2): Option(Int(8));
  input a(t): Int(8);
  output out(t): Int(8);
} {
  comb {
    match opt {
      Valid(_) => out = a,
      Invalid => out = 0#8,
    }
  }
}
"#,
    );
    assert!(
        error_codes(&comb_match).contains(&"timing_mismatch"),
        "Expected timing_mismatch for comb match scrutinee, got: {:?}",
        comb_match.diagnostics
    );

    // 5. Clock domain mismatch on `if` condition in `comb` -> `clock_domain_mismatch`
    let comb_cdc = check_single(
        r#"
module CombIfCdc(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input sel(Dynamic(clk_a)): Bits(1);
  input a(Dynamic(clk_b)): Int(8);
  input b(Dynamic(clk_b)): Int(8);
  output out(Dynamic(clk_b)): Int(8);
} {
  comb {
    if sel {
      out = a;
    } else {
      out = b;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&comb_cdc).contains(&"clock_domain_mismatch"),
        "Expected clock_domain_mismatch for comb if guard, got: {:?}",
        comb_cdc.diagnostics
    );
}

#[test]
fn logic_fn_external_assign_in_seq_applies_plus_one_cycle_and_clock_check() {
    // 1. Calling `#[out]` LogicFn in `seq` with `out(t)` and `inp(t)` -> `timing_mismatch`
    let bad = check_single(
        r#"
module SeqLogicFnBad(t: Timing) {
  input inp(t): Int(8);
  output reg out(t): Int(8);
} {
  let fn = #[out](input a(t): Int(8)) => {
    out = a;
  };
  seq t.clock {
    fn#(inp);
  }
}
"#,
    );
    assert!(
        error_codes(&bad).contains(&"timing_mismatch"),
        "Expected timing_mismatch for #[out] LogicFn in seq with out(t), got: {:?}",
        bad.diagnostics
    );

    // 2. Calling `#[out]` LogicFn in `seq` with `out(t + 1)` and `inp(t)` -> passes!
    let ok = check_single(
        r#"
module SeqLogicFnOk(t: Timing) {
  input inp(t): Int(8);
  output reg out(t + 1): Int(8);
} {
  let fn = #[out](input a(t): Int(8)) => {
    out = a;
  };
  seq t.clock {
    fn#(inp);
  }
}
"#,
    );
    assert!(
        error_codes(&ok).is_empty(),
        "Expected #[out] LogicFn in seq with out(t + 1) to pass, got: {:?}",
        ok.diagnostics
    );

    // 3. Calling `#[out]` LogicFn in `seq clk_b` when `out` is in `clk_a` -> `seq_block_clock_mismatch`
    let bad_clk = check_single(
        r#"
module SeqLogicFnBadClk(clk: Clock, clk_a: Clock, clk_b: Clock) {
  input inp(Dynamic(clk_b)): Int(8);
  output reg out(Dynamic(clk_a)): Int(8);
} {
  let fn = #[out](input a(Dynamic(clk_b)): Int(8)) => {
    out = a;
  };
  seq clk_b {
    fn#(inp);
  }
}
"#,
    );
    assert!(
        error_codes(&bad_clk).contains(&"seq_block_clock_mismatch"),
        "Expected seq_block_clock_mismatch, got: {:?}",
        bad_clk.diagnostics
    );
}

#[test]
fn recursive_types_and_modules_emit_clean_errors_without_stack_overflow() {
    // 1. Direct recursive struct
    let direct_struct = check_single(
        r#"
struct Node {
  val: Int(8),
  next: Node,
}
"#,
    );
    assert!(
        error_codes(&direct_struct).contains(&"recursive_type"),
        "Expected recursive_type for direct struct, got: {:?}",
        direct_struct.diagnostics
    );

    // 2. Mutual recursive structs
    let mutual_struct = check_single(
        r#"
struct A { b: B }
struct B { a: A }
"#,
    );
    assert!(
        error_codes(&mutual_struct).contains(&"recursive_type"),
        "Expected recursive_type for mutual structs, got: {:?}",
        mutual_struct.diagnostics
    );

    // 3. Recursive union and recursive interface
    let rec_union_intf = check_single(
        r#"
union Tree {
  Leaf(Int(8)),
  Branch(Tree),
}

interface LoopA {
  input x: LoopB;
}
interface LoopB {
  input y: LoopA;
}
"#,
    );
    let rec_type_count = error_codes(&rec_union_intf)
        .iter()
        .filter(|&&c| c == "recursive_type")
        .count();
    assert!(
        rec_type_count >= 2,
        "Expected recursive_type for both union and interface, got: {:?}",
        rec_union_intf.diagnostics
    );

    // 4. Direct recursive module (`Top -> Top`)
    let direct_mod = check_single(
        r#"
@top
module Top() {} {
  mod sub = Top();
}
"#,
    );
    assert!(
        error_codes(&direct_mod).contains(&"recursive_module"),
        "Expected recursive_module for Top -> Top, got: {:?}",
        direct_mod.diagnostics
    );

    // 5. Parameterized recursive module (`G(w) -> G(w + 1)`)
    let param_mod = check_single(
        r#"
module G(w: UInt) {
  output out: Bits(w);
} {
  mod sub = G(w + 1);
  assign out = 0#w;
}
"#,
    );
    assert!(
        error_codes(&param_mod).contains(&"recursive_module"),
        "Expected recursive_module for G(w) -> G(w + 1), got: {:?}",
        param_mod.diagnostics
    );

    // 6. Mutual recursive modules (`A -> B -> A`)
    let mutual_mod = check_single(
        r#"
module A() {} {
  mod b = B();
}
module B() {} {
  mod a = A();
}
"#,
    );
    assert!(
        error_codes(&mutual_mod).contains(&"recursive_module"),
        "Expected recursive_module for A -> B -> A, got: {:?}",
        mutual_mod.diagnostics
    );
}

#[test]
fn contradictory_where_clause_emits_unsatisfiable_where_clause() {
    let checked = check_single(
        r#"
module Impossible(w: UInt)
  where w > 10, w < 5 {
  input a: Bits(w);
  output b: Bits(16);
} {
  assign b = a{15:0};
}
"#,
    );
    assert!(
        error_codes(&checked).contains(&"unsatisfiable_where_clause"),
        "Expected unsatisfiable_where_clause, got: {:?}",
        checked.diagnostics
    );
}

#[test]
fn empty_enum_and_duplicate_enum_value_emit_errors_with_related_location() {
    let empty = check_single("enum E {}");
    assert!(
        error_codes(&empty).contains(&"empty_enum"),
        "Expected empty_enum, got: {:?}",
        empty.diagnostics
    );

    let dup = check_single("enum Dup { A = 0, B = 0, C = 1 }");
    let dup_diag = dup
        .diagnostics
        .iter()
        .find(|d| d.code == "duplicate_enum_value")
        .unwrap_or_else(|| {
            panic!(
                "Expected duplicate_enum_value, got: {:?}",
                dup.diagnostics
            )
        });
    assert!(
        !dup_diag.related.is_empty(),
        "Expected RelatedLocation pointing to first variant, got: {dup_diag:?}"
    );
}
#[test]
fn flat_1200_term_binary_expr_succeeds_and_deep_nesting_hits_depth_guard() {
    // 1. 1,200-term flat `x | x | ... | x` and `a + a + ... + a` check cleanly with 0 errors!
    let mut or_terms = String::from("x");
    let mut add_terms = String::from("a");
    for _ in 1..1200 {
        or_terms.push_str(" | x");
        add_terms.push_str(" + a");
    }
    let src = format!(
        r#"
module WideBinary(t: Timing) {{
  input x(t): Bits(8);
  input a(t): Int(8);
  output out_or(t): Bits(8);
  output out_add(t): Int(8);
}} {{
  assign out_or = {or_terms};
  assign out_add = {add_terms};
}}
"#
    );
    let checked = check_single(&src);
    assert!(
        error_codes(&checked).is_empty(),
        "Expected 1,200-term flat binary expressions to check cleanly, got: {:?}",
        checked.diagnostics
    );

    // 2. Self-applying lambda (`omega(omega)`) hits `eval_expr` `MAX_EXPR_DEPTH` cleanly
    //    without stack overflow!
    let deep = check_single(
        r#"
module DeepLambda() {
  output out: Bits(1);
} {
  let omega = (f) => f(f);
  let boom = omega(omega);
  assign out = 0;
}
"#,
    );
    assert!(
        error_codes(&deep).contains(&"max_expression_depth_exceeded"),
        "Expected max_expression_depth_exceeded, got: {:?}",
        deep.diagnostics
    );
}

#[test]
fn symbolic_hovers_and_diagnostics_use_clean_neo_formatting() {
    // 1. Parameterized array module: hovers must display clean Neo syntax without Z3 `!0`
    //    suffixes, SMT-LIB2 s-expressions, `T#0`, or `__generic_width_0`.
    let ok_src = r#"
module RegFile(T: LogicType, len: UInt, t: Timing) where len >= 2 {
  input src(t): Array(T, len);
  input raddr(t): Bits(clog2(len));
  output rdata(t): T;
} {
  let addr_w = clog2(len);
  logic mem(t): Array(T, len) = src;
  assign rdata = mem.select(raddr);
}
"#;
    let checked = check_single(ok_src);
    assert!(
        error_codes(&checked).is_empty(),
        "Unexpected errors: {:?}",
        checked.diagnostics
    );

    let raddr_pos = ok_src.find("mem.select(raddr)").unwrap() + "mem.select(".len();
    let raddr_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= raddr_pos && raddr_pos < h.span.end)
        .expect("hover on `raddr`");
    assert_eq!(raddr_hover.title, "raddr: Bits(clog2(len))");
    assert_eq!(raddr_hover.detail, "timing: t (on t.clock), width: clog2(len)");

    let rdata_pos = ok_src.find("assign rdata =").unwrap() + "assign ".len();
    let rdata_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= rdata_pos && rdata_pos < h.span.end)
        .expect("hover on `rdata`");
    assert_eq!(rdata_hover.title, "rdata: T");
    assert_eq!(rdata_hover.detail, "timing: t (on t.clock), width: T.width");

    let mem_pos = ok_src.find("logic mem(").unwrap() + "logic ".len();
    let mem_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= mem_pos && mem_pos < h.span.end)
        .expect("hover on `mem`");
    assert_eq!(mem_hover.title, "logic mem: Array(T, len)");
    assert!(
        mem_hover.detail.contains("timing: t (on t.clock)")
            && mem_hover.detail.contains("T.width")
            && mem_hover.detail.contains("len"),
        "expected clean symbolic array width in mem hover, got: {mem_hover:?}"
    );
    assert!(
        !mem_hover.detail.contains('!') && !mem_hover.detail.contains("__generic_width_"),
        "leaked internal Z3 symbol in mem hover: {mem_hover:?}"
    );

    let addr_w_pos = ok_src.find("let addr_w =").unwrap() + "let ".len();
    let addr_w_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= addr_w_pos && addr_w_pos < h.span.end)
        .expect("hover on `addr_w`");
    assert_eq!(addr_w_hover.title, "addr_w: UInt");
    assert_eq!(addr_w_hover.detail, "value: clog2(len)");

    // 2. Compiler diagnostics: type mismatch, `where` invariant failure, and timing mismatch
    //    must all render clean symbolic expressions, generic names, and trigger names.
    let err_src = r#"
module NeedsWide(w: UInt, clk: Clock) where w >= 8 {
  input x(Dynamic(clk)): Bits(w);
  output y(Dynamic(clk)): Bits(w);
} {
  assign y = x;
}

module BadDiag(T: LogicType, len: UInt, t: Timing) where len >= 2 {
  input raddr(t): Bits(clog2(len));
  input wide_in(t): Bits(len);
  input a(t): T;
  output bad_w(t): Bits(len + 1);
  output bad_t(t + 1): T;
} {
  mod sub = NeedsWide(len, t.clock);
  assign sub.x = wide_in;
  assign bad_w = raddr;
  assign bad_t = a;
}
"#;
    let bad = check_single(err_src);

    let type_err = bad
        .diagnostics
        .iter()
        .find(|d| d.code == "type_mismatch" && d.message.contains("Bits(len + 1)"))
        .expect("expected type_mismatch mentioning `Bits(len + 1)`");
    assert!(
        type_err.message.contains("Bits(clog2(len))"),
        "expected clean `Bits(clog2(len))` in diagnostic, got: {}",
        type_err.message
    );
    assert!(
        !type_err.message.contains('!'),
        "leaked `!` in type_mismatch diagnostic: {}",
        type_err.message
    );

    let inv_err = bad
        .diagnostics
        .iter()
        .find(|d| d.code == "argument_invariant_error")
        .expect("expected argument_invariant_error");
    assert!(
        !inv_err.message.contains('!') && !inv_err.message.contains("(>="),
        "leaked raw SMT-LIB2 in where-invariant diagnostic: {}",
        inv_err.message
    );
    assert!(
        inv_err.message.contains("len") && inv_err.message.contains("8"),
        "expected clean symbolic invariant in diagnostic, got: {}",
        inv_err.message
    );

    let timing_err = bad
        .diagnostics
        .iter()
        .find(|d| d.code == "timing_mismatch")
        .expect("expected timing_mismatch");
    assert!(
        timing_err.message.contains("`t + 1`")
            && timing_err.message.contains("`t`")
            && !timing_err.message.contains("__defaultClock"),
        "expected clean trigger names `t + 1` and `t` without `@__defaultClock`, got: {}",
        timing_err.message
    );
    assert!(
        !timing_err.message.contains("t#"),
        "leaked internal `t#` trigger ID in diagnostic: {}",
        timing_err.message
    );
}

#[test]
fn struct_and_tuple_partial_assignment_reports_undriven() {
    let partial = check_single(
        r#"
struct Pair {
  a: Bits(8),
  b: Bits(8),
}

module PartialStruct(t: Timing) {
  input x(t): Bits(8);
  output out(t): Pair;
  output tup(t): Tuple(Bits(8), Bits(8));
} {
  assign out.a = x;
  assign tup.0 = x;
}
"#,
    );
    let undriven_count = partial
        .diagnostics
        .iter()
        .filter(|d| d.code == "incomplete_assignment")
        .count();
    assert_eq!(
        undriven_count, 2,
        "expected incomplete_assignment for both partially driven struct and tuple, got: {:?}",
        partial.diagnostics
    );

    let full = check_single(
        r#"
struct Pair {
  a: Bits(8),
  b: Bits(8),
}

module FullStruct(t: Timing) {
  input x(t): Bits(8);
  output out(t): Pair;
  output tup(t): Tuple(Bits(8), Bits(8));
} {
  assign out.a = x;
  assign out.b = x;
  assign tup.0 = x;
  assign tup.1 = x;
}
"#,
    );
    assert!(
        full.diagnostics.is_empty(),
        "expected no diagnostics when all struct/tuple fields are driven, got: {:?}",
        full.diagnostics
    );
}
#[test]
fn logic_fn_capture_requires_containment_not_overlap() {
    let bad = check_single(
        r#"
struct Pair {
  a: Bits(4),
  b: Bits(4),
}

module CaptureContainment(t: Timing) {
  input x(t): Bits(4);
  output s(t): Pair;
} {
  let bad_fn = #[s.a]() => {
    s = .{ a: x, b: x };
  };
  comb {
    bad_fn#();
  }
}
"#,
    );
    assert!(
        bad.diagnostics
            .iter()
            .any(|d| d.code == "unassignable_target"),
        "expected unassignable_target when body writes `s` but only captured `s.a`, got: {:?}",
        bad.diagnostics
    );

    let ok = check_single(
        r#"
struct Pair {
  a: Bits(4),
  b: Bits(4),
}

module CaptureContainmentOk(t: Timing) {
  input x(t): Bits(4);
  output s(t): Pair;
} {
  let ok_fn = #[s]() => {
    s.a = x;
    s.b = x;
  };
  comb {
    ok_fn#();
  }
}
"#,
    );
    assert!(
        ok.diagnostics.is_empty(),
        "expected no diagnostics when captured `s` covers `s.a` and `s.b`, got: {:?}",
        ok.diagnostics
    );
}

#[test]
fn sized_literal_postfix_methods_typecheck() {
    let checked = check_single(
        r#"
module LitPostfix(w: UInt, t: Timing) {
  output a(t): Int(16);
  output b(t): Int(8);
  output c(t): Bits(4);
  output d(t): Bits(w);
} {
  assign a = 0#8.zextend(16);
  assign b = 1#4.repeat(2);
  assign c = 0#8{3:0};
  assign d = 0#w.castTo(Bits(w));
}
"#,
    );
    assert!(
        checked.diagnostics.is_empty(),
        "expected no diagnostics for sized-literal postfix methods, got: {:?}",
        checked.diagnostics
    );
}

#[test]
fn check_options_collect_ide_info_false_skips_ide_tables() {
    let src = r#"
module Simple(t: Timing) {
  input a(t): Int(8);
  output b(t): Int(8);
} {
  assign b = a + 1#8;
}
"#;
    let with_ide = check_single(src);
    let no_ide = check_single_with_opts(
        src,
        &CheckOptions {
            collect_ide_info: false,
            ..CheckOptions::default()
        },
    );

    assert!(with_ide.diagnostics.is_empty());
    assert!(no_ide.diagnostics.is_empty());
    assert!(!with_ide.hovers.is_empty());
    assert!(no_ide.hovers.is_empty());
    assert!(no_ide.references.is_empty());
    assert!(no_ide.dot_targets.is_empty());
}

#[test]
fn enum_discriminant_over_u64_max_rejected() {
    let checked = check_single(
        r#"
enum TooWide {
  A = 0,
  B = 18446744073709551616,
}
"#,
    );
    assert!(
        error_codes(&checked).contains(&"enum_value_out_of_range"),
        "expected enum_value_out_of_range, got: {:?}",
        checked.diagnostics
    );
}

#[test]
fn bit_select_lhs_self_overlap_rejected() {
    let bad = check_single(
        r#"
module OverlapLhs(t: Timing) {
  input v(t): Bits(6);
  output x(t): Bits(8);
} {
  assign x{3:0, 1:0} = v;
}
"#,
    );
    assert!(
        error_codes(&bad).contains(&"multi_assignment"),
        "expected multi_assignment for overlapping LHS bit-select ranges, got: {:?}",
        bad.diagnostics
    );

    let ok = check_single(
        r#"
module DisjointLhs(t: Timing) {
  input v(t): Bits(6);
  input mid(t): Bits(2);
  output x(t): Bits(8);
} {
  assign x{7:4, 1:0} = v;
  assign x{3:2} = mid;
}
"#,
    );
    assert!(
        ok.diagnostics.is_empty(),
        "expected no diagnostics for disjoint LHS bit-select ranges, got: {:?}",
        ok.diagnostics
    );
}

#[test]
fn submodule_clock_parameter_binds_port_clock_domains() {
    let checked = check_single(
        r#"
module SubClk(clk: Clock) {
  input d(Dynamic(clk)): Int(8);
  output reg q(Dynamic(clk)): Int(8);
} {
  seq clk {
    q = d;
  }
}

module Parent(clk_a: Clock) {
  input d(Dynamic(clk_a)): Int(8);
  output q(Dynamic(clk_a)): Int(8);
} {
  mod u = SubClk(clk_a);
  assign u.d = d;
  assign q = u.q;
}
"#,
    );
    assert!(
        checked.diagnostics.is_empty(),
        "expected no diagnostics when instantiating a module whose ports use its Clock parameter, got: {:?}",
        checked.diagnostics
    );

    // Driving a `SubClk(clk_a)` port with `clk_b` data must emit `clock_domain_mismatch`.
    let bad = check_single(
        r#"
module SubClk(clk: Clock) {
  input d(Dynamic(clk)): Int(8);
  output reg q(Dynamic(clk)): Int(8);
} {
  seq clk {
    q = d;
  }
}

module ParentBad(clk_a: Clock, clk_b: Clock) {
  input d_b(Dynamic(clk_b)): Int(8);
  output q(Dynamic(clk_a)): Int(8);
} {
  mod u = SubClk(clk_a);
  assign u.d = d_b;
  assign q = u.q;
}
"#,
    );
    assert!(
        error_codes(&bad).contains(&"clock_domain_mismatch"),
        "expected clock_domain_mismatch when driving submodule port with wrong clock domain, got: {:?}",
        bad.diagnostics
    );
}

#[test]
fn case_pattern_timing_and_clock_domain_checked() {
    let bad = check_single(
        r#"
module CasePatternCdc(clk_a: Clock, clk_b: Clock) {
  input s(Dynamic(clk_a)): Int(4);
  input p_other(Dynamic(clk_b)): Int(4);
  output y(Dynamic(clk_a)): Int(4);
} {
  assign y = case s {
    p_other => 1#4,
    _ => 2#4,
  };
}
"#,
    );
    assert!(
        error_codes(&bad).contains(&"clock_domain_mismatch"),
        "expected clock_domain_mismatch for cross-domain case pattern, got: {:?}",
        bad.diagnostics
    );
}

#[test]
fn clog2_symbolic_bounds_and_doubling_proven() {
    let checked = check_single(
        r#"
module Clog2Proofs(n: UInt, m: UInt)
  where n >= 4, m >= n {
  input idx: Bits(clog2(n));
  input wide_in: Bits(clog2(n) + 1);
  input m_idx: Bits(clog2(m));
  output lo2: Bits(2);
  output wide: Bits(clog2(2 * n));
  output narrowed: Bits(clog2(n));
} {
  assign lo2 = idx{1:0};
  assign wide = wide_in;
  assign narrowed = m_idx{clog2(n) - 1 : 0};
}
"#,
    );
    assert!(
        checked.diagnostics.is_empty(),
        "expected symbolic clog2 threshold, monotonicity & doubling proofs to succeed, got: {:?}",
        checked.diagnostics
    );
}

#[test]
fn flattened_interface_port_collision_rejected() {
    let checked = check_single(
        r#"
interface Handshake {
  input data: Bits(8);
  output ready: Bits(1);
}

module CollideScalar {
  provides h: Handshake;
  input h_ready: Bits(1);
} {
  assign h.data = 0#8;
}

interface InnerA {
  input b_c: Bits(1);
}

interface InnerB {
  input c: Bits(1);
}

module CollideTwoIntfs {
  consumes a: InnerA;
  consumes a_b: InnerB;
} {}
"#,
    );
    let dup_diags: Vec<_> = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "duplicate_port_name")
        .collect();
    assert_eq!(
        dup_diags.len(),
        2,
        "expected two duplicate_port_name diagnostics, got: {:?}",
        checked.diagnostics
    );
    assert!(
        dup_diags.iter().all(|d| !d.related.is_empty()),
        "expected related location pointing to first port, got: {:?}",
        dup_diags
    );
}
#[test]
fn parametric_non_recursive_type_nesting_passes_while_divergent_recursion_fails() {
    let ok = check_single(
        r#"
struct Pair(T: LogicType) {
  a: T,
  b: T,
}

union Boxed(T: LogicType) {
  Empty,
  Val(T),
}

module NestedGeneric(t: Timing) {
  input inp(t): Pair(Pair(Bits(8)));
  input u(t): Boxed(Boxed(Int(8)));
  output flat(t): Bits(32);
  output out_a(t): Bits(8);
  output out_u(t): Int(8);
} {
  assign flat = inp.castTo(Bits(32));
  assign out_a = inp.a.b;
  assign out_u = match u {
    Val(inner) => match inner {
      Val(v) => v,
      Empty => 0#8,
    },
    Empty => 1#8,
  };
}
"#,
    );
    assert!(
        ok.diagnostics.is_empty(),
        "expected nested parametric Pair(Pair(Bits(8))) and Boxed(Boxed(Int(8))) to pass, got: {:?}",
        ok.diagnostics
    );

    let bad = check_single(
        r#"
struct Grow(n: UInt) {
  x: Bits(n),
  next: Grow(n + 1),
}
"#,
    );
    assert!(
        error_codes(&bad).contains(&"recursive_type"),
        "expected divergent recursive struct Grow(n) -> Grow(n + 1) to emit recursive_type, got: {:?}",
        bad.diagnostics
    );
}
#[test]
fn logic_fn_external_reads_checked_for_cdc_and_comb_rbw() {
    // 1. LogicFn capturing and reading a clk_b input cannot be invoked inside `seq clk_a`.
    let cdc_bad = check_single(
        r#"
module LogicFnReadCdc(clk_a: Clock, clk_b: Clock) {
  input d_a(Dynamic(clk_a)): Int(8);
  input d_b(Dynamic(clk_b)): Int(8);
  output reg q_a(Dynamic(clk_a)): Int(8);
} {
  let leak = #(input x(Dynamic(clk_b)): Int(8)) -> output y(Dynamic(clk_b)): Int(8) => x + d_b;
  seq clk_a {
    q_a = leak#(d_a);
  }
}
"#,
    );
    assert!(
        error_codes(&cdc_bad).contains(&"clock_domain_mismatch"),
        "expected clock_domain_mismatch for LogicFn external read across clocks, got: {:?}",
        cdc_bad.diagnostics
    );

    // 2. LogicFn reading an external wire in `comb` before it is written emits `comb_read_before_write`.
    let rbw_bad = check_single(
        r#"
module LogicFnCombRbw(t: Timing) {
  input a(t): Int(8);
  output y(t): Int(8);
} {
  logic tmp(t): Int(8);
  let read_tmp = #() -> output r(t): Int(8) => tmp;
  comb {
    y = read_tmp#();
    tmp = a;
  }
}
"#,
    );
    assert!(
        error_codes(&rbw_bad).contains(&"comb_read_before_write"),
        "expected comb_read_before_write through LogicFn external read, got: {:?}",
        rbw_bad.diagnostics
    );
}

#[test]
fn cross_block_combinational_cycles_detected_while_disjoint_and_reg_pass() {
    // 1. Cross-assign mutual loop: `assign a = b; assign b = a;`
    let assign_loop = check_single(
        r#"
module AssignLoop(t: Timing) {
  output out(t): Int(8);
} {
  logic a(t): Int(8);
  logic b(t): Int(8);
  assign a = b;
  assign b = a;
  assign out = a;
}
"#,
    );
    assert!(
        error_codes(&assign_loop).contains(&"combinational_loop"),
        "expected combinational_loop for cross-assign loop, got: {:?}",
        assign_loop.diagnostics
    );

    // 2. Cross-block `assign` + `comb` loop (including via guard!)
    let guard_loop = check_single(
        r#"
module GuardLoop(t: Timing) {
  output y(t): Int(8);
} {
  logic sel(t): Bits(1);
  assign sel = y{0:0};
  comb {
    if sel {
      y = 1#8;
    } else {
      y = 0#8;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&guard_loop).contains(&"combinational_loop"),
        "expected combinational_loop for comb guard feedback, got: {:?}",
        guard_loop.diagnostics
    );

    // 3. Loop through `LogicFn` external capture read
    let lfn_loop = check_single(
        r#"
module LogicFnLoop(t: Timing) {
  output y(t): Int(8);
} {
  logic a(t): Int(8);
  let read_a = #() -> output r(t): Int(8) => a + 1#8;
  assign y = read_a#();
  assign a = y;
}
"#,
    );
    assert!(
        error_codes(&lfn_loop).contains(&"combinational_loop"),
        "expected combinational_loop through LogicFn capture read, got: {:?}",
        lfn_loop.diagnostics
    );

    // 4. Cross-instance combinational feedthrough loop
    let sub_loop = check_single(
        r#"
module CombBuf(t: Timing) {
  input d(t): Int(8);
  output q(t): Int(8);
} {
  assign q = d;
}

module SubLoop(t: Timing) {
  output y(t): Int(8);
} {
  mod u = CombBuf(t);
  assign u.d = u.q;
  assign y = u.q;
}
"#,
    );
    assert!(
        error_codes(&sub_loop).contains(&"combinational_loop"),
        "expected combinational_loop across submodule feedthrough, got: {:?}",
        sub_loop.diagnostics
    );

    // 5. Valid acyclic designs: disjoint struct fields, disjoint bit slices, `Reg(...)`, and `seq`
    let valid = check_single(
        r#"
struct Pair {
  lo: Int(4),
  hi: Int(4),
}

module SeqBuf(t: Timing) {
  input d(Dynamic(t.clock)): Int(8);
  output reg q(Dynamic(t.clock)): Int(8);
} {
  seq t.clock {
    q = d;
  }
}

module AcyclicOk(t: Timing) {
  input a(t): Int(4);
  output pkt(t): Pair;
  output bits_out(t): Bits(8);
  output reg_loop(Dynamic(t.clock)): Int(8);
  output sub_reg(Dynamic(t.clock)): Int(8);
} {
  assign pkt.lo = a;
  assign pkt.hi = pkt.lo + 1#4;

  assign bits_out{3:0} = a;
  assign bits_out{7:4} = bits_out{3:0};

  logic fb(Dynamic(t.clock)): Int(8);
  assign fb = Reg(reg_loop);
  assign reg_loop = fb + 1#8;

  mod s = SeqBuf(t);
  assign s.d = s.q + 1#8;
  assign sub_reg = s.q;
}
"#,
    );
    assert!(
        valid.diagnostics.is_empty(),
        "expected disjoint slices, struct fields, Reg, and seq submodule to pass, got: {:?}",
        valid.diagnostics
    );
}

#[test]
fn checked_hir_populated_unconditionally_with_bindings_layouts_and_resolutions() {
    let checked = check_single_with_opts(
        r#"
enum Mode { Idle = 0, Run = 3 }
struct Pair { a: Int(4), b: Int(4) }
union Msg { Empty, Val(Int(8)) }

@top
module Top(t: Timing) {
  input p(t): Pair;
  output m(t): Mode;
  output u(t): Msg;
  output y(t): Int(4);
} {
  assign m = Mode.Run;
  assign u = Msg.Val(8#8);
  assign y = p.b;
}
"#,
        &CheckOptions {
            collect_ide_info: false,
            ..CheckOptions::default()
        },
    );
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    // IDE tables skipped when `collect_ide_info: false`, but HIR must still be populated.
    assert!(checked.hovers.is_empty());
    assert!(checked.hir.is_populated());
    assert_eq!(checked.hir.top_modules.len(), 1);
    assert_eq!(checked.hir.top_modules[0].name, "Top");
    assert!(checked.hir.entry_modules.contains_key("Top"));
    assert_eq!(checked.hir.enum_layouts.len(), 1);
    let enum_layout = checked.hir.enum_layouts.values().next().unwrap();
    assert_eq!(enum_layout.width, 2);
    assert_eq!(
        enum_layout.variants,
        vec![("Idle".to_string(), 0), ("Run".to_string(), 3)]
    );

    let has_enum_variant = checked.hir.resolutions.values().any(|r| {
        matches!(
            r,
            neo_check::HirResolution::EnumVariant {
                variant_name,
                value: 3,
                ..
            } if variant_name == "Run"
        )
    });
    let has_union_variant = checked.hir.resolutions.values().any(|r| {
        matches!(
            r,
            neo_check::HirResolution::UnionVariant {
                variant_name,
                tag: 1,
                has_payload: true,
                ..
            } if variant_name == "Val"
        )
    });
    let has_struct_field = checked.hir.resolutions.values().any(|r| {
        matches!(
            r,
            neo_check::HirResolution::StructField {
                field_name,
                field_index: 1,
                ..
            } if field_name == "b"
        )
    });
    assert!(has_enum_variant, "missing EnumVariant HIR resolution");
    assert!(has_union_variant, "missing UnionVariant HIR resolution");
    assert!(has_struct_field, "missing StructField HIR resolution");
}

#[test]
fn check_program_cancellable_honors_cancel_token() {
    let mut provider = MemorySourceProvider::new();
    provider.insert(
        "/proj/src/main.neo",
        r#"
@top
module Top(t: Timing) {
  input x(t): Int(8);
  output y(t): Int(8);
} {
  assign y = x + 1#8;
}
"#,
    );
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap();

    // Uncancelled token succeeds normally.
    let ok_token = neo_check::CancelToken::new();
    let checked = neo_check::check_program_cancellable(&prog, &CheckOptions::default(), ok_token)
        .expect("expected Some(CheckedProgram) when uncancelled");
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);

    // Pre-cancelled token returns None immediately.
    let cancelled = neo_check::CancelToken::new();
    cancelled.cancel();
    assert!(
        neo_check::check_program_cancellable(&prog, &CheckOptions::default(), cancelled).is_none()
    );
}

#[test]
fn diagnostics_include_sample_parameter_values_for_symbolic_failures() {
    // 1. UInt underflow (`len - 1` when `len: UInt`): uniquely fails at `len = 0`, omitting unrelated `T`.
    let underflow = check_single(
        r#"
module Last(T: LogicType, len: UInt, t: Timing) {
  input data(t): Array(T, len);
  output last(t): T;
} {
  assign last = data[len - 1];
}
"#,
    );
    let uf_diag = underflow
        .diagnostics
        .iter()
        .find(|d| d.code == "uint_underflow")
        .expect("expected uint_underflow diagnostic");
    assert_eq!(
        uf_diag.notes,
        vec!["for example, when `len = 0`".to_string()],
        "unexpected notes: {:?}",
        uf_diag.notes
    );

    // 2. Multi-parameter out-of-bounds bit-select with off-by-one `where` clause.
    let slice = check_single(
        r#"
module SliceHigh(w: UInt, lo: UInt, t: Timing)
where w >= 1, lo <= w {
  input x(t): Bits(w);
  output y(t): Bits(w - lo);
} {
  assign y = x{w - 1 : lo};
}
"#,
    );
    let oob = slice
        .diagnostics
        .iter()
        .find(|d| d.code == "select_out_of_bounds")
        .expect("expected select_out_of_bounds");
    assert!(
        oob.notes
            .iter()
            .any(|n| n.contains("for example, when") && n.contains("`w = ") && n.contains("`lo = ")),
        "expected sample values for both `w` and `lo`, got: {:?}",
        oob.notes
    );

    // 3. Generic `LogicType` `.width` mismatch on `castTo`.
    let cast = check_single(
        r#"
module Pack(T: LogicType, w: UInt, t: Timing) {
  input x(t): T;
  output y(t): Bits(w);
} {
  assign y = x.castTo(Bits(w));
}
"#,
    );
    let cast_diag = cast
        .diagnostics
        .iter()
        .find(|d| d.code == "type_mismatch")
        .expect("expected type_mismatch on castTo");
    assert!(
        cast_diag
            .notes
            .iter()
            .any(|n| n.contains("`T.width = ") && n.contains("`w = ")),
        "expected sample values for `T.width` and `w`, got: {:?}",
        cast_diag.notes
    );

    // 4. Symbolic timing mismatch (`t + stages` vs `t + 1`).
    let timing = check_single(
        r#"
module Pipe(stages: UInt, t: Timing) {
  input x(t): Int(32);
  output y(t + stages): Int(32);
} {
  assign y = Reg(x);
}
"#,
    );
    let timing_diag = timing
        .diagnostics
        .iter()
        .find(|d| d.code == "timing_mismatch")
        .expect("expected timing_mismatch");
    assert!(
        timing_diag
            .notes
            .iter()
            .any(|n| n.contains("for example, when `stages = ")),
        "expected sample value for `stages`, got: {:?}",
        timing_diag.notes
    );

    // 5. Symbolic `multi_assignment` overlap (`arr[i]` and `arr[j]`).
    let multi = check_single(
        r#"
module WriteArr(n: UInt, i: UInt, j: UInt, t: Timing)
where i < n, j < n {
  input a(t): Bits(8);
  input b(t): Bits(8);
  output arr(t): Array(Bits(8), n);
} {
  assign arr[i] = a;
  assign arr[j] = b;
}
"#,
    );
    let multi_diag = multi
        .diagnostics
        .iter()
        .find(|d| d.code == "multi_assignment")
        .expect("expected multi_assignment");
    assert!(
        multi_diag
            .notes
            .iter()
            .any(|n| n.contains("`i = ") && n.contains("`j = ")),
        "expected sample values for `i` and `j`, got: {:?}",
        multi_diag.notes
    );

    // 6. Symbolic `where` invariant failure at instantiation site.
    let inv = check_single(
        r#"
module Alu(w: UInt, t: Timing)
where w >= 4 {
  input x(t): Bits(w);
  output y(t): Bits(w);
} {
  assign y = x;
}

module Caller(w: UInt, t: Timing) {
  input x(t): Bits(w);
  output y(t): Bits(w);
} {
  mod a = Alu(w, t);
  assign a.x = x;
  assign y = a.y;
}
"#,
    );
    let inv_diag = inv
        .diagnostics
        .iter()
        .find(|d| d.code == "argument_invariant_error")
        .expect("expected argument_invariant_error");
    assert!(
        inv_diag
            .notes
            .iter()
            .any(|n| n.contains("for example, when `w = ")),
        "expected sample value for `w`, got: {:?}",
        inv_diag.notes
    );

    // 7. Compile-time `Bool` parameter counterexample (`empty = true`).
    let bool_ce = check_single(
        r#"
module Flagged(empty: Bool, t: Timing) {
  input x(t): Bits(8);
  output y(t): Bits(1);
} {
  let n = if empty { 0 } else { 8 };
  assign y = x{n - 1 : 0};
}
"#,
    );
    let bool_diag = bool_ce
        .diagnostics
        .iter()
        .find(|d| d.code == "uint_underflow")
        .expect("expected uint_underflow for Bool param");
    assert_eq!(
        bool_diag.notes,
        vec!["for example, when `empty = true`".to_string()],
        "unexpected notes: {:?}",
        bool_diag.notes
    );

    // 8. Purely concrete failure inside a parameterized module must NOT emit unrelated parameter notes.
    let concrete = check_single(
        r#"
module Concrete(w: UInt, t: Timing) {
  input a(t): Bits(8);
  output b(t): Bits(4);
} {
  assign b = a;
}
"#,
    );
    let concrete_diag = concrete
        .diagnostics
        .iter()
        .find(|d| d.code == "type_mismatch")
        .expect("expected concrete type_mismatch");
    assert!(
        concrete_diag.notes.is_empty(),
        "concrete mismatch must not attach unrelated parameter notes, got: {:?}",
        concrete_diag.notes
    );
}
#[test]
fn connect_rejects_interfaces_in_different_clock_domains() {
    // `Decoupled(T, c)` fields are `Dynamic(c)`, so an instance on `clk_b` can't be
    // connected to the parent's `clk_a` interfaces.
    let checked = check_single(
        r#"
module Inc(t: Timing) {
  consumes in: Decoupled(Int(8), t.clock);
  provides out: Decoupled(Int(8), t.clock);
} {
  assign in.ready = out.ready;
  comb {
    out.req = match in.req {
      Valid(x) => .Valid(x + 1#8),
      Invalid => .Invalid,
    };
  }
}

module Wrap(clk_a: Clock, clk_b: Clock) {
  consumes in: Decoupled(Int(8), clk_a);
  provides out: Decoupled(Int(8), clk_a);
} {
  mod i = Inc(Dynamic(clk_b));
  connect(i.in, in);
  connect(i.out, out);
}
"#,
    );
    assert_eq!(
        error_codes(&checked),
        vec!["clock_domain_mismatch", "clock_domain_mismatch"],
        "got: {:?}",
        checked.diagnostics
    );
    assert!(
        warning_codes(&checked).is_empty(),
        "a rejected connect should still mark fields as driven, got: {:?}",
        checked.diagnostics
    );
}

// =============================================================================
// Explicit clocks (design/clocks-and-resets.md, phase 1)
// =============================================================================

#[test]
fn clock_diagnostics_name_the_clocks_involved() {
    let checked = check_single(
        r#"
module Cross(slow: Clock, fast: Clock) {
  input x(Dynamic(fast)): Bits(8);
  input d(Dynamic(slow)): Bits(8);
  output reg y(Dynamic(slow)): Bits(8);
  output reg z(Dynamic(fast)): Bits(8);
  output r(Dynamic(slow)): Bits(8);
} {
  seq slow {
    y = x;
  }
  seq fast {
    z = d;
  }
  assign r = Reg(x);
}
"#,
    );
    let msgs: Vec<&str> = checked.diagnostics.iter().map(|d| d.message.as_str()).collect();
    for expected in [
        "Cannot read signal in clock domain `fast` inside `seq` block clocked by `slow`.",
        "Cannot read signal in clock domain `slow` inside `seq` block clocked by `fast`.",
        "Clock domain mismatch: target expects clock domain `slow`, but source is in clock domain `fast`.",
    ] {
        assert!(msgs.contains(&expected), "missing {expected:?} in {msgs:#?}");
    }
    assert!(
        msgs.iter().all(|m| !m.contains("default")),
        "no diagnostic may mention a default clock: {msgs:#?}"
    );
}

#[test]
fn timing_parameters_have_independent_clocks_unless_where_relates_them() {
    // Without a `where` clause, two timing parameters are in different clock domains.
    let unrelated = check_single(
        r#"
module Pair(ta: Timing, tb: Timing) {
  input a(ta): Int(8);
  output reg y(ta + 1): Int(8);
} {
  seq tb.clock { y = a; }
}
"#,
    );
    assert!(
        error_codes(&unrelated).contains(&"seq_block_clock_mismatch"),
        "got: {:?}",
        unrelated.diagnostics
    );
    assert!(
        error_codes(&unrelated).contains(&"clock_domain_mismatch"),
        "got: {:?}",
        unrelated.diagnostics
    );

    // `where tb.clock == ta.clock` makes them one clock, checked at each instantiation.
    let related = r#"
module Pair(ta: Timing, tb: Timing)
where tb.clock == ta.clock {
  input a(ta): Int(8);
  input b(tb): Int(8);
  output reg y(ta + 1): Int(8);
  output z(Dynamic(ta.clock)): Int(8);
} {
  seq tb.clock { y = a; }
  assign z = b;
}
"#;
    let ok = check_single(&format!(
        r#"{related}
module Top(clk: Clock) {{
  input a(Dynamic(clk)): Int(8);
}} {{
  mod p = Pair(Dynamic(clk), Dynamic(clk));
  assign p.a = a;
  assign p.b = a;
}}
"#
    ));
    assert!(ok.diagnostics.is_empty(), "got: {:?}", ok.diagnostics);

    let bad = check_single(&format!(
        r#"{related}
module Top(clk_a: Clock, clk_b: Clock) {{
  input a(Dynamic(clk_a)): Int(8);
  input b(Dynamic(clk_b)): Int(8);
}} {{
  mod p = Pair(Dynamic(clk_a), Dynamic(clk_b));
  assign p.a = a;
  assign p.b = b;
}}
"#
    ));
    assert_eq!(
        error_codes(&bad),
        vec!["argument_invariant_error"],
        "got: {:?}",
        bad.diagnostics
    );

    // Timing arguments on different clocks are fine when the module doesn't relate them.
    let split = check_single(
        r#"
module Pair(ta: Timing, tb: Timing) {
  input a(ta): Bits(8);
  input b(tb): Bits(8);
} {}

module Top(clk_a: Clock, clk_b: Clock) {} {
  mod p = Pair(Dynamic(clk_a), Dynamic(clk_b));
  assign p.a = "00000000";
  assign p.b = "00000000";
}
"#,
    );
    assert!(split.diagnostics.is_empty(), "got: {:?}", split.diagnostics);
}

#[test]
fn submodule_ports_take_the_clock_of_each_timing_argument() {
    const SUB: &str = r#"
module Sub(t: Timing) {
  input x(t): Bits(8);
  output y(t + 1): Bits(8);
} {
  assign y = Reg(x);
}
"#;
    let ok = check_single(&format!(
        r#"{SUB}
module Top(clk_a: Clock) {{
  input a(Dynamic(clk_a)): Bits(8);
  output o(Dynamic(clk_a)): Bits(8);
}} {{
  mod s = Sub(Dynamic(clk_a));
  assign s.x = a;
  assign o = s.y;
}}
"#
    ));
    assert!(ok.diagnostics.is_empty(), "got: {:?}", ok.diagnostics);

    let cross = check_single(&format!(
        r#"{SUB}
module Top(clk_a: Clock, clk_b: Clock) {{
  input b(Dynamic(clk_b)): Bits(8);
}} {{
  mod s = Sub(Dynamic(clk_a));
  assign s.x = b;
}}
"#
    ));
    assert!(
        error_codes(&cross).contains(&"clock_domain_mismatch"),
        "got: {:?}",
        cross.diagnostics
    );
}

#[test]
fn removed_default_clock_forms_are_errors() {
    let checked = check_single(
        r#"
module NoClocks(t: Timing) {
  input clk: Clock;
  input a(t): Bits(1);
  output y(Dynamic(t.clock)): Bits(1);
  provides p: Decoupled(Bits(1));
} {
  let t2 = Timing();
  let d = Dynamic();
  assign y = Reg(0#1);
}
"#,
    );
    let codes = error_codes(&checked);
    assert!(codes.contains(&"clock_not_logic_type"), "{codes:?}");
    assert_eq!(
        codes.iter().filter(|&&c| c == "missing_clock").count(),
        3,
        "Timing(), Dynamic(), Decoupled(T) each need a clock: {:?}",
        checked.diagnostics
    );
    assert!(codes.contains(&"reg_of_constant"), "{codes:?}");
}

#[test]
fn clock_values_are_compile_time_only() {
    let checked = check_single(
        r#"
module M(clk: Clock, t: Timing) {
  input a(t): Bits(1);
  output y(t): Bits(1);
} {
  seq a { }
  assign y = clk;
  let d = Dynamic(t);
}
"#,
    );
    let codes = error_codes(&checked);
    assert!(
        codes.iter().filter(|&&c| c == "invalid_clock").count() >= 2,
        "`seq a` and `Dynamic(t)` need Clocks: {:?}",
        checked.diagnostics
    );
    assert!(codes.contains(&"type_mismatch"), "{:?}", checked.diagnostics);
}

#[test]
fn generated_clock_port_names_must_not_collide_with_user_ports() {
    let checked = check_single(
        r#"
module M(t: Timing, clk: Clock) {
  input t_clk(t): Bits(1);
  input clk_x(t): Bits(1);
} {}
"#,
    );
    let collisions: Vec<_> = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "clock_port_collision")
        .collect();
    assert_eq!(collisions.len(), 1, "got: {:?}", checked.diagnostics);
    assert!(
        collisions[0].message.contains("generated clock port for `t.clock`"),
        "{}",
        collisions[0].message
    );
}

#[test]
fn hir_records_clock_ports_and_shared_where_clocks() {
    let checked = check_single(
        r#"
module M(clk: Clock, ta: Timing, n: UInt, tb: Timing, tc: Timing)
where tb.clock == ta.clock, tc.clock == clk {
  input a(ta): Bits(1);
} {}
"#,
    );
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let ports = checked
        .hir
        .module_clocks
        .values()
        .next()
        .expect("module clocks recorded");
    let summary: Vec<(&str, &str, &str)> = ports
        .iter()
        .map(|p| (p.param.as_str(), p.canonical_param.as_str(), p.port.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("clk", "clk", "clk"),
            ("ta", "ta", "ta_clk"),
            ("tb", "ta", "ta_clk"),
            ("tc", "clk", "clk"),
        ]
    );
}

// =============================================================================
// Registers and resets (design/clocks-and-resets.md, phase 2)
// =============================================================================

#[test]
fn only_registers_are_assigned_in_seq_and_only_in_seq() {
    let checked = check_single(
        r#"
module Sub(t: Timing) {
  input x(t + 1): Bits(1);
} {}

module M(t: Timing) {
  input a(t): Bits(1);
  output y(t + 1): Bits(1);
  output reg z(t + 1): Bits(1);
} {
  logic w(t + 1): Bits(1);
  reg r(t + 1): Bits(1);
  reg k: Bits(1);
  mod s = Sub(t);
  seq t.clock {
    logic tmp(t): Bits(1) = a;
    w = tmp;
    y = a;
    s.x = a;
    r = a;
  }
  assign z = a;
  comb {
    reg inner(t): Bits(1);
  }
}
"#,
    );
    let codes = error_codes(&checked);
    assert_eq!(
        codes.iter().filter(|&&c| c == "seq_assigns_non_register").count(),
        3,
        "logic, plain output, and submodule port: {:?}",
        checked.diagnostics
    );
    assert!(codes.contains(&"reg_assigned_outside_seq"), "{codes:?}");
    assert!(codes.contains(&"reg_without_clock"), "{codes:?}");
    assert!(codes.contains(&"reg_in_block"), "{codes:?}");
    let msgs: Vec<&str> = checked.diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert!(
        msgs.iter().any(|m| m.contains("Declare it `reg w(...)`")),
        "{msgs:#?}"
    );
    assert!(
        msgs.iter().any(|m| m.contains("Declare it `output reg y(...)`")),
        "{msgs:#?}"
    );
}

#[test]
fn reset_values_and_reset_variants_are_validated() {
    let checked = check_single(
        r#"
union Bad {
  @reset A(Bits(2)),
  @reset B,
}

struct Pair {
  a: Bits(4),
  b: Bits(4),
}

module M(clk: Clock) {
  input x(Dynamic(clk)): Bits(4);
} {
  reg ok_zero(Dynamic(clk)): Pair = 0;
  reg ok_lit(Dynamic(clk)): Bits(4) = "1010";
  reg bad_ty(Dynamic(clk)): Bits(4) = 0#8;
  reg bad_dyn(Dynamic(clk)): Bits(4) = x;
  reg nr(Dynamic(clk)): Bits(4) noreset;
  seq clk {
    ok_zero = Pair.{a: x, b: x};
    ok_lit = x;
    bad_ty = x;
    bad_dyn = x;
    nr = x;
  }
}
"#,
    );
    let codes = error_codes(&checked);
    assert!(codes.contains(&"reset_variant_with_payload"), "{codes:?}");
    assert!(codes.contains(&"duplicate_reset_variant"), "{codes:?}");
    assert!(codes.contains(&"reset_value_not_constant"), "{codes:?}");
    assert!(codes.contains(&"type_mismatch"), "{codes:?}");
    assert_eq!(codes.len(), 4, "{:?}", checked.diagnostics);
}

#[test]
fn registers_holding_state_need_a_reset_decision() {
    let checked = check_single(
        r#"
enum St { Idle = 0, Run = 1 }
union NoDefault { A, B(Bits(2)) }
union WithDefault { @reset Empty, Full(Bits(2)) }
struct Holder { s: St, x: Bits(2) }
union Nested { @reset None, Some(St) }

module M(clk: Clock) {
  input go(Dynamic(clk)): Bits(1);
} {
  reg st(Dynamic(clk)): St;
  reg nd(Dynamic(clk)): NoDefault;
  reg h(Dynamic(clk)): Holder;
  reg ok_default(Dynamic(clk)): WithDefault;
  reg ok_opt(Dynamic(clk)): Option(St);
  reg ok_nested(Dynamic(clk)): Nested;
  reg ok_value(Dynamic(clk)): St = .Idle;
  reg ok_noreset(Dynamic(clk)): St noreset;
  seq clk {
    st = .Run;
    nd = .A;
    h = Holder.{s: .Run, x: "00"};
    ok_default = .Empty;
    ok_opt = .Invalid;
    ok_nested = .None;
    ok_value = .Run;
    ok_noreset = .Run;
  }
}
"#,
    );
    let flagged: Vec<&str> = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "unreset_state_register")
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(flagged.len(), 3, "{:#?}", checked.diagnostics);
    assert!(flagged.iter().any(|m| m.starts_with("`st` holds the enum `St`")), "{flagged:#?}");
    assert!(flagged.iter().any(|m| m.starts_with("`nd` holds the union `NoDefault`")), "{flagged:#?}");
    assert!(flagged.iter().any(|m| m.starts_with("`h` holds the enum `St`")), "{flagged:#?}");
}

#[test]
fn registers_reaching_control_decisions_need_a_reset_decision() {
    let checked = check_single(
        r#"
module M(clk: Clock) {
  input d(Dynamic(clk)): Bits(4);
  output o1(Dynamic(clk)): Bits(4);
  output o2(Dynamic(clk)): Bits(4);
  output o3(Dynamic(clk)): Bits(4);
  output o4(Dynamic(clk)): Bits(4);
} {
  reg c_if(Dynamic(clk)): Bits(1);
  reg c_tern(Dynamic(clk)): Bits(1);
  reg c_case(Dynamic(clk)): Bits(2);
  reg via_wire(Dynamic(clk)): Bits(1);
  reg via_reg(Dynamic(clk)): Bits(1);
  reg hop(Dynamic(clk)): Bits(1);
  reg datapath(Dynamic(clk)): Bits(4);
  reg ok_noreset(Dynamic(clk)): Bits(1) noreset;
  reg ok_value(Dynamic(clk)): Bits(1) = 0;
  logic w(Dynamic(clk)): Bits(1) = via_wire;
  seq clk {
    c_if = d{0};
    c_tern = d{1};
    c_case = d{1:0};
    via_wire = d{2};
    via_reg = d{3};
    hop = via_reg;
    datapath = d;
    ok_noreset = d{0};
    ok_value = d{0};
  }
  comb {
    if c_if { o1 = datapath; } else { o1 = d; }
    if w { o2 = d; } else { o2 = datapath; }
    if hop && ok_noreset && ok_value { o3 = d; } else { o3 = d; }
    o4 = case c_case { 0#2 => d, _ => datapath };
  }
  assign o4 = c_tern ? d : d;
}
"#,
    );
    let flagged: Vec<String> = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "unreset_control_register")
        .map(|d| d.message.clone())
        .collect();
    for name in ["c_if", "c_tern", "c_case", "via_wire", "via_reg", "hop"] {
        assert!(
            flagged.iter().any(|m| m.starts_with(&format!("`{name}` controls"))),
            "expected `{name}` to be flagged: {flagged:#?}"
        );
    }
    assert_eq!(flagged.len(), 6, "{flagged:#?}");
    assert!(
        flagged
            .iter()
            .any(|m| m.starts_with("`c_tern` controls the `?:` condition on line")),
        "{flagged:#?}"
    );
}

#[test]
fn match_payload_reads_are_guarded_but_payload_sources_are_followed() {
    // `stage` resets to `.Invalid` by default, so reading `x.op` through the match is guarded
    // (§6.4). But the payload was written from `raw`, which isn't reset: `raw` reaches the
    // decision through `stage`'s payload.
    let checked = check_single(
        r#"
struct Insn { op: Bits(2), arg: Bits(6) }

module Decode(clk: Clock) {
  input in(Dynamic(clk)): Option(Insn);
  input raw_in(Dynamic(clk)): Insn;
  output y(Dynamic(clk)): Bits(6);
  output z(Dynamic(clk)): Bits(6);
} {
  reg stage(Dynamic(clk)): Option(Insn);
  reg stage2(Dynamic(clk)): Option(Insn);
  reg raw(Dynamic(clk)): Insn;
  reg arg_only(Dynamic(clk)): Bits(6);
  seq clk {
    stage = in;
    raw = raw_in;
    arg_only = raw_in.arg;
    stage2 = .Valid(Insn.{op: raw.op, arg: arg_only});
  }
  comb {
    y = match stage {
      Valid(x) => case x.op { 0#2 => x.arg, _ => "000000" },
      Invalid => "000000",
    };
    z = match stage2 {
      Valid(x) => case x.op { 0#2 => x.arg, _ => "000000" },
      Invalid => "000000",
    };
  }
}
"#,
    );
    let flagged: Vec<&str> = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "unreset_control_register")
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(flagged.len(), 2, "{:#?}", checked.diagnostics);
    assert!(flagged.iter().any(|m| m.starts_with("`raw` controls the `case`")), "{flagged:#?}");
    assert!(flagged.iter().any(|m| m.starts_with("`arg_only` controls the `case`")), "{flagged:#?}");
}

#[test]
fn reg_builtin_takes_reset_arguments_and_follows_reset_rules() {
    let checked = check_single(
        r#"
module M(t: Timing) {
  input a(t): Bits(1);
  output y(t + 1): Bits(1);
  output z(t + 1): Bits(1);
  output w(t + 1): Bits(1);
} {
  assign y = Reg(a, reset: 0) ? 1 : 0;
  assign z = Reg(a, noreset) ? 1 : 0;
  assign w = Reg(a) ? 1 : 0;
}
"#,
    );
    let codes = error_codes(&checked);
    assert_eq!(codes, vec!["unreset_control_register"], "{:?}", checked.diagnostics);
    assert!(
        checked.diagnostics[0].message.starts_with("`Reg(...)` controls the `?:` condition"),
        "{:?}",
        checked.diagnostics
    );

    let bad_args = check_single(
        r#"
module M(t: Timing) {
  input a(t): Bits(1);
  output y(t + 1): Bits(1);
} {
  assign y = Reg(a, reset: 0, noreset);
}
"#,
    );
    assert!(error_codes(&bad_args).contains(&"invalid_reg_argument"), "{:?}", bad_args.diagnostics);
}

#[test]
fn resets_are_declared_on_top_clocks_and_required_with_has_reset() {
    let checked = check_single(
        r#"
module NeedsReset(clk: Clock)
where clk.hasReset {
  input d(Dynamic(clk)): Bits(1);
  output reg q(Dynamic(clk)): Bits(1) = 0;
} {
  seq clk { q = d; }
}

module NotTop(clk: Clock(reset: sync)) {} {}

@top
module Top(
  a: Clock(reset: async, active: low),
  b: Clock,
  c: Clock(reset: maybe),
) {
  input da(Dynamic(a)): Bits(1);
  input db(Dynamic(b)): Bits(1);
} {
  mod ok = NeedsReset(a);
  mod bad = NeedsReset(b);
  assign ok.d = da;
  assign bad.d = db;
}
"#,
    );
    let codes = error_codes(&checked);
    assert!(codes.contains(&"reset_on_non_top_clock"), "{codes:?}");
    assert!(codes.contains(&"invalid_clock_argument"), "{codes:?}");
    assert_eq!(
        codes.iter().filter(|&&c| c == "argument_invariant_error").count(),
        1,
        "only the instance on the reset-less clock fails `hasReset`: {:?}",
        checked.diagnostics
    );
}

#[test]
fn generated_reset_port_names_must_not_collide() {
    let checked = check_single(
        r#"
module M(clk: Clock) {
  input clk_rst: Bits(1);
} {}

@top
module T(a: Clock(reset: sync, active: low), b: Clock) {
  input a_rst_n: Bits(1);
  input b_rst: Bits(1);
} {}
"#,
    );
    let n = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "clock_port_collision")
        .count();
    assert_eq!(n, 2, "`clk_rst` and `a_rst_n` collide; `b` has no reset: {:?}", checked.diagnostics);
}

#[test]
fn clock_equality_propagates_has_reset_and_rejects_contradictions() {
    let ok = check_single(
        r#"
module NeedsReset(clk: Clock)
where clk.hasReset {
  input d(Dynamic(clk)): Bits(1);
  output reg q(Dynamic(clk)): Bits(1) = 0;
} {
  seq clk { q = d; }
}

module Shared(a: Clock, b: Clock)
where b == a && b.hasReset {
  input da(Dynamic(a)): Bits(1);
  input db(Dynamic(b)): Bits(1);
  output qa(Dynamic(a)): Bits(1);
  output qb(Dynamic(b)): Bits(1);
} {
  mod ma = NeedsReset(a);
  mod mb = NeedsReset(b);
  assign {
    ma.d = da;
    mb.d = db;
    qa = ma.q;
    qb = mb.q;
  }
}
"#,
    );
    assert!(
        ok.diagnostics.is_empty(),
        "expected `b == a && b.hasReset` to imply `a.hasReset`, got: {:?}",
        ok.diagnostics
    );

    let bad_contra = check_single(
        r#"
module Contra(a: Clock, b: Clock)
where b == a && a.hasReset && !b.hasReset {} {}
"#,
    );
    assert!(
        error_codes(&bad_contra).contains(&"unsatisfiable_where_clause"),
        "expected contradictory hasReset on equal clocks to be unsat, got: {:?}",
        bad_contra.diagnostics
    );

    let bad_top = check_single(
        r#"
@top
module BadTop(a: Clock(reset: async), b: Clock)
where b == a {} {}
"#,
    );
    assert!(
        error_codes(&bad_top).contains(&"unsatisfiable_where_clause"),
        "expected @top equating reset and non-reset clocks to be unsat, got: {:?}",
        bad_top.diagnostics
    );
}

#[test]
fn generated_clock_and_reset_ports_collide_with_each_other() {
    let bad = check_single(
        r#"
module CollideClock(t: Timing, t_clk: Clock) {} {}
module CollideReset(clk: Clock, clk_rst: Clock) {} {}
"#,
    );
    let n = bad
        .diagnostics
        .iter()
        .filter(|d| d.code == "clock_port_collision")
        .count();
    assert_eq!(n, 2, "expected 2 clock_port_collision errors, got: {:?}", bad.diagnostics);

    let ok = check_single(
        r#"
module SharedClocks(ta: Timing, tb: Timing)
where tb.clock == ta.clock {} {}
"#,
    );
    assert!(ok.diagnostics.is_empty(), "shared clocks should not collide: {:?}", ok.diagnostics);
}

#[test]
fn ctrl_flow_reset_rules_handle_let_select_and_pipelined_structs() {
    // `let` bindings computing expressions from unreset regs / `Reg(...)` must still be flagged.
    let bad_let = check_single(
        r#"
module LetBypass(t: Timing) {
  input d(t): Int(8);
  input b(t): Bits(1);
  output y1(t + 1): Int(8);
  output y2(t + 1): Int(8);
} {
  reg r(t + 1): Int(8);
  seq t.clock { r = d; }
  comb {
    let is_zero = r == 0#8;
    y1 = if is_zero { 1#8 } else { 2#8 };
    let delayed = Reg(b);
    y2 = if delayed { 3#8 } else { 4#8 };
  }
}
"#,
    );
    let n_ctrl = bad_let
        .diagnostics
        .iter()
        .filter(|d| d.code == "unreset_control_register")
        .count();
    assert_eq!(
        n_ctrl, 2,
        "expected both `r` and `Reg(b)` through `let` to be flagged, got: {:?}",
        bad_let.diagnostics
    );

    // `arr.select(idx)` on `Array(Option(...))` and pipelined/self-holding structs with `@reset`
    // union fields must not produce false positives.
    let ok = check_single(
        r#"
struct Entry {
  req: Option(Bits(1)),
  data: Bits(8),
}

module SafePatterns(t: Timing) {
  input in_arr(t): Array(Option(Int(8)), 4);
  input idx(t + 1): Bits(2);
  input in_e(t): Entry;
  input stall(Dynamic(t.clock)): Bits(1);
  input in_dyn(Dynamic(t.clock)): Entry;
  output y_arr(t + 1): Int(8);
  output y_pipe(t + 2): Bits(8);
  output y_hold(Dynamic(t.clock)): Bits(8);
} {
  reg arr(t + 1): Array(Option(Int(8)), 4);
  reg s1(t + 1): Entry;
  reg s2(t + 2): Entry;
  reg held(Dynamic(t.clock)): Entry;
  seq t.clock {
    arr = in_arr;
    s1 = in_e;
    s2 = s1;
    if !stall {
      held = in_dyn;
    } else {
      held = held;
    };
  }
  comb {
    y_arr = match arr.select(idx) {
      Valid(v) => v,
      Invalid => 0#8,
    };
    y_pipe = match s2.req {
      Valid(v) => if v { 1#8 } else { 2#8 },
      Invalid => 0#8,
    };
    y_hold = match held.req {
      Valid(v) => if v { 3#8 } else { 4#8 },
      Invalid => 0#8,
    };
  }
}
"#,
    );
    assert!(
        ok.diagnostics.is_empty(),
        "expected safe select/pipeline/self-hold patterns to pass, got: {:?}",
        ok.diagnostics
    );

    // Packing an unreset struct field into `.Valid(...)` must still be flagged.
    let bad_payload = check_single(
        r#"
struct Entry {
  req: Option(Bits(1)),
  flag: Bits(1),
}

module UnsafePayload(t: Timing) {
  input in_e(t): Entry;
  output y(t + 1): Bits(8);
} {
  reg s1(t + 1): Entry;
  reg s2(t + 1): Option(Bits(1));
  seq t.clock {
    s1 = in_e;
    s2 = .Valid(s1.flag);
  }
  comb {
    y = match s2 {
      Valid(v) => if v { 1#8 } else { 2#8 },
      Invalid => 0#8,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&bad_payload).contains(&"unreset_control_register"),
        "expected unreset `s1.flag` packed into `.Valid` to be flagged, got: {:?}",
        bad_payload.diagnostics
    );
}

#[test]
fn clock_dot_completion_and_register_implied_reset_hover() {
    let checked = check_single(
        r#"
union Req {
  @reset Idle,
  Go(Int(8)),
}

module M(clk: Clock) {
  input d(Dynamic(clk)): Req;
  input opt_in(Dynamic(clk)): Option(Int(8));
  output reg req_out(Dynamic(clk)): Req;
} {
  reg opt_reg(Dynamic(clk)): Option(Int(8));
  seq clk {
    req_out = d;
    opt_reg = opt_in;
  }
}
"#,
    );
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let has_clock_dot = checked.dot_targets.iter().any(|dt| {
        dt.members.iter().any(|m| m.label == "hasReset")
    });
    assert!(has_clock_dot, "expected `hasReset` dot completion on Clock parameter");
    let has_idle_hover = checked.hovers.iter().any(|h| {
        h.title.contains("output reg req_out") && h.detail.contains("resets to `.Idle`")
    });
    assert!(has_idle_hover, "expected implied `.Idle` reset in output reg hover: {:?}", checked.hovers);
    let has_invalid_hover = checked.hovers.iter().any(|h| {
        h.title.contains("reg opt_reg") && h.detail.contains("resets to `.Invalid`")
    });
    assert!(has_invalid_hover, "expected implied `.Invalid` reset in reg hover: {:?}", checked.hovers);
}

#[test]
fn reg_cycles_advances_timing_by_cycles() {
    let ok = check_single(
        r#"
module M(n: UInt, t: Timing, clk: Clock) where n >= 1 {
  input a(t): Int(8);
  input d(Dynamic(clk)): Int(8);
  output two(t + 2): Int(8);
  output many(t + n): Int(8);
  output more(t + n + 1): Int(8);
  output rst(t + 3): Int(8);
  output dy(Dynamic(clk)): Int(8);
} {
  assign two = Reg(a, cycles: 2);
  assign many = Reg(a, cycles: n);
  assign more = Reg(Reg(a, cycles: n));
  assign rst = Reg(a, reset: 0#8, cycles: 3);
  assign dy = Reg(d, cycles: 2);
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    for (arg, code) in [
        ("cycles: 2", "timing_mismatch"),
        ("cycles: 0", "argument_invariant_error"),
        ("cycles: n", "argument_invariant_error"),
        ("cycles: a", "type_mismatch"),
        ("cycles: 1, cycles: 1", "invalid_reg_argument"),
        ("2", "invalid_reg_argument"),
    ] {
        let bad = check_single(&format!(
            "module M(n: UInt, t: Timing) {{ input a(t): Int(8); output y(t + 1): Int(8); }} {{ assign y = Reg(a, {arg}); }}"
        ));
        assert_eq!(error_codes(&bad), vec![code], "{arg}: {:?}", bad.diagnostics);
    }
}

#[test]
fn for_loop_valid_patterns_and_range_values() {
    let ok = check_single(
        r#"
module ForValid(n: UInt, m: UInt, k: UInt, flag: Bool, clk: Clock, t: Timing)
where n >= 1, m >= 1 {
  input inp(t): Array(Bits(8), n);
  input mat(t): Array(Array(Bits(8), n), m);
  input dyn_in(Dynamic(clk)): Array(Int(8), n);
  output out1(t): Array(Bits(8), n);
  output out2(t): Array(Bits(8), n);
  output out3(t): Array(Bits(8), n);
  output flat(t): Array(Bits(8), m * n);
  output packed(t): Bits(8 * n);
  output first(t): Bits(8);
  output rest(t): Array(Bits(8), n);
  output empty_ok(t): Bits(8);
  output reg regs(Dynamic(clk)): Array(Int(8), n);
} {
  let r = 0..n;
  for i in r {
    assign out1[i] = inp[i];
  }

  // Post-loop disjointness: `0..n-1` followed by `n - 1`.
  for i in 0..n - 1 {
    assign out2[i] = inp[i];
  }
  assign out2[n - 1] = inp[n - 1];

  // Inclusive range + conditional Range value joined via `if`.
  let cond_range = if flag { 0..=n - 1 } else { 0..n };
  assign {
    for i in cond_range {
      out3[i] = inp[i];
    }
  }

  // Nested 2D loops.
  for i in 0..m {
    for j in 0..n {
      assign flat[i * n + j] = mat[i][j];
    }
  }

  // Symbolic bit-slice loop.
  for i in 0..n {
    assign packed{8 * i + 7 : 8 * i} = inp[i];
  }

  // Guarded conditional assignment inside a loop (`first` only assigned when `i == 0`).
  for i in 0..n {
    if i == 0 {
      assign first = inp[0];
    } else {
      assign rest[i] = inp[i];
    }
  }
  assign rest[0] = inp[0];

  // Empty loops (0..0 and 0..k where k can be 0) must not conflict or collapse Z3.
  for i in 0..0 {
    assign empty_ok = inp[0];
  }
  assign empty_ok = inp[0];

  // `for` inside `seq`.
  seq clk {
    for i in 0..n {
      regs[i] = dyn_in[i];
    }
  }
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);
}

#[test]
fn for_loop_cross_iteration_and_post_loop_conflicts_rejected() {
    // 1. Scalar assigned in loop with N >= 2 -> multi_assignment with counterexample `i`, `i'`.
    let scalar_dup = check_single(
        r#"
module BadScalar(n: UInt, t: Timing) where n >= 2 {
  input inp(t): Array(Bits(8), n);
  output x(t): Bits(8);
} {
  for i in 0..n {
    assign x = inp[i];
  }
}
"#,
    );
    assert_eq!(error_codes(&scalar_dup), vec!["multi_assignment"]);
    assert!(
        scalar_dup.diagnostics[0]
            .notes
            .iter()
            .any(|note| note.contains("i =") && note.contains("i' =")),
        "expected counterexample with `i` and `i'`: {:?}",
        scalar_dup.diagnostics
    );

    // 2. Adjacent indices `arr[i]` and `arr[i + 1]` overlap across iterations.
    let adj_dup = check_single(
        r#"
module BadAdj(n: UInt, t: Timing) where n >= 2 {
  input inp(t): Array(Bits(8), n);
  output arr(t): Array(Bits(8), n + 1);
} {
  for i in 0..n {
    assign arr[i] = inp[i];
    assign arr[i + 1] = inp[i];
  }
}
"#,
    );
    assert_eq!(error_codes(&adj_dup), vec!["multi_assignment"]);

    // 3. Nested loop collision when stride `k` can be < `n`.
    let nested_dup = check_single(
        r#"
module BadNested(m: UInt, n: UInt, k: UInt, t: Timing) where m >= 2, n >= 2, k >= 1 {
  input inp(t): Bits(8);
  output arr(t): Array(Bits(8), m * k + n);
} {
  for i in 0..m {
    for j in 0..n {
      assign arr[i * k + j] = inp;
    }
  }
}
"#,
    );
    assert!(error_codes(&nested_dup).contains(&"multi_assignment"));

    // 4. Overlapping bit-slice loop `packed{i + 1 : i}`.
    let bit_dup = check_single(
        r#"
module BadBits(n: UInt, t: Timing) where n >= 2 {
  input inp(t): Bits(2);
  output packed(t): Bits(n + 1);
} {
  for i in 0..n {
    assign packed{i + 1 : i} = inp;
  }
}
"#,
    );
    assert_eq!(error_codes(&bit_dup), vec!["multi_assignment"]);

    // 5. Inclusive `0..=n` out of bounds on array of length `n`.
    let oob = check_single(
        r#"
module BadOob(n: UInt, t: Timing) where n >= 1 {
  input inp(t): Array(Bits(8), n);
  output out(t): Array(Bits(8), n);
} {
  for i in 0..=n {
    assign out[i] = inp[i];
  }
}
"#,
    );
    assert!(
        error_codes(&oob).contains(&"index_out_of_bounds"),
        "{:?}",
        oob.diagnostics
    );

    // 6. Post-loop conflict against earlier loop assignment.
    let post_dup = check_single(
        r#"
module BadPost(n: UInt, t: Timing) where n >= 1 {
  input inp(t): Array(Bits(8), n);
  output out(t): Array(Bits(8), n);
} {
  for i in 0..n {
    assign out[i] = inp[i];
  }
  assign out[0] = inp[0];
}
"#,
    );
    assert_eq!(error_codes(&post_dup), vec!["multi_assignment"]);

    // 7. Empty `0..0` loop must not make solver UNSAT (subsequent OOB still caught) and
    //    must not suppress `undriven_output` error.
    let empty_sound = check_single(
        r#"
module EmptySound(n: UInt, t: Timing) {
  input inp(t): Array(Bits(8), n);
  output a(t): Bits(8);
  output b(t): Bits(8);
} {
  for i in 0..0 {
    assign a = 0#8;
  }
  assign b = inp[0];
}
"#,
    );
    assert!(error_codes(&empty_sound).contains(&"index_out_of_bounds"));
    assert!(
        error_codes(&empty_sound).contains(&"undriven_output"),
        "empty 0..0 loop must not mark `a` as driven: {:?}",
        empty_sound.diagnostics
    );
}

#[test]
fn for_loop_comb_rbw_and_branch_consistency() {
    // Forward ripple chain + matching branches + split range + compile-time `if` in `comb`.
    let ok = check_single(
        r#"
module CombForOk(n: UInt, t: Timing) where n >= 1 {
  input sel(t): Bits(1);
  input cin(t): Bits(1);
  input p(t): Array(Bits(1), n);
  input a(t): Array(Bits(8), n);
  input b(t): Array(Bits(8), n);
  output cout(t): Bits(1);
  output out_same(t): Array(Bits(8), n);
  output out_split(t): Array(Bits(8), n);
  output stage_out(t): Array(Bits(8), n);
  output first_only(t): Bits(8);
} {
  logic carry(t): Array(Bits(1), n + 1);
  comb {
    carry[0] = cin;
    for i in 0..n {
      carry[i + 1] = carry[i] & p[i];
    }
    cout = carry[n];

    if sel {
      for i in 0..n {
        out_same[i] = a[i];
      }
    } else {
      for j in 0..n {
        out_same[j] = b[j];
      }
    }

    if sel {
      for i in 0..n - 1 {
        out_split[i] = a[i];
      }
      out_split[n - 1] = a[n - 1];
    } else {
      for j in 0..n {
        out_split[j] = b[j];
      }
    }

    for i in 0..n {
      if i == 0 {
        first_only = a[0];
        stage_out[0] = a[0];
      } else {
        stage_out[i] = stage_out[i - 1] ^ a[i];
      }
    }
  }
}
"#,
    );
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);

    // Backward chain in `comb` violates read-before-write across iterations.
    let bad_rbw = check_single(
        r#"
module CombForBack(n: UInt, t: Timing) where n >= 2 {
  input cin(t): Bits(1);
  output arr(t): Array(Bits(1), n + 1);
} {
  comb {
    arr[n] = cin;
    for i in 0..n {
      arr[i] = arr[i + 1];
    }
  }
}
"#,
    );
    assert!(
        error_codes(&bad_rbw).contains(&"comb_read_before_write"),
        "{:?}",
        bad_rbw.diagnostics
    );

    // Mismatched loop ranges across hardware `if`/`else` in `comb`.
    let bad_branch = check_single(
        r#"
module CombForMismatch(n: UInt, t: Timing) where n >= 1 {
  input sel(t): Bits(1);
  input a(t): Array(Bits(8), n);
  input b(t): Array(Bits(8), n);
  output out(t): Array(Bits(8), n);
} {
  comb {
    if sel {
      for i in 0..n - 1 {
        out[i] = a[i];
      }
    } else {
      for j in 0..n {
        out[j] = b[j];
      }
    }
  }
}
"#,
    );
    assert_eq!(
        error_codes(&bad_branch),
        vec!["inconsistent_conditional_assignments"]
    );
}

#[test]
fn for_loop_module_level_if_mod_inst_and_comb_cycles() {
    // Valid module-level `if`, submodule ripple chain, local logic chain, reverse assign chain, binary tree.
    let ok = check_single(
        r#"
module HalfAdder(t: Timing) {
  input a(t): Bits(1);
  input b(t): Bits(1);
  output sum(t): Bits(1);
  output cout(t): Bits(1);
} {
  assign sum = a ^ b;
  assign cout = a & b;
}

module ModLevelOk(n: UInt, flag: Bool, t: Timing) where n >= 1 {
  input a(t): Array(Bits(1), n);
  input cin(t): Bits(1);
  output sum(t): Array(Bits(1), n);
  output cout(t): Bits(1);
  output rev_out(t): Bits(1);
  output tree_root(t): Bits(1);
  output sel_out(t): Bits(1);
} {
  // Submodule chain inside module-level `for` loop (no false comb cycle, no undriven warnings).
  logic carry(t): Array(Bits(1), n + 1);
  assign carry[0] = cin;
  for i in 0..n {
    mod ha = HalfAdder(t);
    logic local_a(t): Bits(1) = a[i];
    assign ha.a = local_a;
    assign ha.b = carry[i];
    assign sum[i] = ha.sum;
    assign carry[i + 1] = ha.cout;
  }
  assign cout = carry[n];

  // Reverse concurrent assign chain (`a[i] = a[i + 1]` is acyclic).
  logic rev(t): Array(Bits(1), n + 1);
  assign rev[n] = cin;
  for i in 0..n {
    assign rev[i] = rev[i + 1] ^ a[i];
  }
  assign rev_out = rev[0];

  // Binary reduction tree (`node[i]` depends on `node[2*i]` and `node[2*i + 1]`).
  logic node(t): Array(Bits(1), 2 * n);
  assign node[0] = 0;
  for i in n..2 * n {
    assign node[i] = a[i - n];
  }
  for i in 1..n {
    assign node[i] = node[2 * i] ^ node[2 * i + 1];
  }
  assign tree_root = node[1];

  // Module-level compile-time `if`/`else`.
  if flag {
    assign sel_out = cout;
  } else {
    assign sel_out = rev_out;
  }
}
"#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    // Module-level `if` with hardware condition is rejected.
    let bad_if_hw = check_single(
        r#"
module BadModIf(t: Timing) {
  input sel(t): Bits(1);
  output y(t): Bits(1);
} {
  if sel {
    assign y = 1#1;
  } else {
    assign y = 0#1;
  }
}
"#,
    );
    assert!(error_codes(&bad_if_hw).contains(&"type_mismatch"));

    // Module-level `if` without `else` can leave the output partially assigned.
    let partial_if = check_single(
        r#"
module PartialModIf(flag: Bool, t: Timing) {
  output y(t): Bits(1);
} {
  if flag {
    assign y = 1#1;
  }
}
"#,
    );
    assert_eq!(error_codes(&partial_if), vec!["incomplete_assignment"]);

    // Cross-iteration ring cycle: `a[i] = a[(i + 1) % n]`.
    let ring = check_single(
        r#"
module RingCycle(n: UInt, t: Timing) where n >= 2 {
  output a(t): Array(Bits(1), n);
} {
  for i in 0..n {
    assign a[i] = a[(i + 1) % n];
  }
}
"#,
    );
    assert_eq!(error_codes(&ring), vec!["combinational_loop"]);

    // Cross-iteration swap cycle: `a[i] = a[1 - i]`.
    let swap_cycle = check_single(
        r#"
module SwapCycle(t: Timing) {
  output a(t): Array(Bits(1), 2);
} {
  for i in 0..2 {
    assign a[i] = a[1 - i];
  }
}
"#,
    );
    assert_eq!(error_codes(&swap_cycle), vec!["combinational_loop"]);

    // Submodule self-loop inside a `for` loop.
    let sub_cycle = check_single(
        r#"
module Pass(t: Timing) {
  input a(t): Bits(1);
  output y(t): Bits(1);
} {
  assign y = a;
}

module SubCycle(n: UInt, t: Timing) where n >= 1 {
  output out(t): Array(Bits(1), n);
} {
  for i in 0..n {
    mod p = Pass(t);
    assign p.a = p.y;
    assign out[i] = p.y;
  }
}
"#,
    );
    assert_eq!(error_codes(&sub_cycle), vec!["combinational_loop"]);
}

#[test]
fn io_and_interface_let_bindings_work_symbolically_and_reject_hw_signals() {
    let ok = check_single(
        r#"
interface StrbBus(w: UInt, t: Timing) {
  let strb_w = (w + 7) / 8;
  output data(t): Bits(w);
  output strb(t): Bits(strb_w);
}

module Mult(fast: Bool, t: Timing) {
  let latency = if fast { 2 } else { 5 };
  input a(t): Int(32);
  input b(t): Int(32);
  output out(t + latency): Int(32);
} {
  assign out = Reg(a * b, cycles: latency);
}

module MultiplyAdd(fast: Bool, t: Timing) {
  let latency = if fast { 2 } else { 5 };
  input a(t): Int(32);
  input b(t): Int(32);
  input c(t): Int(32);
  output out(t + latency + 1): Int(32);
  provides bus: StrbBus(32, t + latency + 1);
} {
  mod mult = Mult(fast, t);
  assign {
    mult.a = a;
    mult.b = b;
    out = Reg(mult.out + Reg(c, cycles: latency));
    bus.data = out;
    bus.strb = "1111";
  }
}
"#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    // Hardware signals are rejected in IO-block `let`.
    let hw_in_io_let = check_single(
        r#"
module Bad(t: Timing) {
  input a(t): Int(8);
  let b = a + 1#8;
  output out(t): Int(8);
} {
  assign out = a;
}
"#,
    );
    assert_eq!(error_codes(&hw_in_io_let), vec!["invalid_io_let"]);

    // Redeclaring an IO `let` in the module body is rejected.
    let dup = check_single(
        r#"
module Dup(w: UInt, t: Timing) {
  let half = w / 2;
  input a(t): Bits(w);
  output y(t): Bits(w);
} {
  let half = w;
  assign y = a;
}
"#,
    );
    assert_eq!(error_codes(&dup), vec!["duplicate_declaration"]);
}

#[test]
fn where_invariant_span_targets_sole_argument_or_full_call() {
    let src = r#"
module Single(w: UInt, clk: Clock)
where w >= 4, clk.hasReset {} {}

module Multi(x: UInt, y: UInt)
where x >= 1, y % x == 0 {} {}

@top
module Top(no_rst: Clock) {} {
  mod s = Single(2, no_rst);
  mod m = Multi(3, 8);
}
"#;
    let checked = check_single(src);
    let inv_diags: Vec<_> = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == "argument_invariant_error")
        .collect();
    assert_eq!(inv_diags.len(), 3, "{:?}", checked.diagnostics);

    let slice = |d: &neo_diag::Diagnostic| &src[d.span.start..d.span.end];
    assert_eq!(slice(inv_diags[0]), "2");
    assert_eq!(slice(inv_diags[1]), "no_rst");
    assert_eq!(slice(inv_diags[2]), "Multi(3, 8)");
}

#[test]
fn comb_branch_mismatch_highlights_missing_branch_and_names_signals() {
    // 1. Homepage Arbiter `match`: first arm forgets `b.ready`.
    let arbiter_src = r#"
module Arbiter(T: LogicType, clk: Clock) {
  consumes a: Decoupled(T, clk);
  consumes b: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  comb {
    match a.req {
      Valid(x) => {
        out.req = .Valid(x);
        a.ready = out.ready;
      },
      Invalid => {
        out.req = b.req;
        a.ready = 0;
        b.ready = out.ready;
      },
    }
  }
}
"#;
    let arbiter = check_single(arbiter_src);
    assert_eq!(arbiter.diagnostics.len(), 1, "{:?}", arbiter.diagnostics);
    let d = &arbiter.diagnostics[0];
    assert_eq!(d.code, "inconsistent_conditional_assignments");
    assert_eq!(&arbiter_src[d.span.start..d.span.end], "Valid(x)");
    assert_eq!(d.message, "`match` arm inside `comb` does not assign `b.ready`.");
    assert_eq!(d.related.len(), 1);
    assert_eq!(
        &arbiter_src[d.related[0].span.start..d.related[0].span.end],
        "b.ready"
    );
    assert_eq!(
        d.related[0].message,
        "`b.ready` is assigned in another arm here"
    );

    // 2. Multi-arm `case` where one arm misses two signals.
    let case_src = r#"
module CaseMulti(t: Timing) {
  input sel(t): Bits(2);
  output a(t): Bits(1);
  output b(t): Bits(1);
  output c(t): Bits(1);
} {
  comb {
    case sel {
      0#2 => { a = 1; b = 1; c = 1; },
      1#2 => { a = 0; },
      _ => { a = 0; b = 0; c = 0; },
    }
  }
}
"#;
    let case_res = check_single(case_src);
    assert_eq!(case_res.diagnostics.len(), 1, "{:?}", case_res.diagnostics);
    let d = &case_res.diagnostics[0];
    assert_eq!(d.code, "inconsistent_conditional_assignments");
    assert_eq!(&case_src[d.span.start..d.span.end], "1#2");
    assert_eq!(
        d.message,
        "`case` arm inside `comb` does not assign `b` and `c`."
    );
    assert_eq!(d.related.len(), 2);
    assert_eq!(&case_src[d.related[0].span.start..d.related[0].span.end], "b");
    assert_eq!(&case_src[d.related[1].span.start..d.related[1].span.end], "c");

    // 3. `if / else if / else`: missing signal in middle branch produces one error with no cascade.
    let elseif_src = r#"
module ElseIf(t: Timing) {
  input c1(t): Bits(1);
  input c2(t): Bits(1);
  output x(t): Bits(1);
  output y(t): Bits(1);
} {
  comb {
    if c1 {
      x = 1;
      y = 1;
    } else if c2 {
      x = 0;
    } else {
      x = 1;
      y = 0;
    }
  }
}
"#;
    let elseif_res = check_single(elseif_src);
    assert_eq!(elseif_res.diagnostics.len(), 1, "{:?}", elseif_res.diagnostics);
    let d = &elseif_res.diagnostics[0];
    assert_eq!(d.code, "inconsistent_conditional_assignments");
    assert_eq!(&elseif_src[d.span.start..d.span.end], "if c2");
    assert_eq!(d.message, "`if` branch inside `comb` does not assign `y`.");
    assert_eq!(d.related.len(), 1);
    assert_eq!(&elseif_src[d.related[0].span.start..d.related[0].span.end], "y");

    // 4. Both `if` and `else` miss each other's signals.
    let both_src = r#"
module BothMissing(t: Timing) {
  input sel(t): Bits(1);
  output a(t): Bits(1);
  output b(t): Bits(1);
} {
  comb {
    if sel {
      a = 1;
    } else {
      b = 0;
    }
  }
}
"#;
    let both_res = check_single(both_src);
    assert_eq!(both_res.diagnostics.len(), 2, "{:?}", both_res.diagnostics);
    assert_eq!(&both_src[both_res.diagnostics[0].span.start..both_res.diagnostics[0].span.end], "if sel");
    assert_eq!(both_res.diagnostics[0].message, "`if` branch inside `comb` does not assign `b`.");
    assert_eq!(&both_src[both_res.diagnostics[1].span.start..both_res.diagnostics[1].span.end], "else");
    assert_eq!(both_res.diagnostics[1].message, "`else` branch inside `comb` does not assign `a`.");

    // 5. `if` without `else` names the assigned signal and points to `if <cond>`.
    let latch_src = r#"
module Latch(t: Timing) {
  input sel(t): Bits(1);
  output out(t): Bits(1);
} {
  comb {
    if sel {
      out = 1;
    }
  }
}
"#;
    let latch_res = check_single(latch_src);
    assert_eq!(latch_res.diagnostics.len(), 1, "{:?}", latch_res.diagnostics);
    let d = &latch_res.diagnostics[0];
    assert_eq!(d.code, "inconsistent_conditional_assignments");
    assert_eq!(&latch_src[d.span.start..d.span.end], "if sel");
    assert_eq!(
        d.message,
        "`if` inside `comb` assigns `out` without an `else` branch (would infer a latch)."
    );
    assert_eq!(d.related.len(), 1);
    assert_eq!(&latch_src[d.related[0].span.start..d.related[0].span.end], "out");
}

#[test]
fn banked_read_homepage_example_rejects_untrimmed_row_and_accepts_slice_fix() {
    let buggy = r#"
module BankedRead(T: LogicType, n: UInt, t: Timing)
where n >= 4 {
  input table(t): Array(T, n);
  input addr(t): Bits(clog2(n));
  output out(t): T;
} {
  logic even(t): Array(T, (n + 1) / 2);
  logic odd(t): Array(T, n / 2);
  for i in 0..(n + 1) / 2 { assign even[i] = table[2 * i]; }
  for i in 0..n / 2 { assign odd[i] = table[2 * i + 1]; }
  logic bank(t): Bits(1) = addr{0:0};
  logic row(t): Bits(clog2(n) - 1) = addr{clog2(n) - 1 : 1};
  assign out = if bank {
    odd.select(row)
  } else {
    even.select(row)
  };
}
"#;
    let bug_res = check_single(buggy);
    assert_eq!(bug_res.diagnostics.len(), 1, "{:?}", bug_res.diagnostics);
    let d = &bug_res.diagnostics[0];
    assert_eq!(d.code, "type_mismatch");
    assert_eq!(&buggy[d.span.start..d.span.end], "row");
    assert_eq!(
        d.message,
        "`select` index must have width `clog2(n / 2)`, got `clog2(n) - 1`."
    );
    assert!(
        d.notes.iter().any(|n| n.contains("n = 33")),
        "expected counterexample note mentioning n = 33, got {:?}",
        d.notes
    );

    let fixed = r#"
module BankedRead(T: LogicType, n: UInt, t: Timing)
where n >= 4 {
  input table(t): Array(T, n);
  input addr(t): Bits(clog2(n));
  output out(t): T;
} {
  logic even(t): Array(T, (n + 1) / 2);
  logic odd(t): Array(T, n / 2);
  for i in 0..(n + 1) / 2 { assign even[i] = table[2 * i]; }
  for i in 0..n / 2 { assign odd[i] = table[2 * i + 1]; }
  logic bank(t): Bits(1) = addr{0:0};
  logic row(t): Bits(clog2(n) - 1) = addr{clog2(n) - 1 : 1};
  assign out = if bank {
    odd.select(row{clog2(n / 2) - 1 : 0})
  } else {
    even.select(row)
  };
}
"#;
    let fix_res = check_single(fixed);
    assert!(fix_res.diagnostics.is_empty(), "{:?}", fix_res.diagnostics);
}

#[test]
fn processor_coverage_checks_every_instance_and_leaf() {
    for src in [
        "module M(n:UInt,t:Timing) where n >= 2 {output y(t):Bits(n);} {assign y{n-1:1}=0.toBits(n-1);}",
        "module M(n:UInt,t:Timing) where n >= 2 {output y(t):Array(Bits(1),n);} {for i in 1..n { assign y[i]=0; }}",
        "module M(t:Timing) {} {for i in 0..4 {logic x(t):Array(Bits(1),4);assign x[i]=1;}}",
        "module M(clk:Clock) {} {reg x(Dynamic(clk)):Bits(2) = 0; seq clk { x{0}=1; }}",
    ] {
        let checked = check_single(src);
        assert!(
            error_codes(&checked).contains(&"incomplete_assignment"),
            "{src}: {:?}",
            checked.diagnostics
        );
    }
    let src = r#"module M(t:Timing) {input c(t);output y(t):Bits(4);} {
        comb { if c { y=0#4; } else { y{1:0}=0#2; y{3:2}=3#2; }; }
    }"#;
    let ok = check_single(src);
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);
    let reversed = check_single(
        "module M(n: UInt, t: Timing) where n>=2 { output y(t):Bits(n); } { assign y{0:n-1}{0}=1; assign y{n-2:0}=0.toBits(n-1); }",
    );
    assert!(
        error_codes(&reversed).is_empty(),
        "{:?}",
        reversed.diagnostics
    );
    let gap = check_single(&src.replace("y{3:2}=3#2;", ""));
    assert!(error_codes(&gap).contains(&"inconsistent_conditional_assignments"));
    let partial = check_single(
        "module M(c:Clock) {input en(Dynamic(c));} {reg x(Dynamic(c)):Bits(2)=0;seq c { if en {x{0}=0;} else {x{1}=1;}; }}",
    );
    assert!(error_codes(&partial).contains(&"inconsistent_conditional_assignments"));
    let tmp = check_single(
        "module M(clk:Clock){input en(Dynamic(clk));} {seq clk {logic x(Dynamic(clk)); if en {x=1;};}}",
    );
    assert!(!error_codes(&tmp).is_empty());
}

#[test]
fn processor_write_ports_are_explicit_and_exclusive() {
    let src = r#"module M(clk:Clock) {
      input idx(Dynamic(clk)): Bits(2);
      input en(Dynamic(clk));
    } {
      reg bank(Dynamic(clk)): Array(Int(8),3) = 0;
      seq clk { if en {bank.write(idx, 5#8);} else {bank.write(idx, 2#8);}; }
    }"#;
    let ok = check_single(src);
    assert!(error_codes(&ok).is_empty(), "{:?}", ok.diagnostics);
    for (from, to, code) in [
        ("seq clk", "comb", "invalid_write"),
        ("idx, 5#8", "en, 5#8", "type_mismatch"),
        ("5#8", "5#7", "type_mismatch"),
        ("5#8);", "5#8); bank.write(idx,1#8);", "multi_assignment"),
        ("5#8);", "5#8); bank[0]=1#8;", "multi_assignment"),
        ("bank.write(idx, 5#8);", "bank[idx]=5#8;", "type_mismatch"),
    ] {
        let checked = check_single(&src.replace(from, to));
        assert!(
            error_codes(&checked).contains(&code),
            "{to}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn processor_masked_decode_is_unambiguous() {
    for (arms, code) in [
        (
            r#""?01" => 0, "10?" => 1, _ => 0,"#,
            "overlapping_case_pattern",
        ),
        (
            r#""?01" => 0, 5#3 => 1, _ => 0,"#,
            "overlapping_case_pattern",
        ),
        (
            r#"5#3 => 1, "?01" => 0, _ => 0,"#,
            "overlapping_case_pattern",
        ),
        (r#""?01" => 1,"#, "non_exhaustive_case"),
        (r#"_ => 1, "?01" => 1,"#, "non_exhaustive_case"),
        (r#""?01" => 1, a => 0, _ => 1,"#, "invalid_case_mask"),
    ] {
        let checked = check_single(&format!(
            "module M(t:Timing) {{ input a(t):Bits(3);output y(t); }} {{ assign y=case a {{ {arms} }}; }}"
        ));
        assert!(
            error_codes(&checked).contains(&code),
            "{arms}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn processor_reset_checks_follow_addresses_tags_and_instances() {
    for src in [
        r#"module Parent(c:Clock) {input d(Dynamic(c));output q(Dynamic(c));} {
           reg x(Dynamic(c));seq c {x=d;} mod child=Child(c);assign child.a=x;assign q=child.q;
        }
        module Child(c:Clock) {input a(Dynamic(c));output q(Dynamic(c));} {assign q=if a {1} else {0};}"#,
        r#"module Parent(c:Clock) {input d(Dynamic(c));output q(Dynamic(c));} {
           mod child=Child(c);assign child.a=d;assign q=if child.x {1} else {0};
        }
        module Child(c:Clock) {input a(Dynamic(c));output reg x(Dynamic(c));} {seq c {x=a;}}"#,
        r#"module M(c:Clock){input d(Dynamic(c));output y(Dynamic(c)):Bits(2);} {
           reg x(Dynamic(c));seq c {x=d;} assign y=x.oneHot(2);
        }"#,
        r#"module M(c:Clock){input d(Dynamic(c));} {
           reg x(Dynamic(c));reg a(Dynamic(c)):Array(Bits(1),2);
           seq c {x=d; a.write(x,d);}
        }"#,
        r#"module M(c:Clock){input d(Dynamic(c));output y(Dynamic(c));} {
           reg x(Dynamic(c)):Option(Bits(1)) = .Invalid;seq c {x=.Valid(d);}
           assign y=if (x.castTo(Bits(2)) == 0#2) {1} else {0};
        }"#,
    ] {
        let checked = check_single(src);
        assert!(
            error_codes(&checked).contains(&"unreset_control_register"),
            "{src}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn processor_branches_cannot_borrow_writers_from_other_iterations() {
    let src = r#"module M(t: Timing) {input c(t): Bits(2); output y(t): Array(Bits(1),2);} {
        for i in 0..2 {
            comb { if (c{i}) { y[i]=0; } else { y[1-i]=1; }; }
        }
    }"#;
    let checked = check_single(src);
    assert!(
        error_codes(&checked).contains(&"inconsistent_conditional_assignments"),
        "{:?}",
        checked.diagnostics
    );
}

#[test]
fn processor_methods_are_typed_and_clock_checked() {
    let src = r#"module M(a:Clock, b:Clock) {
        input values(Dynamic(a)): Array(Int(8),4);
        input addr(Dynamic(a)): Bits(2);
        input other(Dynamic(b)): Bits(2);
        output y(Dynamic(a)): Int(8);
    } {
        reg bank(Dynamic(a)): Array(Int(8),4) = 0;
        seq a { bank.write(addr, values.select(addr)); }
        assign y = bank.select(addr);
    }"#;
    let checked = check_single(src);
    assert!(
        error_codes(&checked).is_empty(),
        "{:?}",
        checked.diagnostics
    );
    for (usage, writable) in [("bank.write", true), ("values.select", false)] {
        let offset = src.find(usage).unwrap();
        let dot = checked
            .dot_targets
            .iter()
            .find(|d| {
                d.expr_span.start == offset && d.expr_span.end == offset + usage.find('.').unwrap()
            })
            .unwrap();
        assert_eq!(dot.members.iter().any(|m| m.label == "write"), writable);
        assert!(dot.members.iter().any(|m| m.label == "selectOneHot"));
    }
    for bad in [
        "bank.write(other, values.select(addr));",
        r#"assert(other == 0#2, "cdc");"#,
    ] {
        let checked = check_single(&src.replace("bank.write(addr, values.select(addr));", bad));
        assert!(
            error_codes(&checked).contains(&"clock_domain_mismatch"),
            "{:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn fold_control_follows_initial_and_loop_carried_values() {
    for (len, init, step, unsafe_control) in [
        (2, "seed", "if acc { item } else { 0 }", true),
        (2, "!seed", "if acc { item } else { 0 }", true),
        (2, "0", "if acc { item } else { seed }", true),
        (1, "0", "if acc { item } else { seed }", false),
        (0, "seed", "if acc { item } else { 0 }", false),
        (2, "seed", "acc ^ item", false),
    ] {
        let checked = check_single(&format!(
            r#"
@top module Fold(clk: Clock(reset: sync)) {{
  input flags(Dynamic(clk)): Array(Bits(1), {len});
  input d(Dynamic(clk));
  output y(Dynamic(clk));
}} {{
  let t = Dynamic(clk);
  reg seed(t);
  seq clk {{ seed = d; }}
  let step = #(input acc(t), input item(t)) -> output result(t) => {step};
  assign y = flags.fold({init}, step);
}}"#
        ));
        let expected = if unsafe_control {
            vec!["unreset_control_register"]
        } else {
            vec![]
        };
        assert_eq!(
            error_codes(&checked),
            expected,
            "{len} {init} {step}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn explicit_aggregate_resets_leave_only_inactive_payloads_uninitialized() {
    let partial = ".{ flag: 0, data: .Invalid }";
    let raw = "if (q.data.castTo(Bits(2)) == 0#2) { 1 } else { 0 }";
    for (reset, expr, unsafe_control) in [
        (partial, raw, true),
        (
            partial,
            "if (q.castTo(Bits(3)) == 0#3) { 1 } else { 0 }",
            true,
        ),
        (partial, "if q.flag { 1 } else { 0 }", false),
        (
            partial,
            "match q.data { Valid(v) => if v { 1 } else { 0 }, Invalid => 0, }",
            false,
        ),
        (".{ flag: 0, data: .Valid(0) }", raw, false),
        ("(0#3).castTo(State)", raw, true),
        ("(2#3).castTo(State)", raw, false),
        ("0", raw, false),
    ] {
        let checked = check_single(&format!(
            r#"
struct State {{ flag: Bits(1), data: Option(Bits(1)), }}
@top module Parent(clk: Clock(reset: sync)) {{
  input d(Dynamic(clk));
  output y(Dynamic(clk));
}} {{
  let t = Dynamic(clk);
  reg q(t): State = {reset};
  seq clk {{ q = .{{ flag: d, data: .Valid(d) }}; }}
  assign y = {expr};
}}"#
        ));
        let expected = if unsafe_control {
            vec!["unreset_control_register"]
        } else {
            vec![]
        };
        assert_eq!(
            error_codes(&checked),
            expected,
            "{reset} {expr}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn memory_feedback_uses_the_instantiated_read_mode() {
    let memory = include_str!("../../../examples/advanced/processor/src/memory.neo");
    for (mode, constraint, feedback) in [
        ("true", "", false),
        ("false", "", true),
        ("sync", "", true),
        ("sync", "where sync", false),
        ("!sync", "where sync", true),
    ] {
        let src = format!(
            r#"
import memory::Ram;
module Parent(sync: Bool, clk: Clock) {constraint} {{ output y(Dynamic(clk)): Bits(8); }} {{
  mod mem = Ram(4, 1, 1, 1, {mode}, clk);
  assign mem.raddr[0] = mem.rdata[0]{{1:0}};
  assign mem.waddr[0] = 0#2;
  assign mem.wmask[0] = 0;
  assign mem.wdata[0] = 0#8;
  assign y = mem.rdata[0];
}}"#
        );
        let checked = check_multi(
            &[
                ("/proj/src/main.neo", &src),
                ("/proj/src/memory.neo", memory),
            ],
            "/proj/src/main.neo",
        );
        let expected = if feedback {
            vec!["combinational_loop"]
        } else {
            vec![]
        };
        assert_eq!(
            error_codes(&checked),
            expected,
            "{mode}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn nested_tuple_and_user_union_reset_paths() {
    for (reset, unsafe_control) in [
        ("(0, .{ item: .Empty() })", true),
        ("(0, .{ item: .Full(0) })", false),
        ("(0#3).castTo(State)", true),
        ("(2#3).castTo(State)", false),
    ] {
        let checked = check_single(&format!(
            r#"
union Entry {{ Empty, Full(Bits(1)), }}
struct Row {{ item: Entry, }}
@top module Parent(clk: Clock(reset: sync)) {{
  input d(Dynamic(clk));
  output y(Dynamic(clk));
}} {{
  let t = Dynamic(clk);
  let State = Tuple(Bits(1), Row);
  reg q(t): State = {reset};
  seq clk {{ q = (d, .{{ item: .Full(d) }}); }}
  assign y = if (q.1.item.castTo(Bits(2)) == 0#2) {{ 1 }} else {{ 0 }};
}}"#
        ));
        let expected = if unsafe_control {
            vec!["unreset_control_register"]
        } else {
            vec![]
        };
        assert_eq!(
            error_codes(&checked),
            expected,
            "{reset}: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn packed_array_reset_checks_every_element_tag() {
    for (bits, unsafe_control) in [(5, false), (1, true), (4, true)] {
        let checked = check_single(&format!(
            r#"
@top module Parent(clk: Clock(reset: sync)) {{
  input d(Dynamic(clk)): Array(Option(Bits(1)), 2);
  output y(Dynamic(clk));
}} {{
  let Rows = Array(Option(Bits(1)), 2);
  reg q(Dynamic(clk)): Rows = ({bits}#4).castTo(Rows);
  seq clk {{ q = d; }}
  assign y = if (q.castTo(Bits(4)) == 0#4) {{ 1 }} else {{ 0 }};
}}"#
        ));
        let expected = if unsafe_control {
            vec!["unreset_control_register"]
        } else {
            vec![]
        };
        assert_eq!(
            error_codes(&checked),
            expected,
            "{bits}: {:?}",
            checked.diagnostics
        );
    }
}

// =============================================================================
// Gated clocks (`c.gate(en)`, §4.2 of the clocks spec)
// =============================================================================

#[test]
fn gated_clocks_cross_only_into_dynamic_targets() {
    let ok = r#"
module Stage(t: Timing) {
  input x(t): Int(8);
  output reg y(t + 1): Int(8) noreset;
} {
  seq t.clock { y = x; }
}

@top
module Top(t: Timing) {
  input en(Dynamic(t.clock)): Bits(1);
  input a(t): Int(8);
  output o1(Dynamic(t.clock)): Int(8);
  output o2(Dynamic(t.clock)): Int(8);
} {
  let g = t.clock.gate(en);
  reg r(Dynamic(t.clock.gate(en))): Int(8) noreset;  // `t.clock.gate(en)` written twice is `g`
  seq g { r = a; }                                  // single-cycle source into a Dynamic target
  mod s = Stage(Dynamic(g));
  assign s.x = a;
  assign o1 = r;                                    // gated into a Dynamic source-clock target
  assign o2 = s.y + a;                              // mixing gives a Dynamic source-clock value
}
"#;
    let checked = check_single(ok);
    assert!(
        error_codes(&checked).is_empty(),
        "unexpected errors: {:?}",
        checked.diagnostics
    );

    let header = r#"
module Stage(t: Timing) {
  input x(t): Int(8);
  output reg y(t + 1): Int(8) noreset;
} {
  seq t.clock { y = x; }
}

@top
module Top(t: Timing, other: Clock) {
  input en(Dynamic(t.clock)): Bits(1);
  input wide(Dynamic(t.clock)): Bits(2);
  input eo(Dynamic(other)): Bits(1);
  input a(t): Int(8);
  output o(t + 1): Int(8);
} {
  let g = t.clock.gate(en);
  let tg = Timing(g);
  BODY
}
"#;
    let cases = [
        // A single-cycle value can't cross into a single-cycle register on the gated clock...
        (
            "reg r(tg + 1): Int(8) noreset; seq g { r = a; } assign o = 0#8;",
            "clock_domain_mismatch",
        ),
        // ... or out of it into a single-cycle target on the source clock...
        (
            "reg r(tg + 1): Int(8) noreset; seq g { r = 0#8; } assign o = r;",
            "clock_domain_mismatch",
        ),
        // ... or into a module instantiated on a gated timing.
        (
            "mod s = Stage(tg); assign s.x = a; assign o = 0#8;",
            "clock_domain_mismatch",
        ),
        // A register on the source clock is not on the gated clock.
        (
            "reg r(Dynamic(t.clock)): Int(8) noreset; seq g { r = a; } assign o = 0#8;",
            "seq_block_clock_mismatch",
        ),
        // The enable must be a named 1-bit signal on the source clock.
        (
            "reg r(Dynamic(t.clock.gate(!en))): Int(8) noreset; assign o = 0#8;",
            "clock_gate_enable",
        ),
        (
            "reg r(Dynamic(t.clock.gate(wide))): Int(8) noreset; assign o = 0#8;",
            "type_mismatch",
        ),
        (
            "reg r(Dynamic(t.clock.gate(eo))): Int(8) noreset; assign o = 0#8;",
            "clock_domain_mismatch",
        ),
        // Different enables give different clocks.
        (
            "reg r(Dynamic(g)): Int(8) noreset; seq t.clock.gate(eo) { r = a; } assign o = 0#8;",
            "clock_domain_mismatch",
        ),
    ];
    for (body, code) in cases {
        let checked = check_single(&header.replace("BODY", body));
        assert!(
            error_codes(&checked).contains(&code),
            "expected `{code}` for `{body}`, got {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn clock_gate_enable_is_a_control_decision() {
    // An unreset register that gates a clock decides when registers update (§6.4).
    let src = r#"
@top
module Top(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Int(8);
  output y(Dynamic(clk)): Int(8);
} {
  reg toggle(Dynamic(clk)): Bits(1);
  reg r(Dynamic(clk.gate(toggle))): Int(8) noreset;
  seq clk { toggle = !toggle; }
  seq clk.gate(toggle) { r = x; }
  assign y = r;
}
"#;
    let checked = check_single(src);
    assert!(
        error_codes(&checked).contains(&"unreset_control_register"),
        "expected `unreset_control_register`, got {:?}",
        checked.diagnostics
    );
}

#[test]
fn array_map_replays_external_reads_and_preserves_ctrl_path_and_union_tags() {
    // 1. Combinational loop via captured read in `Array.map`.
    let comb_loop = check_single(
        r#"
module MapCombLoop(t: Timing) {
  input arr(t): Array(Bits(8), 2);
  output res(t): Array(Bits(8), 2);
} {
  logic out(t): Array(Bits(8), 2);
  let f = #(input x(t): Bits(8)) -> output y(t): Bits(8) => x | out[0];
  assign out = arr.map(f);
  assign res = out;
}
"#,
    );
    assert!(
        error_codes(&comb_loop).contains(&"combinational_loop"),
        "expected combinational_loop via Array.map external read, got: {:?}",
        comb_loop.diagnostics
    );

    // 2. `comb_read_before_write` via captured read inside `comb`.
    let comb_rbw = check_single(
        r#"
module MapCombRbw(t: Timing) {
  input arr(t): Array(Bits(8), 2);
  input d(t): Bits(8);
  output out(t): Array(Bits(8), 2);
} {
  logic tmp(t): Bits(8);
  let f = #(input x(t): Bits(8)) -> output y(t): Bits(8) => x | tmp;
  comb {
    out = arr.map(f);
    tmp = d;
  }
}
"#,
    );
    assert!(
        error_codes(&comb_rbw).contains(&"comb_read_before_write"),
        "expected comb_read_before_write via Array.map external read, got: {:?}",
        comb_rbw.diagnostics
    );

    // 3. `unreset_control_register` via captured unreset reg `r`.
    let unreset_ctrl = check_single(
        r#"
@top module MapUnresetCtrl(clk: Clock(reset: sync)) {
  input arr(Dynamic(clk)): Array(Bits(8), 2);
  input d(Dynamic(clk)): Bits(8);
  output y(Dynamic(clk)): Bits(1);
} {
  let t = Dynamic(clk);
  reg r(t): Bits(8);
  seq clk { r = d; }
  let f = #(input x(t): Bits(8)) -> output o(t): Bits(8) => x | r;
  assign y = if (arr.map(f)[0] == 0#8) { 1 } else { 0 };
}
"#,
    );
    assert!(
        error_codes(&unreset_ctrl).contains(&"unreset_control_register"),
        "expected unreset_control_register via Array.map external read, got: {:?}",
        unreset_ctrl.diagnostics
    );

    // 4. Clock domain mismatch when calling `arr.map(f)` inside `seq clk_b` where `f` captures `Dynamic(clk_a)`.
    let cdc_bad = check_single(
        r#"
module MapCdc(clk_a: Clock, clk_b: Clock) {
  input d_a(Dynamic(clk_a)): Bits(8);
  input arr_b(Dynamic(clk_b)): Array(Bits(8), 2);
  output reg q_b(Dynamic(clk_b)): Array(Bits(8), 2);
} {
  let f = #(input x(Dynamic(clk_b)): Bits(8)) -> output y(Dynamic(clk_b)): Bits(8) => {
    let _unused = d_a;
    x
  };
  seq clk_b {
    q_b = arr_b.map(f);
  }
}
"#,
    );
    assert_eq!(
        error_codes(&cdc_bad),
        vec!["clock_domain_mismatch"],
        "expected only clock_domain_mismatch via Array.map external read, got: {:?}",
        cdc_bad.diagnostics
    );

    // 5. No false-positive `unreset_control_register` on `Array(Option(Bits(8)), 2)` with default tag reset.
    let opt_arr_ok = check_single(
        r#"
@top module MapOptionArray(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): Array(Option(Bits(8)), 2);
  output out(Dynamic(clk)): Array(Bits(1), 2);
} {
  reg arr(Dynamic(clk)): Array(Option(Bits(8)), 2);
  seq clk { arr = d; }
  assign out = arr.map(#(input x(Dynamic(clk)): Option(Bits(8))) -> output y(Dynamic(clk)): Bits(1) => match x {
    Valid(_) => 1#1,
    Invalid => 0#1,
  });
}
"#,
    );
    assert_eq!(
        error_codes(&opt_arr_ok),
        Vec::<&str>::new(),
        "expected zero errors for Option array map tag match, got: {:?}",
        opt_arr_ok.diagnostics
    );

    // 6. No false-positive `unreset_control_register` when mapping a reset struct field alongside an Invalid Option field.
    let struct_field_ok = check_single(
        r#"
struct S {
  a: Array(Bits(8), 2),
  b: Option(Bits(8)),
}
@top module MapStructField(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): S;
  output out(Dynamic(clk)): Array(Bits(1), 2);
} {
  reg s(Dynamic(clk)): S = .{ a: (0#16).castTo(Array(Bits(8), 2)), b: .Invalid };
  seq clk { s = d; }
  assign out = s.a.map(#(input x(Dynamic(clk)): Bits(8)) -> output y(Dynamic(clk)): Bits(1) => if (x == 0#8) { 1 } else { 0 });
}
"#,
    );
    assert_eq!(
        error_codes(&struct_field_ok),
        Vec::<&str>::new(),
        "expected zero errors for struct field array map, got: {:?}",
        struct_field_ok.diagnostics
    );
}

#[test]
fn wide_uint_to_bits_preserves_const_val_over_i64_max() {
    let q64 = "?".repeat(64);

    // 1. Masked `case` on `Bits(65)` with `0x10000000000000000.toBits(65)` and disjoint masked pattern + `_`.
    let case_ok = check_single(&format!(
        r#"
module WideCaseOk(t: Timing) {{
  input x(t): Bits(65);
  output y(t): Bits(8);
}} {{
  comb {{
    y = case x {{
      0x10000000000000000.toBits(65) => 1#8,
      "0{q64}" => 2#8,
      _ => 3#8,
    }};
  }}
}}
"#
    ));
    assert_eq!(
        error_codes(&case_ok),
        Vec::<&str>::new(),
        "expected zero errors for >63-bit case arm, got: {:?}",
        case_ok.diagnostics
    );

    // 2a. Masked `case` overlap with `0x10000000000000000.toBits(65)` and `"1" + 64 '?'`.
    let case_overlap = check_single(&format!(
        r#"
module WideCaseOverlap(t: Timing) {{
  input x(t): Bits(65);
  output y(t): Bits(8);
}} {{
  comb {{
    y = case x {{
      0x10000000000000000.toBits(65) => 1#8,
      "1{q64}" => 2#8,
      _ => 3#8,
    }};
  }}
}}
"#
    ));
    assert!(
        error_codes(&case_overlap).contains(&"overlapping_case_pattern"),
        "expected overlapping_case_pattern for >63-bit case arm, got: {:?}",
        case_overlap.diagnostics
    );

    // 2b. Duplicate `0x10000000000000000.toBits(65)` arms emit `duplicate_case_arm` warning.
    let case_dup = check_single(
        r#"
module WideCaseDup(t: Timing) {
  input x(t): Bits(65);
  output y(t): Bits(8);
} {
  comb {
    y = case x {
      0x10000000000000000.toBits(65) => 1#8,
      0x10000000000000000.toBits(65) => 2#8,
      _ => 3#8,
    };
  }
}
"#,
    );
    assert!(
        warning_codes(&case_dup).contains(&"duplicate_case_arm"),
        "expected duplicate_case_arm warning for >63-bit case arm, got: {:?}",
        case_dup.diagnostics
    );

    // 3. Packed reset `.castTo(...)` with >63-bit literal sets tag bit at bit 64.
    let packed_ok = check_single(
        r#"
struct Wide {
  pad: Bits(64),
  opt: Option(Bits(1)),
}
@top module WidePackedResetOk(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): Wide;
  output y(Dynamic(clk)): Bits(1);
} {
  reg q(Dynamic(clk)): Wide = 0x10000000000000000.toBits(66).castTo(Wide);
  seq clk { q = d; }
  assign y = if (q.opt.castTo(Bits(2)) == 0#2) { 1 } else { 0 };
}
"#,
    );
    assert_eq!(
        error_codes(&packed_ok),
        Vec::<&str>::new(),
        "expected zero errors when bit 64 Valid tag is set, got: {:?}",
        packed_ok.diagnostics
    );

    let packed_bad = check_single(
        r#"
struct Wide {
  pad: Bits(64),
  opt: Option(Bits(1)),
}
@top module WidePackedResetBad(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): Wide;
  output y(Dynamic(clk)): Bits(1);
} {
  reg q(Dynamic(clk)): Wide = 0x0.toBits(66).castTo(Wide);
  seq clk { q = d; }
  assign y = if (q.opt.castTo(Bits(2)) == 0#2) { 1 } else { 0 };
}
"#,
    );
    assert!(
        error_codes(&packed_bad).contains(&"unreset_control_register"),
        "expected unreset_control_register when bit 64 Valid tag is 0, got: {:?}",
        packed_bad.diagnostics
    );
}

#[test]
fn reduce_control_follows_multi_level_tree_values() {
    for (len, step, unsafe_control) in [
        (2, "if a { b } else { seed }", false),
        (3, "if a { b } else { seed }", true),
        (3, "if b { a } else { seed }", false),
        (4, "if b { a } else { seed }", true),
        (3, "a ^ b", false),
    ] {
        let checked = check_single(&format!(
            r#"
@top module Reduce(clk: Clock(reset: sync)) {{
  input flags(Dynamic(clk)): Array(Bits(1), {len});
  input d(Dynamic(clk));
  output y(Dynamic(clk));
}} {{
  let t = Dynamic(clk);
  reg seed(t);
  seq clk {{ seed = d; }}
  let step = #(input a(t), input b(t)) -> output result(t) => {step};
  assign y = flags.reduce(step);
}}"#
        ));
        let expected = if unsafe_control {
            vec!["unreset_control_register"]
        } else {
            vec![]
        };
        assert_eq!(
            error_codes(&checked),
            expected,
            "{len} {step}: {:?}",
            checked.diagnostics
        );
    }

    let symbolic = check_single(
        r#"
@top module ReduceSym(n: UInt, clk: Clock(reset: sync)) where n >= 1 {
  input flags(Dynamic(clk)): Array(Bits(1), n);
  input d(Dynamic(clk));
  output y(Dynamic(clk));
} {
  let t = Dynamic(clk);
  reg seed(t);
  seq clk { seed = d; }
  let step = #(input a(t), input b(t)) -> output result(t) => if b { a } else { seed };
  assign y = flags.reduce(step);
}"#,
    );
    assert_eq!(
        error_codes(&symbolic),
        vec!["unreset_control_register"],
        "symbolic n >= 1 reduce branching on b: {:?}",
        symbolic.diagnostics
    );
}

#[test]
fn invalid_reg_of_constant_does_not_emit_cascading_reset_errors() {
    let enum_const = check_single(
        r#"
enum Mode { A = 0, B = 1 }
module RegEnumConst(clk: Clock) {
  output out(Dynamic(clk)): Mode;
} {
  assign out = Reg(Mode.A);
}
"#,
    );
    assert_eq!(
        error_codes(&enum_const),
        vec!["reg_of_constant"],
        "expected only reg_of_constant without cascading unreset_state_register, got: {:?}",
        enum_const.diagnostics
    );

    let ctrl_const = check_single(
        r#"
module RegCtrlConst(clk: Clock) {
  output y(Dynamic(clk)): Bits(1);
} {
  logic x(Dynamic(clk)): Bits(1);
  assign x = Reg(1#1);
  assign y = if x { 1 } else { 0 };
}
"#,
    );
    let codes = error_codes(&ctrl_const);
    assert!(
        codes.contains(&"reg_of_constant"),
        "expected reg_of_constant, got: {:?}",
        ctrl_const.diagnostics
    );
    assert!(
        !codes.contains(&"unreset_control_register"),
        "expected no cascading unreset_control_register, got: {:?}",
        ctrl_const.diagnostics
    );
}

#[test]
fn symbolic_if_else_void_branches_succeed_in_block_and_reject_value_position() {
    let ok = check_single(
        r#"
module M(B: Bool) {
  output y: Bits(8);
} {
  assign y = {
    if B {
      let a = 1;
    } else {
      let b = 2;
    }
    0#8
  };
}
"#,
    );
    assert!(
        error_codes(&ok).is_empty(),
        "expected zero errors for Void-valued symbolic if/else stmt, got: {:?}",
        ok.diagnostics
    );

    let bad = check_single(
        r#"
module M(B: Bool) {
  output y: Bits(8);
} {
  assign y = if B {
    let a = 1;
  } else {
    let b = 2;
  };
}
"#,
    );
    assert_eq!(
        error_codes(&bad),
        vec!["type_mismatch"],
        "expected type_mismatch for Void RHS, got: {:?}",
        bad.diagnostics
    );
    assert!(
        !bad.diagnostics[0].message.contains("Incompatible"),
        "expected Void RHS type_mismatch rather than branch kind mismatch, got: {:?}",
        bad.diagnostics
    );
}

#[test]
fn case_with_non_logic_arms_does_not_emit_spurious_empty_case() {
    let non_logic = check_single(
        r#"
module M {
  input x: Bits(2);
  output y: Bits(8);
} {
  assign y = case x {
    _ => 2,
  };
}
"#,
    );
    assert_eq!(
        error_codes(&non_logic),
        vec!["type_mismatch"],
        "expected only type_mismatch without spurious empty_case, got: {:?}",
        non_logic.diagnostics
    );

    let empty = check_single(
        r#"
module M {
  input x: Bits(2);
  output y: Bits(8);
} {
  assign y = case x {};
}
"#,
    );
    assert!(
        error_codes(&empty).contains(&"empty_case"),
        "expected empty_case for empty case expression, got: {:?}",
        empty.diagnostics
    );
}

#[test]
fn masked_case_patterns_avoid_cascade_invalid_mask_and_cross_width_overlap() {
    let unknown_scrutinee = check_single(
        r#"
module M {
  output y: Bits(1);
} {
  comb {
    case missing {
      "1?" => y = 1,
      _ => y = 0,
    };
  }
}
"#,
    );
    let unknown_codes = error_codes(&unknown_scrutinee);
    assert!(
        unknown_codes.contains(&"unknown_identifier"),
        "expected unknown_identifier, got: {:?}",
        unknown_scrutinee.diagnostics
    );
    assert!(
        !unknown_codes.contains(&"invalid_case_mask"),
        "expected no cascade invalid_case_mask, got: {:?}",
        unknown_scrutinee.diagnostics
    );

    let bad_width = check_single(
        r#"
module M {
  input x: Bits(4);
  output y: Bits(4);
} {
  assign y = case x {
    "00?" => 0#4,
    "100?" => 1#4,
    _ => 2#4,
  };
}
"#,
    );
    let bad_width_codes = error_codes(&bad_width);
    assert!(
        bad_width_codes.contains(&"type_mismatch"),
        "expected type_mismatch for 3-bit mask on 4-bit scrutinee, got: {:?}",
        bad_width.diagnostics
    );
    assert!(
        !bad_width_codes.contains(&"overlapping_case_pattern"),
        "expected no false cross-width overlapping_case_pattern, got: {:?}",
        bad_width.diagnostics
    );
}

#[test]
fn lazy_hover_collection_matches_diagnostics_and_hir_across_expressions() {
    let src = r#"
enum Mode { Idle = 0, Run = 3 }
struct Pair {
  a: Int(4),
  b: Int(4),
  get sum: Int(4) => a + b,
}
union Msg { Empty, Val(Int(8)) }
interface Bus(t: Timing) {
  input req(t): Int(4);
  output resp(t): Int(4);
}
module Sub(t: Timing) {
  input d(t): Int(4);
  output q(t): Int(4);
  provides bus: Bus(t);
} {
  assign q = d;
  assign bus.resp = bus.req;
}
module Top(t: Timing) {
  input in_a(t): Int(4);
  input in_b(t): Int(4);
  input tup(t): Tuple(Int(4), Int(4));
  input opt(t): Option(Bits(4));
  output out_bits(t): Int(8);
  output out_mode(t): Mode;
  output out_opt(t): Option(Bits(4));
  output out_sub(t): Int(4);
} {
  let w = Pair.width;
  logic p(t): Pair = Pair.{ a: in_a, b: in_b };
  logic u(t): Msg = Msg.Val(p.a.zextend(8) + p.sum.zextend(8));
  logic u_empty(t): Msg = Msg.Empty;
  mod sub = Sub(t);
  assign sub.d = tup.0;
  assign sub.bus.req = in_b;
  assign out_sub = sub.q + sub.bus.resp;
  assign out_mode = Mode.Run;
  assign out_opt = match opt {
    Valid(v) => Option(Bits(4)).Valid(v),
    Invalid => Option(Bits(4)).Invalid,
  };
  assign out_bits = match u {
    Empty => 0#w,
    Val(v) => v,
  };
}
"#;
    let with_ide = check_single_with_opts(
        src,
        &CheckOptions {
            collect_ide_info: true,
            ..CheckOptions::default()
        },
    );
    let no_ide = check_single_with_opts(
        src,
        &CheckOptions {
            collect_ide_info: false,
            ..CheckOptions::default()
        },
    );

    assert!(
        with_ide.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        with_ide.diagnostics
    );
    assert_eq!(with_ide.diagnostics, no_ide.diagnostics);
    assert_eq!(with_ide.hir.resolutions, no_ide.hir.resolutions);
    assert!(no_ide.hovers.is_empty());
    assert!(no_ide.references.is_empty());
    assert!(no_ide.dot_targets.is_empty());

    assert!(!with_ide.hovers.is_empty());
    for expected_title in [
        "width: UInt",
        "a: Int(4)",
        "get sum: Int(4)",
        ".0: Int(4)",
        "input sub.d: Int(4)",
        "output sub.q: Int(4)",
        "input bus.req: Int(4)",
        "output bus.resp: Int(4)",
        "Mode.Run: Mode",
        "Msg.Val(Int(8))",
        "Msg.Empty",
        "Option.Valid(Bits(4))",
        "Option(Bits(4)).Invalid",
    ] {
        assert!(
            with_ide.hovers.iter().any(|h| h.title == expected_title),
            "missing expected hover title `{expected_title}` in {:?}",
            with_ide.hovers
        );
    }
    assert!(
        with_ide
            .hovers
            .iter()
            .any(|h| h.detail == "match variant pattern" && h.title.contains("Val(Int(8))")),
        "missing match variant pattern hover in {:?}",
        with_ide.hovers
    );
}

#[test]
fn bit_select_overlap_reports_multi_assignment_once() {
    let checked = check_single(
        r#"
module M {
  output x: Bits(8);
} {
  assign x{3:0, 2:0, 1:0, 0:0} = 0#10;
}
"#,
    );
    let codes = error_codes(&checked);
    assert_eq!(
        codes.iter().filter(|&&c| c == "multi_assignment").count(),
        1,
        "expected exactly one multi_assignment diagnostic, got: {:?}",
        checked.diagnostics
    );
}

#[test]
fn parameterized_struct_and_union_cache_distinguishes_module_symbolic_params() {
    let struct_checked = check_single(
        r#"
struct S(W: UInt) {
  x: Bits(W),
}

module M1(N: UInt) where N == 8 {
  input a: Bits(8);
  output y: S(N);
} {
  assign y = S(N).{ x: a };
}

module M2(N: UInt) where N == 16 {
  input a: Bits(16);
  output y: S(N);
} {
  assign y = S(N).{ x: a };
}

module M3(N: UInt) {
  input a: S(N);
  output y: Bits(N);
} {
  assign y = a.x;
}

module M4(N: UInt) {
  input a: S(N);
  output y: Bits(N);
} {
  assign y = a.x;
}
"#,
    );
    assert!(
        error_codes(&struct_checked).is_empty(),
        "expected zero errors for parameterized struct across modules, got: {:?}",
        struct_checked.diagnostics
    );

    let union_checked = check_single(
        r#"
union U(W: UInt) {
  A(Bits(W)),
  B,
}

module U1(N: UInt) where N == 8 {
  input a: Bits(8);
  output y: U(N);
} {
  assign y = U(N).A(a);
}

module U2(N: UInt) where N == 16 {
  input a: Bits(16);
  output y: U(N);
} {
  assign y = U(N).A(a);
}

module U3(N: UInt) {
  input a: U(N);
  output y: Bits(N);
} {
  comb {
    y = match a {
      A(v) => v,
      B => 0#N,
    };
  }
}

module U4(N: UInt) {
  input a: U(N);
  output y: Bits(N);
} {
  comb {
    y = match a {
      A(v) => v,
      B => 0#N,
    };
  }
}
"#,
    );
    assert!(
        error_codes(&union_checked).is_empty(),
        "expected zero errors for parameterized union across modules, got: {:?}",
        union_checked.diagnostics
    );
}

#[test]
fn logic_call_checks_ret_vs_external_conflict_and_avoids_duplicate_multi_assignment() {
    let ret_vs_ext = check_single(
        r#"
module M(t: Timing) {
  output x(t): Bits(8);
} {
  comb {
    let f = #[x]() -> output r(t): Bits(8) => {
      x = 1#8;
      2#8
    };
    x = f#();
  }
}
"#,
    );
    assert_eq!(
        error_codes(&ret_vs_ext),
        vec!["multi_assignment"],
        "expected single multi_assignment when LogicCall return target overlaps external assign, got: {:?}",
        ret_vs_ext.diagnostics
    );

    let local_prior = check_single(
        r#"
module M(t: Timing) {
  output y(t): Bits(8);
} {
  comb {
    logic x(t): Bits(8) = 0#8;
    let f = #[x]() => {
      x = 1#8;
    };
    f#();
    y = x;
  }
}
"#,
    );
    assert_eq!(
        error_codes(&local_prior),
        vec!["multi_assignment"],
        "expected single multi_assignment (not duplicate) for LogicCall after local init, got: {:?}",
        local_prior.diagnostics
    );

    let outer_prior = check_single(
        r#"
module M(t: Timing) {
  output x(t): Bits(8);
} {
  assign x = 0#8;
  comb {
    let f = #[x]() => {
      x = 1#8;
    };
    f#();
  }
}
"#,
    );
    assert_eq!(
        error_codes(&outer_prior),
        vec!["multi_assignment"],
        "expected single multi_assignment (not duplicate) for LogicCall after outer assign, got: {:?}",
        outer_prior.diagnostics
    );
}

#[test]
fn module_port_and_interface_collide_with_module_parameters() {
    let uint_param_collision = check_single(
        r#"
module M1(N: UInt) where N == 8 {
  input N: Bits(8);
  output y: Bits(N);
} {
  assign y = 0#8;
}
"#,
    );
    let m1_codes = error_codes(&uint_param_collision);
    assert!(
        m1_codes.contains(&"duplicate_declaration"),
        "expected duplicate_declaration for port colliding with UInt param, got: {:?}",
        uint_param_collision.diagnostics
    );
    assert!(
        !m1_codes.contains(&"type_mismatch"),
        "expected no cascade type_mismatch, got: {:?}",
        uint_param_collision.diagnostics
    );

    let timing_param_collision = check_single(
        r#"
module M2(t: Timing) {
  input t(t): Bits(8);
  output y(t): Bits(8);
} {
  assign y = 0#8;
}
"#,
    );
    let m2_codes = error_codes(&timing_param_collision);
    assert!(
        m2_codes.contains(&"duplicate_declaration"),
        "expected duplicate_declaration for port colliding with Timing param, got: {:?}",
        timing_param_collision.diagnostics
    );
    assert!(
        !m2_codes.contains(&"type_mismatch"),
        "expected no cascade type_mismatch, got: {:?}",
        timing_param_collision.diagnostics
    );

    let connect_port_ok = check_single(
        r#"
module M3() {
  input connect: Bits(1);
  output y: Bits(1);
} {
  assign y = connect;
}
"#,
    );
    assert!(
        error_codes(&connect_port_ok).is_empty(),
        "port named `connect` should be allowed, got: {:?}",
        connect_port_ok.diagnostics
    );

    let clock_port_collision = check_single(
        r#"
module M4(clk: Clock) {
  input clk(Dynamic(clk)): Bits(1);
  output y(Dynamic(clk)): Bits(1);
} {
  assign y = 0;
}
"#,
    );
    assert!(
        error_codes(&clock_port_collision).contains(&"clock_port_collision"),
        "expected clock_port_collision to be preserved, got: {:?}",
        clock_port_collision.diagnostics
    );

    let interface_clock_param_collision = check_single(
        r#"
interface Bus {
  req: Bits(1);
  output resp: Bits(1);
}
module M5(clk: Clock) {
  provides clk: Bus;
} {
  assign clk.resp = clk.req;
}
"#,
    );
    let m5_codes = error_codes(&interface_clock_param_collision);
    assert!(
        m5_codes.contains(&"duplicate_declaration"),
        "expected duplicate_declaration for interface colliding with Clock param, got: {:?}",
        interface_clock_param_collision.diagnostics
    );
    assert!(
        !m5_codes.contains(&"clock_port_collision"),
        "expected duplicate_declaration rather than clock_port_collision, got: {:?}",
        interface_clock_param_collision.diagnostics
    );
}

#[test]
fn comb_cycle_analysis_handles_repeated_reads_in_nested_if_and_for_and_feedthrough() {
    let acyclic = check_single(
        r#"
module AcyclicFor(t: Timing, cond: Bool) {
  input seed(t): Int(8);
  output stage(t): Array(Int(8), 4);
} {
  comb {
    stage[0] = seed;
    for i in 1..4 {
      if cond {
        stage[i] = stage[i - 1] + stage[i - 1] + stage[i - 1];
      } else {
        stage[i] = stage[i - 1] - stage[i - 1];
      }
    }
  }
}
"#,
    );
    assert!(
        error_codes(&acyclic).is_empty(),
        "expected zero errors for acyclic repeated-read loop, got: {:?}",
        acyclic.diagnostics
    );

    let cyclic = check_single(
        r#"
module CyclicFor(t: Timing) {
  input en(t): Bits(1);
  output stage(t): Array(Int(8), 4);
} {
  comb {
    for i in 0..4 {
      if en {
        if i == 0 {
          stage[i] = stage[3] + stage[3];
        } else {
          stage[i] = stage[i - 1] + stage[i - 1];
        }
      } else {
        stage[i] = stage[i];
      }
    }
  }
}
"#,
    );
    assert!(
        error_codes(&cyclic).contains(&"combinational_loop"),
        "expected combinational_loop for cyclic repeated-read loop, got: {:?}",
        cyclic.diagnostics
    );

    let feedthrough = check_single(
        r#"
module SubFeed(t: Timing) {
  input a(t): Int(8);
  output b(t): Int(8);
} {
  assign b = a + a + a;
}

module TopFeed(t: Timing) {
  output y(t): Int(8);
} {
  mod s = SubFeed(t);
  assign s.a = s.b + s.b;
  assign y = s.b;
}
"#,
    );
    assert!(
        error_codes(&feedthrough).contains(&"combinational_loop"),
        "expected combinational_loop for submodule feedthrough loop, got: {:?}",
        feedthrough.diagnostics
    );
}

// =============================================================================
// 16. Phase 3 Crossings: `Synchronize` and `withResetFrom`
// =============================================================================

#[test]
fn synchronize_valid_variants_and_control_reset_rules() {
    let ok = check_single(
        r#"
module ParamSync(n: UInt, w: UInt, clk_a: Clock, clk_b: Clock)
where n >= 2, w == 1 {
  input a(Dynamic(clk_a)): Bits(w);
  input en(Dynamic(clk_b)): Bits(1);
  input flag_int(Dynamic(clk_a)): Int(1);
  output reg y_default(Dynamic(clk_b)): Bits(1) noreset;
  output reg y_stages3(Dynamic(clk_b)): Bits(1) noreset;
  output y_sym(Dynamic(clk_b)): Bits(1);
  output y_int(Dynamic(clk_b)): Int(1);
  output y_same(Dynamic(clk_a)): Bits(1);
  output y_gated(Dynamic(clk_b)): Bits(1);
} {
  let g = clk_b.gate(en);
  assign y_sym = Synchronize(a, clk_b, stages: n);
  assign y_int = Synchronize(flag_int, clk_b);
  assign y_same = Synchronize(a, clk_a);
  assign y_gated = Synchronize(a, g);

  logic in_comb(Dynamic(clk_b)): Bits(1);
  comb {
    in_comb = Synchronize(a, clk_b, stages: 3);
  }
  seq clk_b {
    y_default = Synchronize(a, clk_b);
    y_stages3 = in_comb;
  }
}
"#,
    );
    assert!(
        ok.diagnostics.is_empty(),
        "expected zero errors and warnings, got: {:?}",
        ok.diagnostics
    );

    // Synchronizer flops themselves are exempt from §6.4 when driving an `if`,
    // while an unreset source-domain control register flowing through `Synchronize`
    // must still trigger `unreset_control_register`.
    let src_input_ctrl = check_single(
        r#"
module SyncCtrlFromInput(clk_a: Clock, clk_b: Clock) {
  input req_a(Dynamic(clk_a)): Bits(1);
  output reg q_b(Dynamic(clk_b)): Int(8) noreset;
} {
  logic req_b(Dynamic(clk_b)): Bits(1) = Synchronize(req_a, clk_b);
  seq clk_b {
    if req_b {
      q_b = q_b + 1#8;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&src_input_ctrl).is_empty(),
        "synchronizer flops reading a primary input must be exempt from §6.4: {:?}",
        src_input_ctrl.diagnostics
    );

    let unreset_src_reg = check_single(
        r#"
@top
module SyncUnresetSrcCtrl(clk_a: Clock(reset: sync), clk_b: Clock) {
  input trigger(Dynamic(clk_a)): Bits(1);
  output reg q_b(Dynamic(clk_b)): Int(8) noreset;
} {
  reg src_flag(Dynamic(clk_a)): Bits(1);
  seq clk_a {
    src_flag = trigger;
  }
  logic sync_flag(Dynamic(clk_b)): Bits(1) = Synchronize(src_flag, clk_b);
  seq clk_b {
    if sync_flag {
      q_b = q_b + 1#8;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&unreset_src_reg).contains(&"unreset_control_register"),
        "expected unreset_control_register across Synchronize, got: {:?}",
        unreset_src_reg.diagnostics
    );

    let resolved_src_ctrl = check_single(
        r#"
@top
module SyncResolvedSrcCtrl(clk_a: Clock(reset: sync), clk_b: Clock) {
  input trigger(Dynamic(clk_a)): Bits(1);
  output reg q_rst(Dynamic(clk_b)): Int(8) noreset;
  output reg q_noreset(Dynamic(clk_b)): Int(8) noreset;
} {
  reg src_rst(Dynamic(clk_a)): Bits(1) = 0#1;
  reg src_noreset(Dynamic(clk_a)): Bits(1) noreset;
  seq clk_a {
    src_rst = trigger;
    src_noreset = trigger;
  }
  seq clk_b {
    if Synchronize(src_rst, clk_b) {
      q_rst = q_rst + 1#8;
    }
    if Synchronize(src_noreset, clk_b) {
      q_noreset = q_noreset + 1#8;
    }
  }
}
"#,
    );
    assert!(
        error_codes(&resolved_src_ctrl).is_empty(),
        "reset or noreset on source register should satisfy §6.4: {:?}",
        resolved_src_ctrl.diagnostics
    );
}

#[test]
fn synchronize_rejects_invalid_stages_widths_constants_and_crossings() {
    let stages_one = check_single(
        r#"
module StagesOne(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Bits(1);
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(a, clk_b, stages: 1);
}
"#,
    );
    assert!(
        error_codes(&stages_one).contains(&"argument_invariant_error"),
        "{:?}",
        stages_one.diagnostics
    );

    let stages_zero = check_single(
        r#"
module StagesZero(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Bits(1);
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(a, clk_b, stages: 0);
}
"#,
    );
    assert!(
        error_codes(&stages_zero).contains(&"argument_invariant_error"),
        "{:?}",
        stages_zero.diagnostics
    );

    let stages_unconstrained = check_single(
        r#"
module StagesUnconstrained(n: UInt, clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Bits(1);
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(a, clk_b, stages: n);
}
"#,
    );
    assert!(
        error_codes(&stages_unconstrained).contains(&"argument_invariant_error"),
        "{:?}",
        stages_unconstrained.diagnostics
    );

    let multi_bit = check_single(
        r#"
module MultiBit(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Bits(8);
  output y(Dynamic(clk_b)): Bits(8);
} {
  assign y = Synchronize(a, clk_b);
}
"#,
    );
    assert!(
        error_codes(&multi_bit).contains(&"type_mismatch"),
        "{:?}",
        multi_bit.diagnostics
    );

    let sym_width = check_single(
        r#"
module SymWidth(w: UInt, clk_a: Clock, clk_b: Clock) where w >= 1 {
  input a(Dynamic(clk_a)): Bits(w);
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(a, clk_b);
}
"#,
    );
    assert!(
        error_codes(&sym_width).contains(&"type_mismatch"),
        "{:?}",
        sym_width.diagnostics
    );

    let struct_arg = check_single(
        r#"
struct Pair { a: Bits(1); }
module NonScalar(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Pair;
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(a, clk_b);
}
"#,
    );
    assert!(
        error_codes(&struct_arg).contains(&"type_mismatch"),
        "{:?}",
        struct_arg.diagnostics
    );

    let const_input = check_single(
        r#"
module ConstSync(clk_b: Clock) {
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(1#1, clk_b);
}
"#,
    );
    assert!(
        error_codes(&const_input).contains(&"synchronize_of_constant"),
        "{:?}",
        const_input.diagnostics
    );

    let bad_extra_args = check_single(
        r#"
module BadArgs(clk_a: Clock, clk_b: Clock) {
  input a(Dynamic(clk_a)): Bits(1);
  output y(Dynamic(clk_b)): Bits(1);
} {
  assign y = Synchronize(a, clk_b, stages: 2, stages: 3, foo: 1);
}
"#,
    );
    assert!(
        error_codes(&bad_extra_args).contains(&"invalid_synchronize_argument"),
        "{:?}",
        bad_extra_args.diagnostics
    );

    let missing_arg = check_single(
        r#"
module MissingArg(clk_a: Clock) {
  input a(Dynamic(clk_a)): Bits(1);
  output y(Dynamic(clk_a)): Bits(1);
} {
  assign y = Synchronize(a);
}
"#,
    );
    assert!(
        error_codes(&missing_arg).contains(&"argument_count_mismatch"),
        "{:?}",
        missing_arg.diagnostics
    );

    let wrong_dst_clock = check_single(
        r#"
module WrongDstClock(clk_a: Clock, clk_b: Clock, clk_c: Clock) {
  input a(Dynamic(clk_a)): Bits(1);
  output reg y(Dynamic(clk_c)): Bits(1) noreset;
} {
  seq clk_c {
    y = Synchronize(a, clk_b);
  }
}
"#,
    );
    assert!(
        error_codes(&wrong_dst_clock).contains(&"clock_domain_mismatch"),
        "{:?}",
        wrong_dst_clock.diagnostics
    );
}

#[test]
fn with_reset_from_valid_patterns_and_clock_interop() {
    // 1. Async and sync `@top` reset sources, child reset satisfaction, free interop between
    //    `clk_b` and `clk_b.withResetFrom(clk_a)` (for both SingleCycle and Dynamic),
    //    deduplicated repeated `withResetFrom`, ModuleIo::Let, and chaining into `clk_c`.
    let top_ok = check_single(
        r#"
module ChildWithReset(clk: Clock) where clk.hasReset {
  input inc(Dynamic(clk)): Bits(1);
  output reg cnt(Dynamic(clk)): Int(8) = 0#8;
} {
  seq clk {
    if inc {
      cnt = cnt + 1#8;
    }
  }
}

module PipeOnTiming(t: Timing) {
  input x(t): Int(8);
  output y(t + 1): Int(8);
} {
  assign y = Reg(x, reset: 0#8);
}

@top
module TopAsyncSrc(clk_a: Clock(reset: async), clk_b: Clock, clk_c: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  let t_b = Timing(clk_b);
  let t_br = Timing(clk_b_r);
  input inc_b(Dynamic(clk_b)): Bits(1);
  input x_b(t_b): Int(8);
  input x_br(t_br): Int(8);
  output reg q_io(Dynamic(clk_b_r)): Int(8) = 0#8;
  output q_child(Dynamic(clk_b)): Int(8);
  output q_single_cycle(t_b + 1): Int(8);
  output q_pipe(Dynamic(clk_b)): Int(8);
  output q_chain(Dynamic(clk_c)): Int(8);
} {
  mod child = ChildWithReset(clk_b.withResetFrom(clk_a));
  mod pipe = PipeOnTiming(t_br);
  reg state_b(Dynamic(clk_b_r)): Int(8) = 5#8;
  reg r_plain(t_b + 1): Int(8) noreset;
  let clk_c_r = clk_c.withResetFrom(clk_b_r);
  reg state_c(Dynamic(clk_c_r)): Int(8) = 9#8;

  assign pipe.x = x_br;
  assign q_pipe = pipe.y;

  assign child.inc = inc_b;
  assign q_child = child.cnt;

  seq clk_b_r {
    r_plain = x_b + 1#8;
    q_io = state_b + x_b;
    state_b = state_b + 1#8;
  }
  assign q_single_cycle = r_plain;

  seq clk_c_r {
    state_c = state_c + 1#8;
  }
  assign q_chain = state_c;
}

@top
module TopSyncSrc(clk_a: Clock(reset: sync), clk_b: Clock) {
  input d(Dynamic(clk_b)): Int(8);
  output q(Dynamic(clk_b)): Int(8);
} {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  logic d_r(Dynamic(clk_b_r)): Int(8) = d;
  assign q = Reg(d_r, reset: 1#8);
}

module SymbolicWithResetFrom(src: Clock, dst: Clock) where src.hasReset {
  let dst_r = dst.withResetFrom(src);
  input en(Dynamic(dst_r)): Bits(1);
  let g1 = dst.gate(en).withResetFrom(src);
  let g2 = dst.withResetFrom(src).gate(en);
  output reg q_gated_order1(Dynamic(g1)): Int(8) = 0#8;
  output q_gated_order2(Dynamic(dst)): Int(8);
} {
  reg r_g2(Dynamic(g2)): Int(8) = 0#8;
  mod c1 = ChildWithReset(g1);
  mod c2 = ChildWithReset(g2);
  assign c1.inc = en;
  assign c2.inc = en;
  seq g1 {
    q_gated_order1 = c1.cnt;
  }
  seq g2 {
    r_g2 = c2.cnt;
  }
  assign q_gated_order2 = r_g2;
}
"#,
    );
    assert!(
        top_ok.diagnostics.is_empty(),
        "expected zero errors and warnings (including no ineffective_reset), got: {:?}",
        top_ok.diagnostics
    );

    // Control: without `withResetFrom`, resetting a reg on a resetless `@top` clock warns.
    let warn_without = check_single(
        r#"
@top
module PlainResetWarn(clk_b: Clock) {
  input d(Dynamic(clk_b)): Int(8);
  output reg q(Dynamic(clk_b)): Int(8) = 0#8;
} {
  seq clk_b { q = d; }
}
"#,
    );
    assert!(
        warning_codes(&warn_without).contains(&"ineffective_reset"),
        "{:?}",
        warn_without.diagnostics
    );
}

#[test]
fn with_reset_from_rejects_invalid_sources_targets_args_and_clock_eq() {
    // 1. `@top` resetless source -> `clock_has_no_reset`
    let top_no_src_rst = check_single(
        r#"
@top
module TopNoSrcRst(clk_a: Clock, clk_b: Clock) {
  output reg q(Dynamic(clk_b)): Bits(1) = 0#1;
} {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  seq clk_b_r { q = 1#1; }
}
"#,
    );
    assert!(
        error_codes(&top_no_src_rst).contains(&"clock_has_no_reset"),
        "{:?}",
        top_no_src_rst.diagnostics
    );

    // 2. Non-`@top` symbolic source missing `where src.hasReset` -> `clock_has_no_reset`
    let sym_no_src_rst = check_single(
        r#"
module SymNoSrcRst(src: Clock, dst: Clock) {
  let dst_r = dst.withResetFrom(src);
  output reg q(Dynamic(dst_r)): Bits(1) = 0#1;
} {
  seq dst_r { q = 1#1; }
}
"#,
    );
    assert!(
        error_codes(&sym_no_src_rst).contains(&"clock_has_no_reset"),
        "{:?}",
        sym_no_src_rst.diagnostics
    );

    // 3. Target already has reset -> `clock_already_has_reset` (including self & double wrap)
    let self_reset = check_single(
        r#"
@top
module SelfReset(clk_a: Clock(reset: async)) {
  output reg q(Dynamic(clk_a)): Bits(1) = 0#1;
} {
  let bad = clk_a.withResetFrom(clk_a);
  seq bad { q = 1#1; }
}
"#,
    );
    assert!(
        error_codes(&self_reset).contains(&"clock_already_has_reset"),
        "{:?}",
        self_reset.diagnostics
    );

    let double_wrap = check_single(
        r#"
@top
module DoubleWrap(clk_a: Clock(reset: async), clk_b: Clock, clk_c: Clock(reset: sync)) {
  output reg q(Dynamic(clk_b)): Bits(1) = 0#1;
} {
  let b1 = clk_b.withResetFrom(clk_a);
  let b2 = b1.withResetFrom(clk_c);
  seq b2 { q = 1#1; }
}
"#,
    );
    assert!(
        error_codes(&double_wrap).contains(&"clock_already_has_reset"),
        "{:?}",
        double_wrap.diagnostics
    );

    // 4. Non-clock argument -> `invalid_clock`
    let non_clock_arg = check_single(
        r#"
module NonClockArg(clk_b: Clock) {
  output q(Dynamic(clk_b)): Bits(1);
} {
  let bad = clk_b.withResetFrom(1);
  assign q = 0#1;
}
"#,
    );
    assert!(
        error_codes(&non_clock_arg).contains(&"invalid_clock"),
        "{:?}",
        non_clock_arg.diagnostics
    );

    // 5. `where c1 == c2` rejects `(clk_b, clk_b_r)` while accepting `(clk_b_r, clk_b_r)`
    let clock_eq_mismatch = check_single(
        r#"
module RequireEq(c1: Clock, c2: Clock) where c1 == c2 {
  input x(Dynamic(c1)): Bits(1);
  output y(Dynamic(c2)): Bits(1);
} {
  assign y = x;
}

@top
module TestEq(clk_a: Clock(reset: async), clk_b: Clock) {
  input x(Dynamic(clk_b)): Bits(1);
  output y_bad(Dynamic(clk_b)): Bits(1);
  output y_ok(Dynamic(clk_b)): Bits(1);
} {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  mod bad = RequireEq(clk_b, clk_b_r);
  mod ok = RequireEq(clk_b_r, clk_b_r);
  assign bad.x = x;
  assign ok.x = x;
  assign y_bad = bad.y;
  assign y_ok = ok.y;
}
"#,
    );
    let eq_errs: Vec<_> = clock_eq_mismatch
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(
        eq_errs.len(),
        1,
        "expected exactly 1 argument_invariant_error on `(clk_b, clk_b_r)`, got: {:?}",
        clock_eq_mismatch.diagnostics
    );
    assert_eq!(eq_errs[0].code, "argument_invariant_error");
}

// =============================================================================
// Divided clocks (`c.divide(k [, phase: p])`, `t.on(c2)`, §4.1-§4.5)
// =============================================================================

#[test]
fn clock_families_divide_on_aligned_crossings_and_where_clauses() {
    // 1. Valid aligned crossings: `Downsample` (§4.3), `Upsample`, phase-shifted mod-4 -> mod-2,
    //    `c.divide(1) == c`, composition `(k1*k2, k1*p2 + p1)`, symbolic `k`, chained out-of-order
    //    `where` clauses, `Dynamic` crossings, `hasReset` propagation, `.gate`/`.withResetFrom`,
    //    and hover display in local divided-clock cycles.
    let ok = r#"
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

module SymDownsample(k: UInt, ts: Timing, fast: Clock)
where k >= 1, ts.clock == fast.divide(k) {
  input x(ts.on(fast)): Int(8);
  output reg y(ts + 1): Int(8) noreset;
} {
  seq ts.clock {
    y = x;
  }
}

module ChainedDiv(tb: Timing, fast: Clock, b: Clock, a: Clock)
where tb.clock == b, b == a.divide(3), a == fast.divide(2) {
  input x(tb.on(fast)): Int(8);
  output reg y(tb + 1): Int(8) noreset;
} {
  seq b {
    y = x;
  }
}

module RequireResetDiv(slow: Clock) where slow.hasReset {
  input x(Dynamic(slow)): Int(8);
  output reg y(Dynamic(slow)): Int(8) = 0#8;
} {
  seq slow {
    y = x;
  }
}

@top
module TopDivOk(
  fast: Clock(reset: sync),
  aux: Clock,
) {
  let slow = fast.divide(2);
  let ts = Timing(slow);
  let tf = ts.on(fast);
  let d4 = fast.divide(4);
  let t4 = Timing(d4);
  let d6 = fast.divide(6);
  let t6 = Timing(d6);
  let d4_p1 = fast.divide(4, phase: 1);
  let d2_p1 = fast.divide(2, phase: 1);
  let td4 = Timing(d4_p1);

  input en(Dynamic(fast)): Bits(1);
  input x(Dynamic(fast)): Int(8);
  input x_s(tf): Int(8);
  input x_4(t4.on(fast)): Int(8);
  input x_6(t6.on(fast)): Int(8);
  input x_d4p1(td4.on(fast)): Int(8);
  output y_down(Dynamic(fast)): Int(8);
  output y_up_reg(Dynamic(fast)): Int(8);
  output y_up_comb(Dynamic(fast)): Int(8);
  output y_sym(Dynamic(fast)): Int(8);
  output y_chain(Dynamic(fast)): Int(8);
  output y_phase(Dynamic(fast)): Int(8);
  output y_dyn(Dynamic(fast)): Int(8);
  output y_rst(Dynamic(fast)): Int(8);
  output y_aux(Dynamic(aux)): Int(8);
} {
  reg fast_reg(tf + 1): Int(8) = 0#8;
  seq fast {
    fast_reg = x_s;
  }

  // Compile-time clock identities: divide(1) and composition formulas.
  let _id_ok = if fast.divide(1) == fast { 1#1 } else { 0#1 };
  let _comp1 = if fast.divide(2).divide(3) == fast.divide(6) { 1#1 } else { 0#1 };
  let _comp2 = if fast.divide(2, phase: 1).divide(2, phase: 1) == fast.divide(4, phase: 3) {
    1#1
  } else {
    0#1
  };
  logic slow_sig(ts): Int(8) = x_s;
  let ts_back = tf.on(slow);
  logic slow_back(ts_back): Int(8) = slow_sig;

  mod down = Downsample(ts, fast);
  assign down.x = x_s;

  mod up = Upsample(ts + 1, fast);
  assign up.x = down.y;

  mod sym = SymDownsample(4, t4, fast);
  assign sym.x = x_4;

  mod chain = ChainedDiv(t6, fast, d6, fast.divide(2));
  assign chain.x = x_6;

  // Phase-shifted aligned crossing: div4(phase: 1) ticks at n mod 4 == 1, which falls on div2(phase: 1).
  reg r_d4(td4 + 1): Int(8) = 0#8;
  reg r_d2((td4 + 1).on(d2_p1) + 1): Int(8) = 0#8;
  seq d4_p1 { r_d4 = x_d4p1; }
  seq d2_p1 { r_d2 = r_d4; }

  // Dynamic crossing between fast and slow (including SingleCycle fast -> Dynamic slow).
  reg slow_dyn(Dynamic(slow)): Int(8) = 0#8;
  seq slow {
    slow_dyn = fast_reg;
  }

  // `hasReset` propagates through `where` division and `withResetFrom`.
  mod r_child = RequireResetDiv(slow);
  assign r_child.x = slow_back;
  let aux_div = aux.divide(2).withResetFrom(fast);
  reg r_aux(Dynamic(aux_div)): Int(8) = 0#8;
  seq aux_div { r_aux = 7#8; }

  // Divided + gated runs in the same family as fast.
  let div_gated = fast.divide(2).gate(en);
  reg r_dg(Dynamic(div_gated)): Int(8) = 0#8;
  seq div_gated { r_dg = x; }

  assign y_down = down.y + r_dg;
  assign y_up_reg = up.y;
  assign y_up_comb = up.comb_out;
  assign y_sym = sym.y;
  assign y_chain = chain.y;
  assign y_phase = r_d2;
  assign y_dyn = slow_dyn;
  assign y_rst = r_child.y;
  assign y_aux = r_aux;
}
"#;
    let checked = check_single(ok);
    assert!(
        error_codes(&checked).is_empty(),
        "unexpected errors: {:?}",
        checked.diagnostics
    );

    // Hover on `y` in `Downsample` shows `ts + 1` in slow-clock cycles, not `ts + 2`.
    let y_decl_pos = ok.find("output reg y(ts + 1)").unwrap() + "output reg ".len();
    let y_hover = checked
        .hovers
        .iter()
        .find(|h| h.span.start <= y_decl_pos && y_decl_pos < h.span.end)
        .expect("hover on Downsample.y");
    assert!(
        y_hover.detail.contains("ts + 1 (on ts.clock)"),
        "expected divided-clock hover `ts + 1 (on ts.clock)`, got: {y_hover:?}"
    );
}

#[test]
fn clock_families_reject_invalid_divide_unaligned_crossings_and_bad_where() {
    let cases: &[(&str, &str)] = &[
        // 1. Divisor 0 -> argument_invariant_error.
        (
            r#"
@top module DivZero(clk: Clock) {
  output o(Dynamic(clk)): Bits(1);
} {
  let bad = clk.divide(0);
  assign o = 0#1;
}
"#,
            "argument_invariant_error",
        ),
        // 2. Phase >= k -> argument_invariant_error.
        (
            r#"
@top module PhaseOob(clk: Clock) {
  output o(Dynamic(clk)): Bits(1);
} {
  let bad = clk.divide(4, phase: 4);
  assign o = 0#1;
}
"#,
            "argument_invariant_error",
        ),
        // 3. Symbolic phase without `p < k` bound -> argument_invariant_error.
        (
            r#"
module SymPhaseBad(p: UInt, clk: Clock) {
  output o(Dynamic(clk)): Bits(1);
} {
  let bad = clk.divide(2, phase: p);
  assign o = 0#1;
}
"#,
            "argument_invariant_error",
        ),
        // 4. Unknown named argument on divide -> invalid_divide_argument.
        (
            r#"
@top module BadNamedArg(clk: Clock) {
  output o(Dynamic(clk)): Bits(1);
} {
  let bad = clk.divide(2, offset: 1);
  assign o = 0#1;
}
"#,
            "invalid_divide_argument",
        ),
        // 5. `.on` to an unrelated clock -> clock_domain_mismatch.
        (
            r#"
@top module OnUnrelated(a: Clock, b: Clock) {
  output o(Dynamic(b)): Bits(1);
} {
  let t = Timing(a);
  logic w(t.on(b)): Bits(1) = 1#1;
  assign o = w;
}
"#,
            "clock_domain_mismatch",
        ),
        // 6. `.on` to a gated clock -> clock_domain_mismatch.
        (
            r#"
@top module OnGated(a: Clock) {
  input en(Dynamic(a)): Bits(1);
  output o(Dynamic(a)): Bits(1);
} {
  let g = a.gate(en);
  let t = Timing(a);
  logic w(t.on(g)): Bits(1) = 1#1;
  assign o = w;
}
"#,
            "clock_domain_mismatch",
        ),
        // 7. `(ts.on(fast) + 1).on(slow)` when slow ticks every 2 fast cycles -> unaligned_clock_crossing.
        (
            r#"
@top module UnalignedOn(fast: Clock) {
  output o(Dynamic(fast)): Bits(1);
} {
  let slow = fast.divide(2);
  let ts = Timing(slow);
  let bad = (ts.on(fast) + 1).on(slow);
  logic w(bad): Bits(1) = 1#1;
  assign o = w;
}
"#,
            "unaligned_clock_crossing",
        ),
        // 8. Seq capture 1 fast cycle after slow edge into slow register -> unaligned_clock_crossing.
        (
            r#"
module BadDownsample(ts: Timing, fast: Clock)
where ts.clock == fast.divide(2) {
  input x(ts.on(fast) + 1): Int(8);
  output reg y(ts + 1): Int(8) noreset;
} {
  seq ts.clock {
    y = x;
  }
}
"#,
            "unaligned_clock_crossing",
        ),
        // 9. `div2(phase: 0)` -> `div4(phase: 0)` fails (2 does not divide 4 the other way).
        (
            r#"
@top module Div2ToDiv4Bad(fast: Clock) {
  output y(Dynamic(fast)): Int(8);
} {
  let d2 = fast.divide(2);
  let d4 = fast.divide(4);
  let t2 = Timing(d2);
  let t4 = Timing(d4);
  reg r2(t2 + 1): Int(8) noreset;
  reg r4(t4 + 1): Int(8) noreset;
  seq d2 { r2 = 1#8; }
  seq d4 { r4 = r2; }
  assign y = r4;
}
"#,
            "unaligned_clock_crossing",
        ),
        // 10. Instantiating `Downsample` with `divide(3)` instead of `divide(2)` -> argument_invariant_error.
        (
            r#"
module Down2(ts: Timing, fast: Clock)
where ts.clock == fast.divide(2) {
  input x(ts.on(fast)): Int(8);
  output reg y(ts + 1): Int(8) noreset;
} {
  seq ts.clock { y = x; }
}
@top module BadInst(fast: Clock) {
  input x(Dynamic(fast)): Int(8);
  output y(Dynamic(fast)): Int(8);
} {
  mod d = Down2(Timing(fast.divide(3)), fast);
  assign d.x = x;
  assign y = d.y;
}
"#,
            "argument_invariant_error",
        ),
        // 11. Contradictory `where` dividing the same clock two incompatible ways -> unsatisfiable_where_clause.
        (
            r#"
module ContraDiv(fast: Clock, slow: Clock)
where slow == fast.divide(2), slow == fast.divide(3) {
  output o(Dynamic(fast)): Bits(1);
} {
  assign o = 0#1;
}
"#,
            "unsatisfiable_where_clause",
        ),
        // 12. Crossing between `c.divide(2)` and `c.divide(2).gate(en)` single-cycle -> clock_domain_mismatch.
        (
            r#"
@top module DivVsDivGated(clk: Clock) {
  input en(Dynamic(clk)): Bits(1);
  output y(Dynamic(clk)): Int(8);
} {
  let d2 = clk.divide(2);
  let td = Timing(d2);
  let dg = d2.gate(en);
  reg r(Timing(dg) + 1): Int(8) noreset;
  seq dg { r = 1#8; }
  reg dst(td + 1): Int(8) noreset;
  seq d2 { dst = r; }
  assign y = dst;
}
"#,
            "clock_domain_mismatch",
        ),
        // 13. Combinational read of `ts.on(fast) + 1` in `ts` fails (both time & unaligned) -> timing_mismatch.
        (
            r#"
@top module UnalignedCombRead(fast: Clock) {
  output y(Dynamic(fast)): Int(8);
} {
  let slow = fast.divide(2);
  let ts = Timing(slow);
  reg xf(ts.on(fast) + 1): Int(8) noreset;
  seq fast { xf = 1#8; }
  logic bad(ts): Int(8) = xf;
  assign y = bad;
}
"#,
            "timing_mismatch",
        ),
        // 14. Symbolic divisor k >= 2 capturing at `ts.on(fast) + 1` fails -> unaligned_clock_crossing.
        (
            r#"
module SymUnalignedCapture(k: UInt, ts: Timing, fast: Clock)
where k >= 2, ts.clock == fast.divide(k) {
  input x(ts.on(fast) + 1): Int(8);
  output reg y(ts + 1): Int(8) noreset;
} {
  seq ts.clock {
    y = x;
  }
}
"#,
            "unaligned_clock_crossing",
        ),
    ];

    for (idx, (src, expected_code)) in cases.iter().enumerate() {
        let checked = check_single(src);
        let codes = error_codes(&checked);
        assert!(
            codes.contains(expected_code),
            "case #{idx} expected error `{expected_code}`, got {:?}\nsource:\n{src}",
            checked.diagnostics
        );
    }
}

#[test]
fn module_clock_outputs_external_pll_osc_and_ide_info() {
    // 1. Positive checks: RTL `ClockDiv`, external `Pll`, external `Osc` + `withResetFrom`,
    //    `Synchronize` across independent oscillators, and aligned crossings on outputs.
    let ok = r#"
module ClockDiv(clk_in: Clock) {
  output clk_out: Clock = clk_in.divide(4);
  output reg phase_q(Dynamic(clk_out)): Int(8) = 0#8;
} {
  seq clk_out { phase_q = phase_q + 1#8; }
}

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

module RequireReset(c: Clock) where c.hasReset {
  output reg q(Dynamic(c)): Bits(1) = 0#1;
} {
  seq c { q = 1#1; }
}

@top
module Top(sys: Clock(reset: sync)) {
  let t_div4 = Timing(sys.divide(4));
  let t_pll2 = Timing(sys.divide(2));
  input x4(t_div4.on(sys)): Int(8);
  input x2(t_pll2.on(sys)): Int(8);
  output y(Dynamic(sys)): Int(8);
  output osc_out(Dynamic(sys)): Bits(1);
} {
  mod div = ClockDiv(sys);
  reg cap_div(t_div4 + 1): Int(8) = 0#8;
  seq div.clk_out { cap_div = x4; }
  reg cap_div_dyn(Dynamic(div.clk_out)): Int(8) = 0#8;
  seq div.clk_out { cap_div_dyn = cap_div; }

  mod pll = Pll(sys);
  mod req_pll = RequireReset(pll.clk_out);
  reg cap_pll(t_pll2 + 1): Int(8) = 0#8;
  seq pll.clk_out { cap_pll = x2; }
  reg cap_pll_dyn(Dynamic(pll.clk_out)): Int(8) = 0#8;
  seq pll.clk_out { cap_pll_dyn = cap_pll; }

  mod osc1 = Osc();
  mod osc2 = Osc();
  let c1 = osc1.clk_out.withResetFrom(sys);
  let c2 = osc2.clk_out.withResetFrom(sys);
  reg r1(Dynamic(c1)): Bits(1) = 0#1;
  seq c1 { r1 = 1#1; }
  let r1_s = Synchronize(r1, c2);
  reg r2(Dynamic(c2)): Bits(1) = 0#1;
  seq c2 { r2 = r1_s; }

  assign y = cap_div_dyn + cap_pll_dyn + div.phase_q + (if req_pll.q == 1#1 { 1#8 } else { 0#8 });
  assign osc_out = Synchronize(r2, sys);
}
"#;
    let ok_checked = check_single_with_opts(
        ok,
        &CheckOptions {
            collect_ide_info: true,
            ..CheckOptions::default()
        },
    );
    assert!(
        ok_checked.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        ok_checked.diagnostics
    );
    assert!(
        ok_checked
            .hovers
            .iter()
            .any(|h| h.title.contains("clk_out: Clock")),
        "expected ClockOutput hover title in {:?}",
        ok_checked.hovers
    );
    assert!(
        ok_checked
            .dot_targets
            .iter()
            .any(|d| d.members.iter().any(|c| c.label == "clk_out")),
        "expected `clk_out` dot completion in {:?}",
        ok_checked.dot_targets
    );

    // 2. Undeclared external oscillator starts with `hasReset == false`.
    let osc_no_reset = check_single(
        r#"
module Osc() {
  output clk_out: Clock;
} {
  external(clk_out);
}
@top module Top(sys: Clock(reset: sync)) {
  output out(Dynamic(sys)): Bits(1);
} {
  mod osc = Osc();
  reg r(Dynamic(osc.clk_out)): Bits(1) = 1#1;
  seq osc.clk_out { r = 0#1; }
  assign out = Synchronize(r, sys);
}
"#,
    );
    assert!(
        warning_codes(&osc_no_reset).contains(&"ineffective_reset"),
        "expected ineffective_reset warning, got {:?}",
        osc_no_reset.diagnostics
    );

    // 3. Negative checks for clock outputs, PLL alignment, and oscillator family isolation.
    let err_cases: &[(&str, &str)] = &[
        // Misaligned capture from sys at phase +1 into ClockDiv(divide: 4).
        (
            r#"
module ClockDiv(clk_in: Clock) {
  output clk_out: Clock = clk_in.divide(4);
} {}
@top module Bad(sys: Clock) {
  let t = Timing(sys.divide(4));
  input x_bad(t.on(sys) + 1): Int(8);
  output y(Dynamic(sys)): Int(8);
} {
  mod div = ClockDiv(sys);
  reg dst(t + 1): Int(8) noreset;
  seq div.clk_out { dst = x_bad; }
  assign y = dst;
}
"#,
            "unaligned_clock_crossing",
        ),
        // Misaligned capture from sys into Pll(divide: 2).
        (
            r#"
module Pll(clk_in: Clock) {
  output clk_out: Clock(family: clk_in, divide: 2);
} { external(clk_in, clk_out); }
@top module Bad(sys: Clock) {
  let t = Timing(sys.divide(2));
  input x_bad(t.on(sys) + 1): Int(8);
  output y(Dynamic(sys)): Int(8);
} {
  mod pll = Pll(sys);
  reg dst(t + 1): Int(8) noreset;
  seq pll.clk_out { dst = x_bad; }
  assign y = dst;
}
"#,
            "unaligned_clock_crossing",
        ),
        // Two instances of `Osc` have distinct fresh clock families -> clock_domain_mismatch.
        (
            r#"
module Osc() {
  output clk_out: Clock;
} { external(clk_out); }
@top module Bad() {
  output y: Bits(1);
} {
  mod o1 = Osc();
  mod o2 = Osc();
  reg r1(Dynamic(o1.clk_out)): Bits(1) noreset;
  seq o1.clk_out { r1 = 1#1; }
  reg r2(Dynamic(o2.clk_out)): Bits(1) noreset;
  seq o2.clk_out { r2 = r1; }
  assign y = 0#1;
}
"#,
            "clock_domain_mismatch",
        ),
        // Non-external bare clock output -> invalid_clock_output.
        (
            "module Bad(c: Clock) { output clk_out: Clock; } {}",
            "invalid_clock_output",
        ),
        // Non-external trusted Clock(...) -> invalid_clock_output.
        (
            "module Bad(c: Clock) { output clk_out: Clock(family: c, divide: 2); } {}",
            "invalid_clock_output",
        ),
        // External with `= expr` -> invalid_clock_output.
        (
            "module Bad(c: Clock) { output clk_out: Clock = c.divide(2); } { external(c, clk_out); }",
            "invalid_clock_output",
        ),
        // Both Clock(...) and `= expr` -> invalid_clock_output.
        (
            "module Bad(c: Clock) { output clk_out: Clock(family: c, divide: 2) = c.divide(2); } {}",
            "invalid_clock_output",
        ),
        // External Clock(...) missing divide -> invalid_clock_output.
        (
            "module Bad(c: Clock) { output clk_out: Clock(family: c); } { external(c, clk_out); }",
            "invalid_clock_output",
        ),
        // External Clock(...) invalid phase >= divide -> argument_invariant_error.
        (
            "module Bad(c: Clock) { output clk_out: Clock(family: c, divide: 2, phase: 2); } { external(c, clk_out); }",
            "argument_invariant_error",
        ),
        // `input bad: Clock` still emits `clock_not_logic_type`.
        (
            "module Bad(c: Clock) { input bad: Clock; } {}",
            "clock_not_logic_type",
        ),
    ];

    for (idx, (src, expected_code)) in err_cases.iter().enumerate() {
        let checked = check_single(src);
        let codes = error_codes(&checked);
        assert!(
            codes.contains(expected_code),
            "case #{idx} expected error `{expected_code}`, got {:?}\nsource:\n{src}",
            checked.diagnostics
        );
    }
}

#[test]
fn multibit_cdc_unsafe_cross_and_gray_sync_pass_and_fail() {
    let ok_src = r#"
struct Pkt {
  tag: Bits(4),
  data: Int(12),
}

module SymGray(W: UInt, src_clk: Clock, dst_clk: Clock)
where W >= 1 {
  input cnt(Dynamic(src_clk)): Int(W);
  output reg q(Dynamic(dst_clk)): Int(W) noreset;
} {
  seq dst_clk {
    q = GraySync(cnt, dst_clk, stages: 3);
  }
}

@top
module Top(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  input pkt_a(Dynamic(clk_a)): Pkt;
  input arr_a(Dynamic(clk_a)): Array(Bits(8), 2);
  input tok_a(Dynamic(clk_a)): Bits(0);
  input loop_in(Dynamic(clk_a)): Bits(1);
  output reg pkt_b(Dynamic(clk_b)): Pkt noreset;
  output arr_b(Dynamic(clk_b)): Array(Bits(8), 2);
  output tok_b(Dynamic(clk_b)): Bits(0);
  output gray8(Dynamic(clk_b)): Int(8);
  output gray1(Dynamic(clk_b)): Bits(1);
  output gray_sym(Dynamic(clk_b)): Int(6);
  output loop_out(Dynamic(clk_a)): Bits(1);
} {
  seq clk_b {
    pkt_b = UnsafeCross(pkt_a, clk_b, stages: 2);
  }
  assign {
    arr_b = UnsafeCross(arr_a, clk_b);
    tok_b = UnsafeCross(tok_a, clk_b);
  }

  reg cnt(Dynamic(clk_a)): Int(8) = 0#8;
  reg bit1(Dynamic(clk_a)): Bits(1) = 0#1;
  reg cnt6(Dynamic(clk_a)): Int(6) = 0#6;
  seq clk_a {
    cnt = cnt + 1#8;
    bit1 = ~bit1;
    cnt6 = cnt6 + 1#6;
  }
  reg g8_q(Dynamic(clk_b)): Int(8) noreset;
  reg g1_q(Dynamic(clk_b)): Bits(1) noreset;
  seq clk_b {
    g8_q = GraySync(cnt, clk_b);
    g1_q = GraySync(bit1, clk_b, stages: 3);
  }
  mod sg = SymGray(6, clk_a, clk_b);
  assign {
    sg.cnt = cnt6;
    gray8 = g8_q;
    gray1 = g1_q;
    gray_sym = sg.q;
  }

  // `UnsafeCross(..., stages: 1)` breaks combinational loops across domains.
  logic ca(Dynamic(clk_a)): Bits(1);
  logic cb(Dynamic(clk_b)): Bits(1);
  assign {
    cb = UnsafeCross(ca, clk_b);
    ca = loop_in | UnsafeCross(cb, clk_a, stages: 1);
    loop_out = ca;
  }
}
"#;
    let checked = check_single(ok_src);
    assert!(
        !checked.has_errors(),
        "unexpected errors: {:?}",
        checked.diagnostics
    );

    let err_cases = [
        // Constant passed to UnsafeCross -> unsafe_cross_of_constant
        (
            r#"
@top module Bad(clk_b: Clock) { output y(Dynamic(clk_b)): Bits(8); } {
  assign y = UnsafeCross(5#8, clk_b);
}
"#,
            "unsafe_cross_of_constant",
        ),
        // `UnsafeCross` default stages: 0 does NOT break comb loops
        (
            r#"
@top module Bad(clk_a: Clock, clk_b: Clock) { output y(Dynamic(clk_a)): Bits(1); } {
  logic ca(Dynamic(clk_a)): Bits(1);
  logic cb(Dynamic(clk_b)): Bits(1);
  assign {
    cb = UnsafeCross(ca, clk_b);
    ca = UnsafeCross(cb, clk_a);
    y = ca;
  }
}
"#,
            "combinational_loop",
        ),
        // Control-reset propagation through UnsafeCross
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  input cond(Dynamic(clk_a)): Bits(1);
  output reg y(Dynamic(clk_b)): Int(8) = 0#8;
} {
  reg flag(Dynamic(clk_a)): Bits(1);
  seq clk_a { flag = cond; }
  seq clk_b {
    if UnsafeCross(flag, clk_b) {
      y = y + 1#8;
    }
  }
}
"#,
            "unreset_control_register",
        ),
        // GraySync rejects stages < 2
        (
            r#"
@top module Bad(clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): Bits(4);
  output y(Dynamic(clk_b)): Bits(4);
} {
  assign y = GraySync(x, clk_b, stages: 1);
}
"#,
            "argument_invariant_error",
        ),
        // GraySync rejects Bits(0)
        (
            r#"
@top module Bad(clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): Bits(0);
  output y(Dynamic(clk_b)): Bits(0);
} {
  assign y = GraySync(x, clk_b);
}
"#,
            "type_mismatch",
        ),
        // GraySync rejects Struct
        (
            r#"
struct S { a: Bits(4) }
@top module Bad(clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): S;
  output y(Dynamic(clk_b)): S;
} {
  assign y = GraySync(x, clk_b);
}
"#,
            "type_mismatch",
        ),
        // GraySync rejects constants
        (
            r#"
@top module Bad(clk_b: Clock) { output y(Dynamic(clk_b)): Bits(4); } {
  assign y = GraySync(3#4, clk_b);
}
"#,
            "graysync_of_constant",
        ),
        // Synchronize still rejects multi-bit values
        (
            r#"
@top module Bad(clk_a: Clock, clk_b: Clock) {
  input x(Dynamic(clk_a)): Bits(8);
  output y(Dynamic(clk_b)): Bits(8);
} {
  assign y = Synchronize(x, clk_b);
}
"#,
            "type_mismatch",
        ),
    ];
    for (idx, (src, expected_code)) in err_cases.iter().enumerate() {
        let checked = check_single(src);
        let codes = error_codes(&checked);
        assert!(
            codes.contains(expected_code),
            "case #{idx} expected `{expected_code}`, got {:?}\nsource:\n{src}",
            checked.diagnostics
        );
    }
}

#[test]
fn multibit_cdc_handshake_async_fifo_and_dual_clock_memory() {
    let ok_src = r#"
struct Word {
  hi: Bits(4),
  lo: Int(8),
}

module DualRam(wr_clk: Clock, rd_clk: Clock) {
  input raddr(Dynamic(rd_clk)): Array(Bits(4), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(8), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(4), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(8), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(1), 1);
} {
  memory(wr_clk, rd_clk, 16, true, 0);
}

module DualCombRam(wr_clk: Clock, rd_clk: Clock) {
  input raddr(Dynamic(rd_clk)): Array(Bits(4), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(8), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(4), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(8), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(1), 1);
} {
  memory(wr_clk, rd_clk, 16, false);
}

module SymFifoBridge(T: LogicType, D: UInt, wr_clk: Clock, rd_clk: Clock)
where wr_clk.hasReset && rd_clk.hasReset && (D == 4 || D == 8) {
  consumes enq: Decoupled(T, wr_clk);
  provides deq: Decoupled(T, rd_clk);
} {
  mod ff = AsyncFifo(T, D, wr_clk, rd_clk, stages: 3);
  connect(enq, ff.enq);
  connect(ff.deq, deq);
}

@top
module Top(clk_a: Clock(reset: sync), clk_b: Clock(reset: async)) {
  consumes hs_in: Decoupled(Word, clk_a);
  provides hs_out: Decoupled(Word, clk_b);
  consumes tok_in: Decoupled(Bits(0), clk_a);
  provides tok_out: Decoupled(Bits(0), clk_b);
  consumes fifo_in: Decoupled(Int(8), clk_a);
  provides fifo_out: Decoupled(Int(8), clk_b);
  input wa(Dynamic(clk_a)): Bits(4);
  input wd(Dynamic(clk_a)): Bits(8);
  input ra(Dynamic(clk_b)): Bits(4);
  output rd_sync(Dynamic(clk_b)): Bits(8);
  output rd_comb(Dynamic(clk_b)): Bits(8);
} {
  mod hs = HandshakeSync(Word, clk_a, clk_b, stages: 3);
  connect(hs_in, hs.enq);
  connect(hs.deq, hs_out);

  mod hs_tok = HandshakeSync(Bits(0), clk_a, clk_b);
  connect(tok_in, hs_tok.enq);
  connect(hs_tok.deq, tok_out);

  mod ff = SymFifoBridge(Int(8), 4, clk_a, clk_b);
  connect(fifo_in, ff.enq);
  connect(ff.deq, fifo_out);

  mod ram = DualRam(clk_a, clk_b);
  mod comb_ram = DualCombRam(clk_a, clk_b);
  comb {
    ram.waddr[0] = wa;
    ram.wdata[0] = wd;
    ram.wmask[0] = "1";
    ram.raddr[0] = ra;
    comb_ram.waddr[0] = wa;
    comb_ram.wdata[0] = wd;
    comb_ram.wmask[0] = "1";
    comb_ram.raddr[0] = ra;
  }
  assign {
    rd_sync = ram.rdata[0];
    rd_comb = comb_ram.rdata[0];
  }
}
"#;
    let checked = check_single(ok_src);
    assert!(
        !checked.has_errors(),
        "unexpected errors: {:?}",
        checked.diagnostics
    );

    let err_cases = [
        // HandshakeSync wrong-clock access on deq
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  output reg seen(Dynamic(clk_a)): Bits(1) = 0#1;
} {
  mod hs = HandshakeSync(Bits(8), clk_a, clk_b);
  assign hs.enq.req = .Invalid;
  assign hs.deq.ready = 1#1;
  seq clk_a {
    match hs.deq.req {
      Valid(_) => { seen = 1#1; },
      Invalid => {},
    };
  }
}
"#,
            "clock_domain_mismatch",
        ),
        // HandshakeSync requires both clocks to have resets (concrete)
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock) {
  output out_v(Dynamic(clk_b)): Bits(1);
} {
  mod hs = HandshakeSync(Bits(8), clk_a, clk_b);
  assign hs.enq.req = .Invalid;
  assign hs.deq.ready = 1#1;
  assign out_v = match hs.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
}
"#,
            "clock_has_no_reset",
        ),
        // HandshakeSync requires symbolic clocks to prove hasReset
        (
            r#"
module BadChild(clk_a: Clock, clk_b: Clock) where clk_a.hasReset {
  consumes enq: Decoupled(Bits(8), clk_a);
  provides deq: Decoupled(Bits(8), clk_b);
} {
  mod hs = HandshakeSync(Bits(8), clk_a, clk_b);
  connect(enq, hs.enq);
  connect(hs.deq, deq);
}
"#,
            "clock_has_no_reset",
        ),
        // Unreset register driving HandshakeSync deq.ready fails reset rule
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  input d(Dynamic(clk_b)): Bits(1);
  output out_v(Dynamic(clk_b)): Bits(1);
} {
  reg ready_r(Dynamic(clk_b)): Bits(1);
  seq clk_b { ready_r = d; }
  mod hs = HandshakeSync(Bits(8), clk_a, clk_b);
  assign hs.enq.req = .Invalid;
  assign hs.deq.ready = ready_r;
  assign out_v = match hs.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
}
"#,
            "unreset_control_register",
        ),
        // Unreset register inside enq payload flowing into dst decision fails reset rule
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  input d(Dynamic(clk_a)): Bits(1);
  output reg hit(Dynamic(clk_b)): Bits(1) = 0#1;
} {
  reg flag(Dynamic(clk_a)): Bits(1);
  seq clk_a { flag = d; }
  mod hs = HandshakeSync(Bits(1), clk_a, clk_b);
  assign hs.enq.req = .Valid(flag);
  assign hs.deq.ready = 1#1;
  seq clk_b {
    match hs.deq.req {
      Valid(v) => { if v { hit = 1#1; }; },
      Invalid => {},
    };
  }
}
"#,
            "unreset_control_register",
        ),
        // AsyncFifo rejects depth < 2
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  consumes enq: Decoupled(Bits(8), clk_a);
  provides deq: Decoupled(Bits(8), clk_b);
} {
  mod ff = AsyncFifo(Bits(8), 1, clk_a, clk_b);
  connect(enq, ff.enq);
  connect(ff.deq, deq);
}
"#,
            "argument_invariant_error",
        ),
        // AsyncFifo rejects non-power-of-two depth = 3
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  consumes enq: Decoupled(Bits(8), clk_a);
  provides deq: Decoupled(Bits(8), clk_b);
} {
  mod ff = AsyncFifo(Bits(8), 3, clk_a, clk_b);
  connect(enq, ff.enq);
  connect(ff.deq, deq);
}
"#,
            "argument_invariant_error",
        ),
        // AsyncFifo rejects symbolic depth not guaranteed power of two
        (
            r#"
module BadSym(D: UInt, wr_clk: Clock, rd_clk: Clock)
where wr_clk.hasReset && rd_clk.hasReset && D >= 2 {
  consumes enq: Decoupled(Bits(8), wr_clk);
  provides deq: Decoupled(Bits(8), rd_clk);
} {
  mod ff = AsyncFifo(Bits(8), D, wr_clk, rd_clk);
  connect(enq, ff.enq);
  connect(ff.deq, deq);
}
"#,
            "argument_invariant_error",
        ),
        // AsyncFifo rejects stages < 2
        (
            r#"
@top module Bad(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  consumes enq: Decoupled(Bits(8), clk_a);
  provides deq: Decoupled(Bits(8), clk_b);
} {
  mod ff = AsyncFifo(Bits(8), 4, clk_a, clk_b, stages: 1);
  connect(enq, ff.enq);
  connect(ff.deq, deq);
}
"#,
            "argument_invariant_error",
        ),
        // Dual-clock memory rejects read port on wr_clk
        (
            r#"
module BadRam(wr_clk: Clock, rd_clk: Clock) {
  input raddr(Dynamic(wr_clk)): Array(Bits(4), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(8), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(4), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(8), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(1), 1);
} {
  memory(wr_clk, rd_clk, 16, true);
}
"#,
            "invalid_memory",
        ),
        // Dual-clock comb memory preserves combinational loop detection across raddr->rdata
        (
            r#"
module CombRam(wr_clk: Clock, rd_clk: Clock) {
  input raddr(Dynamic(rd_clk)): Array(Bits(8), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(8), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(8), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(8), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(1), 1);
} {
  memory(wr_clk, rd_clk, 256, false);
}
@top module Bad(wr_clk: Clock, rd_clk: Clock) { output out_d(Dynamic(rd_clk)): Bits(8); } {
  mod ram = CombRam(wr_clk, rd_clk);
  assign {
    ram.waddr[0] = 0#8;
    ram.wdata[0] = 0#8;
    ram.wmask[0] = "0";
    ram.raddr[0] = ram.rdata[0];
    out_d = ram.rdata[0];
  }
}
"#,
            "combinational_loop",
        ),
    ];

    for (idx, (src, expected_code)) in err_cases.iter().enumerate() {
        let checked = check_single(src);
        let codes = error_codes(&checked);
        assert!(
            codes.contains(expected_code),
            "case #{idx} expected `{expected_code}`, got {:?}\nsource:\n{src}",
            checked.diagnostics
        );
    }
}

#[test]
fn explicit_512_element_array_coverage_conflict_and_missing() {
    use std::fmt::Write;

    let build_src = |replace_last_with_510: bool| {
        let mut s = String::from(
            "@top module Arr512(clk: Clock) { input x: Array(Int(8), 512); output y: Array(Int(8), 512); } {\n  assign {\n",
        );
        for i in 0..511 {
            let _ = writeln!(s, "    y[{i}] = x[{i}];");
        }
        if replace_last_with_510 {
            s.push_str("    y[510] = x[511];\n");
        } else {
            s.push_str("    y[511] = x[511];\n");
        }
        s.push_str("  }\n}\n");
        s
    };

    let ok_checked = check_single(&build_src(false));
    assert!(
        !ok_checked.has_errors(),
        "expected full 512-element assignment to succeed: {:?}",
        ok_checked.diagnostics
    );

    let bad_checked = check_single(&build_src(true));
    let codes = error_codes(&bad_checked);
    assert!(codes.contains(&"incomplete_assignment"), "{codes:?}");
    assert!(codes.contains(&"multi_assignment"), "{codes:?}");
}

#[test]
fn long_300_else_if_chain_and_512_case_seq_check() {
    use std::fmt::Write;

    // 300-branch `else if` in expression, `comb`, and `seq` positions.
    let mut else_if_src = String::from(
        "@top module ElseIf300(clk: Clock(reset: sync)) {\n  input sel(Dynamic(clk)): Int(10);\n  output y_expr(Dynamic(clk)): Int(10);\n  output y_comb(Dynamic(clk)): Int(10);\n  output y_seq(Dynamic(clk)): Int(10);\n} {\n  let t = Dynamic(clk);\n  reg r(t): Int(10) = 0;\n  assign y_expr = ",
    );
    for i in 0..300 {
        let _ = write!(else_if_src, "if sel == {i}#10 {{ {}#10 }} else ", (i * 3 + 1) & 1023);
    }
    else_if_src.push_str("{ 1023#10 };\n  comb {\n    ");
    for i in 0..300 {
        let _ = write!(else_if_src, "if sel == {i}#10 {{ y_comb = {}#10; }} else ", (i + 7) & 1023);
    }
    else_if_src.push_str("{ y_comb = 555#10; };\n  }\n  seq clk {\n    ");
    for i in 0..300 {
        let _ = write!(else_if_src, "if sel == {i}#10 {{ r = {}#10; }} else ", (i + 11) & 1023);
    }
    else_if_src.push_str("{ r = 777#10; };\n  }\n  assign y_seq = r;\n}\n");

    let checked = check_single(&else_if_src);
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);

    // 512-arm `case` in `seq` updating 16 partial-slice registers, and catching one missing slice.
    let build_case = |omit_partial_in_arm257: bool| {
        let mut s = String::from(
            "@top module SeqCase512(clk: Clock(reset: sync)) {\n  input op(Dynamic(clk)): Int(9);\n  input v(Dynamic(clk)): Bits(16);\n  output o(Dynamic(clk)): Bits(16);\n} {\n  let t = Dynamic(clk);\n",
        );
        for r in 0..16 {
            let _ = writeln!(s, "  reg r{r}(t): Bits(16) = 0;");
        }
        s.push_str("  seq clk {\n    case op {\n");
        for arm in 0..511 {
            let _ = write!(s, "      {arm}#9 => {{\n");
            for r in 0..16 {
                if omit_partial_in_arm257 && arm == 257 && r == 3 {
                    s.push_str(&format!("        r{r}{{7:0}} = v{{7:0}};\n"));
                } else {
                    let _ = writeln!(s, "        r{r} = v;");
                }
            }
            s.push_str("      },\n");
        }
        s.push_str("      _ => {\n");
        for r in 0..16 {
            let _ = writeln!(s, "        r{r} = 0#16;");
        }
        s.push_str("      },\n    };\n  }\n  assign o = r0 ^ r15;\n}\n");
        s
    };

    let ok_case = check_single(&build_case(false));
    assert!(!ok_case.has_errors(), "{:?}", ok_case.diagnostics);

    let bad_case = check_single(&build_case(true));
    let codes = error_codes(&bad_case);
    assert!(
        codes.contains(&"inconsistent_conditional_assignments"),
        "{codes:?}"
    );
}

#[test]
fn repeated_module_and_clock_output_instantiation_checks() {
    use std::fmt::Write;

    let mut src = String::from(
        r#"
module Leaf(clk: Clock) where clk.hasReset {
  input x(Dynamic(clk)): Int(8);
  output y(Dynamic(clk)): Int(8);
} {
  reg q(Dynamic(clk)): Int(8) = 0;
  seq clk { q = x; }
  assign y = q;
}

module ClkGen(clk: Clock) {
  output out_clk: Clock = clk.divide(2);
  output q(Dynamic(out_clk)): Int(8);
} {
  reg r(Dynamic(out_clk)): Int(8) noreset;
  seq out_clk { r = r + 1#8; }
  assign q = r;
}

@top module Top(clk: Clock(reset: sync), clk_no_rst: Clock) {
  input a(Dynamic(clk)): Int(8);
  input a_nr(Dynamic(clk_no_rst)): Int(8);
  output sum_out(Dynamic(clk)): Int(8);
  output synced_y(Dynamic(clk_no_rst)): Int(8);
  output c0_q(Dynamic(clk)): Int(8);
} {
  logic chains(Dynamic(clk)): Array(Int(8), 65);
  assign chains[0] = a;
"#,
    );
    for i in 0..64 {
        let _ = writeln!(src, "  mod u{i} = Leaf(clk);");
        let _ = writeln!(src, "  assign u{i}.x = chains[{i}];");
        let _ = writeln!(src, "  assign chains[{}] = u{i}.y;", i + 1);
    }
    src.push_str(
        r#"
  mod cg0 = ClkGen(clk);
  mod cg1 = ClkGen(clk);
  mod synced = Leaf(clk_no_rst.withResetFrom(clk));
  assign synced.x = a_nr;
  assign synced_y = synced.y;
  assign sum_out = chains[64] + cg0.q + cg1.q;
  assign c0_q = cg0.q;
}
"#,
    );
    let checked = check_single(&src);
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);
}
