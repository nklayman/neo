use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use neo_cli::run_cli;
use neo_ir::IrDesign;
use serde_json::{Value, json};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("neo_cli_test_{prefix}_{pid}_{id}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write_file(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&full, content).expect("write temp file");
        full
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn examples_imports_main() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/simple/imports/src/main.neo")
        .canonicalize()
        .expect("locate examples/simple/imports/src/main.neo")
}

fn examples_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .canonicalize()
        .expect("locate examples directory")
}

fn find_cpp_compiler() -> Option<&'static str> {
    for cand in ["clang++", "g++", "c++"] {
        if std::process::Command::new(cand)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(cand);
        }
    }
    None
}

fn examples_seq_neo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/simple/seq/seq.neo")
        .canonicalize()
        .expect("locate examples/simple/seq/seq.neo")
}

fn run_cli_capture(args: &[&str]) -> (i32, String, String) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(args, &mut stdout, &mut stderr);
    (
        code,
        String::from_utf8(stdout).expect("utf8 stdout"),
        String::from_utf8(stderr).expect("utf8 stderr"),
    )
}

#[test]
fn cli_check_passes_on_valid_example_and_fails_on_invalid_file() {
    let main_neo = examples_imports_main();
    let main_str = main_neo.to_str().unwrap();

    let (code, stdout, stderr) = run_cli_capture(&["neo", "check", main_str, "--color", "never"]);
    assert_eq!(code, 0, "expected check to pass; stderr:\n{stderr}");
    assert!(stdout.is_empty(), "unexpected stdout:\n{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");

    // Invalid file should exit 1 with formatted diagnostic on stderr.
    let tmp = TempDir::new("check_invalid");
    let bad = tmp.write_file(
        "bad.neo",
        "@top\nmodule Bad {\n  input a: Int(8);\n  output b: Int(16);\n} {\n  assign b = a;\n}\n",
    );
    let bad_str = bad.to_str().unwrap();

    let (code, _stdout, stderr_plain) =
        run_cli_capture(&["neo", "check", bad_str, "--color", "never"]);
    assert_eq!(code, 1, "expected check to fail on width mismatch");
    assert!(
        stderr_plain.contains("error["),
        "expected formatted error diagnostic, got:\n{stderr_plain}"
    );
    assert!(
        !stderr_plain.contains("\x1b["),
        "expected no ANSI escapes with --color never"
    );

    let (code_color, _stdout, stderr_color) =
        run_cli_capture(&["neo", "check", bad_str, "--color", "always"]);
    assert_eq!(code_color, 1);
    assert!(
        stderr_color.contains("\x1b["),
        "expected ANSI escapes with --color always"
    );
}

#[test]
fn cli_version_and_update_help_succeed() {
    let (code, stdout, stderr) = run_cli_capture(&["neo", "--version"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(stdout.starts_with("neo "), "unexpected --version:\n{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");

    let (code, stdout, stderr) = run_cli_capture(&["neo", "update", "--help"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(stdout.contains("--check"), "missing --check in help:\n{stdout}");
    assert!(stdout.contains("--version"), "missing --version in help:\n{stdout}");
    assert!(stdout.contains("--auto"), "missing --auto in help:\n{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
}

#[test]
fn cli_build_emits_all_formats_to_stdout_and_files_and_directory() {
    let main_neo = examples_imports_main();
    let main_str = main_neo.to_str().unwrap();

    // 1. SystemVerilog to stdout (default format)
    let (code, sv_out, stderr) = run_cli_capture(&["neo", "build", main_str]);
    assert_eq!(code, 0, "sv build failed:\n{stderr}");
    assert!(
        sv_out.contains("module Top"),
        "missing module Top:\n{sv_out}"
    );
    assert!(
        !sv_out.contains("_clk"),
        "comb-only imports example should not emit a clock port:\n{sv_out}"
    );

    // 2. FIRRTL to stdout
    let (code, fir_out, stderr) =
        run_cli_capture(&["neo", "build", main_str, "--format", "firrtl"]);
    assert_eq!(code, 0, "firrtl build failed:\n{stderr}");
    assert!(
        fir_out.contains("FIRRTL version 3.3.0"),
        "missing FIRRTL header:\n{fir_out}"
    );
    assert!(
        fir_out.contains("circuit Top :"),
        "missing circuit Top:\n{fir_out}"
    );
    assert!(
        !fir_out.contains(": Clock"),
        "comb-only imports example should not emit a clock port in FIRRTL:\n{fir_out}"
    );

    // 3. Dyno-IR to stdout
    #[cfg(feature = "dyno")]
    {
        let (code, dyno_out, stderr) =
            run_cli_capture(&["neo", "build", main_str, "--format", "dyno"]);
        assert_eq!(code, 0, "dyno build failed:\n{stderr}");
        assert!(
            dyno_out.contains("MODULE_DEF %Top:module(\"Top\")"),
            "missing Dyno MODULE_DEF for Top:\n{dyno_out}"
        );
        assert!(
            !dyno_out.contains("TRIGGER_DEF"),
            "comb-only imports example should not emit a trigger in Dyno-IR:\n{dyno_out}"
        );
    }

    // 4. IR JSON to stdout and roundtrip via IrDesign::from_json
    let (code, ir_out, stderr) = run_cli_capture(&["neo", "build", main_str, "--format", "ir"]);
    assert_eq!(code, 0, "ir build failed:\n{stderr}");
    let design = IrDesign::from_json(&ir_out).expect("IR JSON should roundtrip cleanly");
    assert!(!design.modules.is_empty());
    assert!(!design.top_modules.is_empty());

    // 4. ROHD Dart stub to stdout
    let (code, rohd_out, stderr) =
        run_cli_capture(&["neo", "build", main_str, "--format", "rohd-stub"]);
    assert_eq!(code, 0, "rohd-stub build failed:\n{stderr}");
    assert!(
        rohd_out.contains("ExternalSystemVerilogModule"),
        "missing ExternalSystemVerilogModule:\n{rohd_out}"
    );

    // 5. `--out` pointing to a nested file path (auto-creates parent dirs)
    let tmp = TempDir::new("build_out");
    let nested_sv = tmp.path().join("nested/out/custom_top.sv");
    let (code, stdout, stderr) = run_cli_capture(&[
        "neo",
        "build",
        main_str,
        "--format",
        "sv",
        "--out",
        nested_sv.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "build to nested file failed:\n{stderr}");
    assert!(stdout.is_empty());
    let file_sv = std::fs::read_to_string(&nested_sv).expect("read nested sv file");
    assert_eq!(file_sv, sv_out);

    // 6. `--out` pointing to an existing directory writes `<primary_top_name>.<ext>`
    let out_dir = tmp.path().join("artifacts");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out_dir_str = out_dir.to_str().unwrap();

    for (fmt, expected_name) in [
        ("sv", "Top.sv"),
        ("firrtl", "Top.fir"),
        #[cfg(feature = "dyno")]
        ("dyno", "Top.dyno"),
        ("ir", "Top.neo.ir.json"),
        ("rohd-stub", "Top.rohd.dart"),
    ] {
        let (code, stdout, stderr) = run_cli_capture(&[
            "neo",
            "build",
            main_str,
            "--format",
            fmt,
            "--out",
            out_dir_str,
        ]);
        assert_eq!(code, 0, "build format {fmt} to dir failed:\n{stderr}");
        assert!(stdout.is_empty());
        let expected_path = out_dir.join(expected_name);
        assert!(
            expected_path.is_file(),
            "expected output file `{}` to exist",
            expected_path.display()
        );
    }

    let dir_ir = std::fs::read_to_string(out_dir.join("Top.neo.ir.json")).unwrap();
    let roundtrip = IrDesign::from_json(&dir_ir).expect("dir IR JSON roundtrip");
    assert_eq!(roundtrip, design);
    let dir_rohd = std::fs::read_to_string(out_dir.join("Top.rohd.dart")).unwrap();
    assert!(dir_rohd.contains("ExternalSystemVerilogModule"));
}

#[test]
fn cli_build_rejects_four_state_bitstring_and_emits_on_demand_clocks() {
    // 1. Strict 2-state bit-strings: `"01xz"` must fail `neo build` cleanly with an error.
    let tmp = TempDir::new("build_two_state");
    let src = tmp.write_file(
        "top.neo",
        "@top\nmodule Top {\n  output y: Bits(4);\n} {\n  assign y = \"01xz\";\n}\n",
    );
    let src_str = src.to_str().unwrap();

    let (code, _stdout, stderr) = run_cli_capture(&["neo", "build", src_str, "--color", "never"]);
    assert_eq!(code, 1, "expected 4-state literal error in neo build");
    assert!(
        stderr.contains("error["),
        "expected formatted diagnostic error, got:\n{stderr}"
    );

    // 2. Comb-only module emits no clock ports across SV, FIRRTL, and ROHD stubs.
    let comb_src = tmp.write_file(
        "comb.neo",
        "@top\nmodule CombAdd {\n  input a: Int(8);\n  input b: Int(8);\n  output out: Int(8);\n} {\n  assign out = a + b;\n}\n",
    );
    let comb_str = comb_src.to_str().unwrap();

    let (code, comb_sv, stderr) = run_cli_capture(&["neo", "build", comb_str, "--format", "sv"]);
    assert_eq!(code, 0, "comb sv build failed:\n{stderr}");
    assert!(
        !comb_sv.contains("clk"),
        "comb-only SV must not contain a clock port:\n{comb_sv}"
    );

    let (code, comb_fir, stderr) =
        run_cli_capture(&["neo", "build", comb_str, "--format", "firrtl"]);
    assert_eq!(code, 0, "comb firrtl build failed:\n{stderr}");
    assert!(
        !comb_fir.contains(": Clock"),
        "comb-only FIRRTL must not contain a clock port:\n{comb_fir}"
    );

    #[cfg(feature = "dyno")]
    {
        let (code, comb_dyno, stderr) =
            run_cli_capture(&["neo", "build", comb_str, "--format", "dyno"]);
        assert_eq!(code, 0, "comb dyno build failed:\n{stderr}");
        assert!(
            !comb_dyno.contains("TRIGGER_DEF"),
            "comb-only Dyno-IR must not contain a trigger:\n{comb_dyno}"
        );
        assert!(
            comb_dyno.contains("MODULE_DEF %CombAdd:module(\"CombAdd\")"),
            "missing CombAdd module in Dyno-IR:\n{comb_dyno}"
        );
    }

    let (code, comb_rohd, stderr) =
        run_cli_capture(&["neo", "build", comb_str, "--format", "rohd-stub"]);
    assert_eq!(code, 0, "comb rohd-stub build failed:\n{stderr}");
    assert!(
        !comb_rohd.contains("clk"),
        "comb-only ROHD stub must not contain a clock port:\n{comb_rohd}"
    );

    // 3. `seq t.clock` in `seq.neo` emits a `t_clk` port across SV and FIRRTL.
    let seq_neo = examples_seq_neo();
    let seq_str = seq_neo.to_str().unwrap();

    let (code, seq_sv, stderr) = run_cli_capture(&["neo", "build", seq_str, "--format", "sv"]);
    assert_eq!(code, 0, "seq sv build failed:\n{stderr}");
    assert!(
        seq_sv.contains("input logic t_clk"),
        "seq.neo SV must contain t_clk input:\n{seq_sv}"
    );

    let (code, seq_fir, stderr) = run_cli_capture(&["neo", "build", seq_str, "--format", "firrtl"]);
    assert_eq!(code, 0, "seq firrtl build failed:\n{stderr}");
    assert!(
        seq_fir.contains("input t_clk : Clock"),
        "seq.neo FIRRTL must contain t_clk input:\n{seq_fir}"
    );

    #[cfg(feature = "dyno")]
    {
        let (code, seq_dyno, stderr) = run_cli_capture(&["neo", "build", seq_str, "--format", "dyno"]);
        assert_eq!(code, 0, "seq dyno build failed:\n{stderr}");
        assert!(
            seq_dyno.contains("\"t_clk\"") && seq_dyno.contains("SEQ_PROCESS_DEF"),
            "seq.neo Dyno-IR must contain t_clk port and SEQ_PROCESS_DEF:\n{seq_dyno}"
        );
    }
}

#[cfg(not(feature = "dyno"))]
#[test]
fn cli_build_dyno_reports_disabled_feature_error() {
    let main = examples_imports_main();
    let main_str = main.to_str().unwrap();

    let (code, stdout, stderr) = run_cli_capture(&["neo", "build", main_str, "--format", "dyno"]);
    assert_eq!(code, 1, "expected exit code 1 when dyno feature is disabled");
    assert!(stdout.is_empty(), "expected empty stdout, got:\n{stdout}");
    assert!(
        stderr.contains("--format dyno") && stderr.contains("--features dyno"),
        "expected actionable feature error, got:\n{stderr}"
    );

    let (help_code, help_out, help_err) = run_cli_capture(&["neo", "build", "--help"]);
    assert_eq!(help_code, 0, "neo build --help failed:\n{help_err}");
    assert!(
        !help_out.contains("dyno"),
        "hidden dyno format should not appear in `neo build --help`:\n{help_out}"
    );
}

#[test]
fn cli_build_refuses_to_overwrite_input_source_file() {
    let tmp = TempDir::new("build_no_overwrite");
    let src =
        "@top\nmodule Safe {\n  input a: Int(8);\n  output b: Int(8);\n} {\n  assign b = a;\n}\n";
    let src_path = tmp.write_file("safe.neo", src);
    let src_str = src_path.to_str().unwrap();

    let (code, stdout, stderr) =
        run_cli_capture(&["neo", "build", src_str, "--format", "sv", "--out", src_str]);
    assert_eq!(
        code, 1,
        "expected exit code 1 when --out targets input .neo file"
    );
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("refusing to overwrite input source file"),
        "expected clear refusal message, got:\n{stderr}"
    );
    // Input source file must remain completely untouched.
    assert_eq!(std::fs::read_to_string(&src_path).unwrap(), src);
}

#[test]
fn cli_lsp_accepts_stdio_flag() {
    use clap::Parser;
    use neo_cli::{Cli, Command};

    let parsed_bare = Cli::try_parse_from(["neo", "lsp"]).expect("parse `neo lsp`");
    match parsed_bare.command {
        Command::Lsp(args) => assert!(!args.stdio),
        other => panic!("expected Command::Lsp, got {other:?}"),
    }

    let parsed_stdio =
        Cli::try_parse_from(["neo", "lsp", "--stdio"]).expect("parse `neo lsp --stdio`");
    match parsed_stdio.command {
        Command::Lsp(args) => assert!(args.stdio),
        other => panic!("expected Command::Lsp, got {other:?}"),
    }
}

#[test]
fn cli_build_out_trailing_slash_creates_directory_and_writes_top_file() {
    let dir = TempDir::new("cli_out_dir_slash");
    let src_path = dir.path().join("top.neo");
    std::fs::write(
        &src_path,
        r#"
@top
module TrailingDirTop(t: Timing) {
  input a(t): Bits(4);
  output b(t): Bits(4);
} {
  assign b = a;
}
"#,
    )
    .unwrap();

    let out_dir_with_slash = format!("{}/", dir.path().join("new_out_dir").display());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(
        [
            "neo",
            "build",
            src_path.to_str().unwrap(),
            "--format",
            "sv",
            "--out",
            &out_dir_with_slash,
        ],
        &mut stdout,
        &mut stderr,
    );
    assert_eq!(
        code,
        0,
        "expected exit code 0, stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
    let expected_file = dir.path().join("new_out_dir").join("TrailingDirTop.sv");
    assert!(
        expected_file.is_file(),
        "expected output file at {}",
        expected_file.display()
    );
    let contents = std::fs::read_to_string(&expected_file).unwrap();
    assert!(contents.contains("module TrailingDirTop"));
}

#[test]
fn cli_init_scaffolds_working_project_and_respects_force() {
    let dir = TempDir::new("cli_init_test");
    let proj_dir = dir.path().join("my_chip");
    let proj_str = proj_dir.to_str().unwrap();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(["neo", "init", proj_str], &mut stdout, &mut stderr);
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    assert!(proj_dir.join("neo.toml").is_file());
    assert!(proj_dir.join("src/main.neo").is_file());

    // Running `neo check` and `neo build` on the scaffolded project passes with zero warnings.
    let mut c_out = Vec::new();
    let mut c_err = Vec::new();
    let check_code = run_cli(
        ["neo", "check", proj_str, "--deny-warnings"],
        &mut c_out,
        &mut c_err,
    );
    assert_eq!(check_code, 0, "stderr: {}", String::from_utf8_lossy(&c_err));

    let mut b_out = Vec::new();
    let mut b_err = Vec::new();
    let build_code = run_cli(["neo", "build", proj_str], &mut b_out, &mut b_err);
    assert_eq!(build_code, 0, "stderr: {}", String::from_utf8_lossy(&b_err));
    assert!(String::from_utf8_lossy(&b_out).contains("module Top"));

    // Second `neo init` without `--force` fails; with `--force` succeeds.
    let mut err2 = Vec::new();
    assert_eq!(
        run_cli(["neo", "init", proj_str], &mut Vec::new(), &mut err2),
        1
    );
    assert!(String::from_utf8_lossy(&err2).contains("already exists"));

    let mut err3 = Vec::new();
    assert_eq!(
        run_cli(
            ["neo", "init", proj_str, "--force"],
            &mut Vec::new(),
            &mut err3
        ),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&err3)
    );
}

#[test]
fn cli_check_json_diagnostics_deny_warnings_and_z3_limits() {
    let dir = TempDir::new("cli_check_flags");
    let warn_src = dir.path().join("warn.neo");
    std::fs::write(
        &warn_src,
        r#"
@top
module WarnMod(t: Timing) {
  input a(t): Bits(4);
  output b(t): Bits(4);
} {
  assign b = case a { 1#4 => a, 1#4 => 0#4, _ => a, };
}
"#,
    )
    .unwrap();
    let warn_str = warn_src.to_str().unwrap();

    // Without --deny-warnings: exit 0, emits JSON diagnostic line on stderr.
    let mut stderr = Vec::new();
    let code = run_cli(
        ["neo", "check", warn_str, "--message-format", "json"],
        &mut Vec::new(),
        &mut stderr,
    );
    assert_eq!(code, 0);
    let err_str = String::from_utf8_lossy(&stderr);
    let parsed: Value = serde_json::from_str(err_str.trim()).expect("valid JSON diagnostic");
    assert_eq!(parsed.get("severity"), Some(&json!("warning")));
    assert_eq!(parsed.get("code"), Some(&json!("duplicate_case_arm")));
    assert!(parsed.get("line").and_then(Value::as_u64).is_some());

    // With --deny-warnings: exit 1.
    let mut stderr_deny = Vec::new();
    let code_deny = run_cli(
        [
            "neo",
            "check",
            warn_str,
            "--deny-warnings",
            "--z3-timeout",
            "1500",
        ],
        &mut Vec::new(),
        &mut stderr_deny,
    );
    assert_eq!(code_deny, 1);
}

#[test]
fn cli_build_top_override_and_split_files() {
    let dir = TempDir::new("cli_top_split");
    let src_path = dir.path().join("multi.neo");
    std::fs::write(
        &src_path,
        r#"
module Leaf(t: Timing) {
  input x(t): Int(8);
  output y(t): Int(8);
} {
  assign y = x + 1#8;
}

module AltTop(t: Timing) {
  input a(t): Int(8);
  output b(t): Int(8);
} {
  mod u = Leaf(t);
  assign u.x = a;
  assign b = u.y;
}
"#,
    )
    .unwrap();
    let src_str = src_path.to_str().unwrap();
    let split_dir = dir.path().join("split_out");
    let split_str = split_dir.to_str().unwrap();

    // Without --top, fails (`no_top_module`).
    let mut err_no_top = Vec::new();
    assert_eq!(
        run_cli(["neo", "build", src_str], &mut Vec::new(), &mut err_no_top),
        1
    );
    assert!(String::from_utf8_lossy(&err_no_top).contains("no_top_module"));

    // With `--top AltTop --split-files --out <dir>`, creates both `Leaf.sv` and `AltTop.sv`.
    let mut b_out = Vec::new();
    let mut b_err = Vec::new();
    let code = run_cli(
        [
            "neo",
            "build",
            src_str,
            "--top",
            "AltTop",
            "--format",
            "sv",
            "--split-files",
            "--out",
            split_str,
        ],
        &mut b_out,
        &mut b_err,
    );
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&b_err));
    let leaf_sv = std::fs::read_to_string(split_dir.join("Leaf.sv")).expect("Leaf.sv");
    let top_sv = std::fs::read_to_string(split_dir.join("AltTop.sv")).expect("AltTop.sv");
    assert!(leaf_sv.contains("module Leaf"));
    assert!(!leaf_sv.contains("module AltTop"));
    assert!(top_sv.contains("module AltTop"));
    assert!(!top_sv.contains("module Leaf ("));

    // `--split-files` without `--out` is rejected cleanly.
    let mut err_no_out = Vec::new();
    assert_eq!(
        run_cli(
            ["neo", "build", src_str, "--top", "AltTop", "--split-files"],
            &mut Vec::new(),
            &mut err_no_out
        ),
        1
    );
    assert!(String::from_utf8_lossy(&err_no_out).contains("--out"));
}

#[test]
fn sim_and_wave_cli_subcommands_end_to_end() {
    let dir = TempDir::new("sim_wave_cli");
    let src_path = dir.path().join("counter.neo");
    std::fs::write(
        &src_path,
        r#"
@top
module Counter(clk: Clock) {
  output count(Dynamic(clk)): Int(8);
} {
  reg c(Dynamic(clk)): Int(8) = 0#8;
  seq clk {
    c = c + 1#8;
  }
  assign {
    count = c;
  }
}
"#,
    )
    .unwrap();
    let src_str = src_path.to_str().unwrap();
    let nw_path = dir.path().join("trace.neowave");
    let vcd_path = dir.path().join("trace.vcd");

    // 1. `neo build --format sim --sim-trace` emits traced C++20 header.
    let mut build_out = Vec::new();
    let mut build_err = Vec::new();
    assert_eq!(
        run_cli(
            ["neo", "build", src_str, "--format", "sim", "--sim-trace"],
            &mut build_out,
            &mut build_err
        ),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&build_err)
    );
    let hpp = String::from_utf8(build_out).unwrap();
    assert!(hpp.contains("open_neowave"));
    assert!(hpp.contains("open_vcd"));
    assert!(hpp.contains("snapshot_state"));

    // 1b. `neo build --format rust-test` emits typed Rust bindings.
    let mut rs_out = Vec::new();
    let mut rs_err = Vec::new();
    assert_eq!(
        run_cli(
            ["neo", "build", src_str, "--format", "rust-test"],
            &mut rs_out,
            &mut rs_err
        ),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&rs_err)
    );
    let rs = String::from_utf8(rs_out).unwrap();
    assert!(rs.contains("pub struct CounterDut"));
    assert!(rs.contains("pub fn count(&self) -> i8"));

    // 2. `neo sim --cycles 4 --wave ... --vcd ...` compiles & produces both traces.
    let mut sim_out = Vec::new();
    let mut sim_err = Vec::new();
    assert_eq!(
        run_cli(
            [
                "neo",
                "sim",
                src_str,
                "--cycles",
                "4",
                "--wave",
                nw_path.to_str().unwrap(),
                "--vcd",
                vcd_path.to_str().unwrap(),
            ],
            &mut sim_out,
            &mut sim_err
        ),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&sim_err)
    );
    assert!(nw_path.exists());
    assert!(vcd_path.exists());

    // 3. `neo wave trace.neowave` prints typed table; `--to-vcd -` emits valid VCD.
    let mut wave_out = Vec::new();
    let mut wave_err = Vec::new();
    assert_eq!(
        run_cli(
            ["neo", "wave", nw_path.to_str().unwrap()],
            &mut wave_out,
            &mut wave_err
        ),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&wave_err)
    );
    let table = String::from_utf8(wave_out).unwrap();
    assert!(table.contains("Counter"));
    assert!(table.contains("count"));

    let mut vcd_out = Vec::new();
    let mut vcd_err = Vec::new();
    assert_eq!(
        run_cli(
            ["neo", "wave", nw_path.to_str().unwrap(), "--to-vcd", "-"],
            &mut vcd_out,
            &mut vcd_err
        ),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&vcd_err)
    );
    let converted = String::from_utf8(vcd_out).unwrap();
    assert!(converted.contains("$scope module Counter $end"));
    assert!(converted.contains("$dumpvars"));
}

#[test]
fn processor_reference_trace_and_memory_ports() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/advanced/processor");
    for (design, bench) in [
        (".", "tb.sv"),
        ("tests/ram_test.neo", "tests/ram_tb.sv"),
        ("tests/blocks_test.neo", "tests/blocks_tb.sv"),
    ] {
        let (status, out, err) = run_cli_capture(&[
            "neo",
            "test",
            dir.join(design).to_str().unwrap(),
            "--tb",
            dir.join(bench).to_str().unwrap(),
        ]);
        assert_eq!(status, 0, "{out}\n{err}");
        assert!(out.contains("PASS"));
    }
}

#[test]
fn cli_masked_decode_assertion_and_reset() {
    let temp = TempDir::new("decode");
    let design = temp.write_file(
        "decode.neo",
        r#"
@top module Top(clk: Clock(reset: sync)) {
  input op(Dynamic(clk)): Bits(4);
  input check(Dynamic(clk));
  output result(Dynamic(clk)): Int(3);
} {
  assign result = case op {
    "0??1" => 1#3,
    "1?0?" => 2#3,
    6#4 => 4#3,
    _ => 0#3,
  };
  seq clk {
    if check { assert(result != 0#3, "unexpected opcode"); };
  }
}"#,
    );
    let body = r#"module tb;
  logic clk=0, clk_rst=1, check=1;
  logic [3:0] op=0;
  wire [2:0] result;
  Top dut(.*);
  task tick; #2;clk=1;#1;clk=0;endtask
  initial begin
    tick;clk_rst=0;check=0;tick;check=1;op=1;tick;if(result!==1)$fatal;
    op=8;tick;if(result!==2)$fatal;op=6;tick;if(result!==4)$fatal;
    $display("PASS");
  end
endmodule"#;
    for fail in [false, true] {
        let bench = temp.write_file(
            "tb.sv",
            &body.replace("op=6;", if fail { "op=0;" } else { "op=6;" }),
        );
        let (status, out, err) = run_cli_capture(&[
            "neo",
            "test",
            design.to_str().unwrap(),
            "--tb",
            bench.to_str().unwrap(),
        ]);
        assert_eq!(status != 0, fail, "{out}\n{err}");
        if fail {
            assert!(
                out.contains("decode.neo:") && out.contains("unexpected opcode"),
                "{out}\n{err}"
            );
        } else {
            assert!(out.contains("PASS"));
        }
    }
}

#[test]
fn cli_external_module_and_layout() {
    let temp = TempDir::new("external");
    let design = temp.write_file(
        "driver.neo",
        r#"
pub let Width = 4;
struct Pair { low:Bits(Width), high:Bits(Width), }
module Flip(t:Timing) { input x(t):Pair;output y(t):Pair; } { external(); }
@top module Top(t:Timing) {input d(t):Pair;output q(t):Pair;} {
  mod f=Flip(t);assign f.x=d;assign q=f.y;
}"#,
    );
    let implementation = temp.write_file(
        "flip.sv",
        "module Flip(input [7:0] x,output [7:0] y);assign y={x[3:0],x[7:4]};endmodule",
    );
    let tb = temp.write_file(
        "tb.sv",
        r#"module harness;
      wire [7:0] q;Top dut(.d(8'h56),.q(q));
      initial begin #1;if(q!==8'h65)$fatal; $display("PASS"); end
    endmodule"#,
    );
    let (status, out, err) = run_cli_capture(&[
        "neo",
        "test",
        design.to_str().unwrap(),
        "--tb",
        tb.to_str().unwrap(),
        "--tb",
        implementation.to_str().unwrap(),
        "--bench",
        "harness",
    ]);
    assert_eq!(status, 0, "{out}\n{err}");
    assert!(out.contains("PASS"));
    let (status, out, err) = run_cli_capture(&[
        "neo",
        "build",
        design.to_str().unwrap(),
        "--format",
        "layout",
    ]);
    assert_eq!(status, 0, "{err}");
    let data: Value = serde_json::from_str(&out).unwrap();
    let q = data
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["module"] == "Top" && r["signal"] == "q")
        .unwrap();
    assert_eq!(q["fields"][1], json!({"path":"q.high","lo":4,"width":4}));
}

#[test]
fn native_processor_matches_icarus_every_cycle() {
    let tmp = TempDir::new("cpu_native");
    let cpu = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/advanced/processor");
    let design = cpu.to_str().unwrap();
    let bench = tmp.write_file(
        "tb.sv",
        &format!(
            "`define NEO_CPU_TRACE 1\n{}",
            std::fs::read_to_string(cpu.join("tb.sv")).unwrap()
        ),
    );
    let (status, trace, err) =
        run_cli_capture(&["neo", "test", design, "--tb", bench.to_str().unwrap()]);
    assert_eq!(status, 0, "{trace}\n{err}");
    let vectors = tmp.write_file("trace.txt", &trace);
    let (status, header, err) = run_cli_capture(&["neo", "build", design, "--format", "sim"]);
    assert_eq!(status, 0, "{err}");
    assert!(
        header.contains("depth=3, eliminated_regs=2"),
        "multiplier payload should fuse"
    );
    tmp.write_file("Top.sim.hpp", &header);
    let exe = tmp.path().join("check-native");
    let status = std::process::Command::new("c++")
        .args(["-std=c++20", "-O1", "-I"])
        .arg(tmp.path())
        .arg(cpu.join("tests/compare.cpp"))
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("compile CPU comparison");
    assert!(status.success());
    let status = std::process::Command::new(exe)
        .stdin(std::fs::File::open(vectors).unwrap())
        .status()
        .expect("compare CPU trace");
    assert!(status.success());
}

#[test]
fn native_clocked_assertion_reports_the_failing_edge() {
    let tmp = TempDir::new("assert_native");
    let design = tmp.write_file(
        "guard.neo",
        r#"
@top module Top(clk: Clock(reset: sync, active: low)) {
  output count(Dynamic(clk)): Int(4);
} {
  reg counter(Dynamic(clk)): Int(4) = 0;
  assign count = counter;
  seq clk {
    counter = counter + 1#4;
    if counter != 0#4 {
      assert(counter == 1#4, "counter reached 2");
    };
  }
}
"#,
    );
    let cache_dir = std::env::temp_dir().join("neo-sim-cache");
    let pid_prefix = format!("tmp_{}_", std::process::id());
    let list_pid_waves = || -> std::collections::HashSet<String> {
        std::fs::read_dir(&cache_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(&pid_prefix) && name.ends_with(".neowave"))
            .collect()
    };

    let before_waves = list_pid_waves();
    for (cycles, expected) in [("2", 0), ("3", 1)] {
        let (status, _, err) = run_cli_capture(&[
            "neo",
            "sim",
            design.to_str().unwrap(),
            "--cycles",
            cycles,
            "--reset-cycles",
            "3",
        ]);
        assert_eq!(status, expected, "{err}");
        if expected != 0 {
            assert!(
                err.contains("guard.neo:10:7:") && err.contains("counter reached 2"),
                "{err}"
            );
        }
    }
    let after_waves = list_pid_waves();
    let leaked: Vec<_> = after_waves.difference(&before_waves).collect();
    assert!(
        leaked.is_empty(),
        "leaked temporary .neowave files on non-zero simulator exit: {leaked:?}"
    );

    // Concurrent `neo sim` invocations without `--wave`/`--vcd` must not collide on temp wavefiles.
    let design_str = design.to_str().unwrap().to_string();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let d = design_str.clone();
        handles.push(std::thread::spawn(move || {
            run_cli_capture(&["neo", "sim", &d, "--cycles", "2", "--reset-cycles", "3"])
        }));
    }
    for h in handles {
        let (status, out, err) = h.join().expect("thread join");
        assert_eq!(status, 0, "stdout: {out}\nstderr: {err}");
        assert!(out.contains("count"), "{out}");
    }
    let after_concurrent_waves = list_pid_waves();
    let leaked_concurrent: Vec<_> = after_concurrent_waves.difference(&before_waves).collect();
    assert!(
        leaked_concurrent.is_empty(),
        "leaked temporary .neowave files after concurrent sim: {leaked_concurrent:?}"
    );
}

fn sim_cache_hash_for_neo(path: &Path) -> u64 {
    let provider = neo_workspace::PhysicalSourceProvider::new();
    let mut workspace = neo_workspace::Workspace::new();
    let (_cfg, program) = workspace
        .load_project(path, &provider, None)
        .expect("load project");
    let checked = neo_check::check_program(&program);
    let elab = neo_elab::elaborate_with_top(&program, &checked, None);
    let design = elab.design.expect("elaborate design");
    let cpp = neo_sim::emit_interactive_cpp(&design).expect("emit interactive cpp");
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in cpp.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[test]
fn sim_cache_concurrent_compile_and_install_error() {
    struct CleanupFile(PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let tmp = TempDir::new("sim_cache_concurrent");
    let cache_dir = std::env::temp_dir().join("neo-sim-cache");
    std::fs::create_dir_all(&cache_dir).expect("create cache dir");

    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mod_name = format!("ConcurrentSim_{pid}_{seq}");
    let design = tmp.write_file(
        "concurrent.neo",
        &format!(
            "@top module {mod_name}(t: Timing) {{\n  input a(t): Int(8);\n  output y(t): Int(8);\n}} {{\n  assign y = a + 1#8;\n}}\n"
        ),
    );
    let hash = sim_cache_hash_for_neo(&design);
    let bin_path = cache_dir.join(format!("sim_{hash:016x}{}", std::env::consts::EXE_SUFFIX));
    let _ = std::fs::remove_file(&bin_path);
    let _bin_guard = CleanupFile(bin_path.clone());

    let mut handles = Vec::new();
    for i in 0..4 {
        let d = design.to_str().unwrap().to_string();
        let w = tmp.path().join(format!("wave_{i}.neowave"));
        handles.push(std::thread::spawn(move || {
            run_cli_capture(&[
                "neo",
                "sim",
                &d,
                "--cycles",
                "2",
                "--wave",
                w.to_str().unwrap(),
            ])
        }));
    }
    for h in handles {
        let (status, out, err) = h.join().expect("thread join");
        assert_eq!(status, 0, "stdout: {out}\nstderr: {err}");
    }
    assert!(bin_path.is_file(), "expected cached binary at {}", bin_path.display());

    let prefix = format!("sim_{hash:016x}_");
    let leftovers: Vec<String> = std::fs::read_dir(&cache_dir)
        .expect("read cache dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix) && (name.ends_with(".cpp") || name.contains(".tmp")))
        .collect();
    assert!(
        leftovers.is_empty(),
        "leftover temp compiler artifacts in neo-sim-cache: {leftovers:?}"
    );

    // Part 2: when cache binary target is an existing directory, rename must fail cleanly
    // instead of reporting success or leaking temporary `.cpp`/`.tmp` artifacts.
    let fail_seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let fail_mod = format!("RenameFailSim_{pid}_{fail_seq}");
    let fail_design = tmp.write_file(
        "rename_fail.neo",
        &format!(
            "@top module {fail_mod}(t: Timing) {{\n  input a(t): Int(8);\n  output y(t): Int(8);\n}} {{\n  assign y = a + 2#8;\n}}\n"
        ),
    );
    let fail_hash = sim_cache_hash_for_neo(&fail_design);
    let fail_bin_dir = cache_dir.join(format!("sim_{fail_hash:016x}{}", std::env::consts::EXE_SUFFIX));
    let _ = std::fs::remove_file(&fail_bin_dir);
    let _ = std::fs::remove_dir_all(&fail_bin_dir);
    std::fs::create_dir_all(&fail_bin_dir).expect("create blocking directory at bin_path");
    let _dir_guard = CleanupDir(fail_bin_dir.clone());

    let fail_wave = tmp.path().join("fail_wave.neowave");
    let (status, _, err) = run_cli_capture(&[
        "neo",
        "sim",
        fail_design.to_str().unwrap(),
        "--cycles",
        "1",
        "--wave",
        fail_wave.to_str().unwrap(),
    ]);
    assert_eq!(status, 1, "expected rename failure exit code 1, stderr: {err}");
    assert!(
        err.contains("failed to install compiled simulator"),
        "expected install failure message, got: {err}"
    );
    let fail_prefix = format!("sim_{fail_hash:016x}_");
    let fail_leftovers: Vec<String> = std::fs::read_dir(&cache_dir)
        .expect("read cache dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            name.starts_with(&fail_prefix) && (name.ends_with(".cpp") || name.contains(".tmp"))
        })
        .collect();
    assert!(
        fail_leftovers.is_empty(),
        "leftover temp compiler artifacts after failed install: {fail_leftovers:?}"
    );
}

#[test]
fn build_sim_gpu_writes_gpu_hpp_and_validates_flags() {
    let tmp = TempDir::new("build_sim_gpu");
    let src = tmp.write_file(
        "pipe.neo",
        "@top module GpuPipe(t: Timing) {\n  input a(t): Int(16);\n  output reg y(t+2): Int(16);\n} {\n  reg s0(t+1): Int(16);\n  seq t.clock {\n    s0 = a + 1#16;\n    y = s0 ^ 0x55#16;\n  }\n}\n",
    );
    let out_dir = tmp.path().join("out/");
    let (status, _, err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim-gpu",
        src.to_str().unwrap(),
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(status, 0, "stderr: {err}");
    let gpu_hpp = out_dir.join("GpuPipe.gpu.hpp");
    assert!(gpu_hpp.is_file(), "expected {}", gpu_hpp.display());
    let contents = std::fs::read_to_string(&gpu_hpp).unwrap();
    assert!(contents.contains("struct GpuPipeGpuSimWarpTile"));
    assert!(contents.contains("neo_gpu_step_t_clk"));
    assert!(contents.contains("NEO_GPU_HOST_DRIVER"));
    assert!(contents.contains("fuse_pipelines: true"));

    let no_fuse_out = tmp.path().join("GpuPipe.nofuse.gpu.hpp");
    let (nf_status, _, nf_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim-gpu",
        "--sim-no-fuse",
        src.to_str().unwrap(),
        "--out",
        no_fuse_out.to_str().unwrap(),
    ]);
    assert_eq!(nf_status, 0, "stderr: {nf_err}");
    let nf_contents = std::fs::read_to_string(&no_fuse_out).unwrap();
    assert!(nf_contents.contains("fuse_pipelines: false"));

    let (bad_status, _, bad_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim-gpu",
        "--sim-trace",
        src.to_str().unwrap(),
    ]);
    assert_eq!(bad_status, 1);
    assert!(
        bad_err.contains("`--sim-trace` is not supported with `--format sim-gpu`"),
        "stderr: {bad_err}"
    );
}

#[test]
fn cli_build_and_test_support_clock_mode_flag() {
    let tmp = TempDir::new("clock_mode_cli");
    let src = tmp.write_file(
        "div_top.neo",
        r#"
module ClockDiv(clk_in: Clock) {
  output clk_out: Clock = clk_in.divide(2);
} {}

@top
module Top(clk: Clock(reset: sync)) {
  input d(Dynamic(clk)): Int(8);
  output out(Dynamic(clk)): Int(8);
} {
  mod div = ClockDiv(clk);
  reg q(Dynamic(div.clk_out)): Int(8) = 0#8;
  seq div.clk_out { q = d; }
  assign out = q;
}
"#,
    );

    let (st_en, sv_en, err_en) = run_cli_capture(&[
        "neo",
        "build",
        "--clock-mode",
        "enable",
        src.to_str().unwrap(),
    ]);
    assert_eq!(st_en, 0, "stderr: {err_en}");
    assert!(!sv_en.contains("module neo_clock_gate"), "SV:\n{sv_en}");

    let (st_clk, sv_clk, err_clk) = run_cli_capture(&[
        "neo",
        "build",
        "--clock-mode",
        "clock",
        src.to_str().unwrap(),
    ]);
    assert_eq!(st_clk, 0, "stderr: {err_clk}");
    assert!(sv_clk.contains("module neo_clock_gate"), "SV:\n{sv_clk}");

    let tb = tmp.write_file(
        "tb.sv",
        r#"
module tb;
  logic clk = 0;
  logic clk_rst = 1;
  logic [7:0] d = 0;
  logic [7:0] out;
  Top dut(.clk(clk), .clk_rst(clk_rst), .d(d), .out(out));
  task tick; begin #5; clk = 1; #5; clk = 0; #1; end endtask
  initial begin
    tick();
    clk_rst = 0;
    d = 8'd42; tick(); // div phase 0 updates out=42
    if (out !== 8'd42) $display("FAIL p0=%0d", out);
    d = 8'd99; tick(); // div phase 1 holds out=42
    if (out !== 8'd42) $display("FAIL p1=%0d", out);
    d = 8'd77; tick(); // div phase 0 updates out=77
    if (out !== 8'd77) $display("FAIL p2=%0d", out);
    $display("PASS");
    $finish;
  end
endmodule
"#,
    );
    let (st_test, out_test, err_test) = run_cli_capture(&[
        "neo",
        "test",
        src.to_str().unwrap(),
        "--clock-mode",
        "clock",
        "--tb",
        tb.to_str().unwrap(),
        "--bench",
        "tb",
    ]);
    assert_eq!(st_test, 0, "{out_test}\n{err_test}");
    assert!(out_test.contains("PASS") && !out_test.contains("FAIL"), "{out_test}");
}

#[test]
fn cli_build_sim_threads_flags() {
    let tmp = TempDir::new("sim_threads_cli");
    let src = tmp.write_file(
        "mt_pipe.neo",
        r#"
module Stage(k: UInt, t: Timing)
where k < 4 {
  input d(t): Int(32);
  output reg y(t + 1): Int(32);
} {
  seq t.clock {
    y = (d + k.toInt(32)) ^ (d << 1#5);
  }
}

@top
module MtPipe(t: Timing) {
  input d(t): Int(32);
  output y(t + 2): Int(32);
} {
  mod s0 = Stage(1, t);
  mod s1 = Stage(2, t + 1);
  assign { s0.d = d; s1.d = s0.y; y = s1.y; }
}
"#,
    );
    let src_s = src.to_str().unwrap();

    // Positive: --format sim --sim-threads 4 emits multicore WorkerPool + Swarm runtime.
    let (ok_code, ok_out, ok_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim",
        "--sim-threads",
        "4",
        src_s,
    ]);
    assert_eq!(ok_code, 0, "stderr: {ok_err}");
    assert!(ok_out.contains("kDefaultThreads = 4u;"), "missing kDefaultThreads");
    assert!(ok_out.contains("class MtPipeSimSwarm"), "missing MtPipeSimSwarm");

    // Negative: --sim-threads 0
    let (zero_code, _, zero_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim",
        "--sim-threads",
        "0",
        src_s,
    ]);
    assert_eq!(zero_code, 1);
    assert!(
        zero_err.contains("`--sim-threads` must be at least 1"),
        "stderr: {zero_err}"
    );

    // Negative: --format sim-gpu --sim-threads 4
    let (gpu_code, _, gpu_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim-gpu",
        "--sim-threads",
        "4",
        src_s,
    ]);
    assert_eq!(gpu_code, 1);
    assert!(
        gpu_err.contains("`--sim-threads` is only supported with `--format sim`"),
        "stderr: {gpu_err}"
    );

    // Negative: --format sv --sim-threads 4
    let (sv_code, _, sv_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sv",
        "--sim-threads",
        "4",
        src_s,
    ]);
    assert_eq!(sv_code, 1);
    assert!(
        sv_err.contains("`--sim-threads` is only supported with `--format sim`"),
        "stderr: {sv_err}"
    );

    // Negative: --sim-trace --sim-threads 4
    let (tr_code, _, tr_err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim",
        "--sim-trace",
        "--sim-threads",
        "4",
        src_s,
    ]);
    assert_eq!(tr_code, 1);
    assert!(
        tr_err.contains("`--sim-threads` is not supported with `--sim-trace`"),
        "stderr: {tr_err}"
    );
}

#[test]
fn cli_build_sim_split_files_and_validation() {
    let tmp = TempDir::new("sim_split_cli");
    let cordic = examples_root().join("advanced/cordic/cordic.neo");
    let out_dir = tmp.path().join("split_out");

    let (code, _, err) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim",
        "--split-files",
        "--sim-split-units",
        "4",
        "-j",
        "4",
        "--out",
        out_dir.to_str().unwrap(),
        cordic.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "stderr:\n{err}");
    assert!(out_dir.join("Cordic16.sim.hpp").is_file());
    let mut cpp_units: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("cpp"))
        .collect();
    cpp_units.sort();
    assert!(!cpp_units.is_empty() && cpp_units.len() <= 4);

    // Compile all emitted units + a tiny driver into an executable and verify execution.
    if let Some(cxx) = find_cpp_compiler() {
        let driver = tmp.write_file(
            "driver.cpp",
            r#"
#include "Cordic16.sim.hpp"
#include <iostream>
int main() {
    Cordic16Sim sim;
    sim.angle = 0x20000000;
    for (int i = 0; i < 20; ++i) sim.step();
    if (sim.cos_out == 0 && sim.sin_out == 0) return 1;
    std::cout << sim.cos_out << " " << sim.sin_out << "\n";
    return 0;
}
"#,
        );
        let exe = tmp.path().join("cordic_split_bin");
        let mut cmd = std::process::Command::new(cxx);
        cmd.args(["-O2", "-std=c++20", "-I"])
            .arg(&out_dir)
            .arg(&driver);
        for u in &cpp_units {
            cmd.arg(u);
        }
        let out = cmd.arg("-o").arg(&exe).output().expect("compile split sim");
        assert!(
            out.status.success(),
            "C++ compile failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let run = std::process::Command::new(&exe).output().unwrap();
        assert!(run.status.success());
    }

    // Negative: --sim-split-units without --split-files
    let (bad1, _, err1) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim",
        "--sim-split-units",
        "4",
        cordic.to_str().unwrap(),
    ]);
    assert_eq!(bad1, 1);
    assert!(
        err1.contains("`--sim-split-units` requires `--format sim --split-files`"),
        "stderr: {err1}"
    );

    // Negative: --format sv --split-files --sim-split-units 4
    let sv_dir = tmp.path().join("sv_out");
    let (bad2, _, err2) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sv",
        "--split-files",
        "--sim-split-units",
        "4",
        "--out",
        sv_dir.to_str().unwrap(),
        cordic.to_str().unwrap(),
    ]);
    assert_eq!(bad2, 1);
    assert!(
        err2.contains("`--sim-split-units` requires `--format sim --split-files`"),
        "stderr: {err2}"
    );

    // Negative: --sim-split-units 0
    let (bad3, _, err3) = run_cli_capture(&[
        "neo",
        "build",
        "--format",
        "sim",
        "--split-files",
        "--sim-split-units",
        "0",
        "--out",
        out_dir.to_str().unwrap(),
        cordic.to_str().unwrap(),
    ]);
    assert_eq!(bad3, 1);
    assert!(
        err3.contains("`--sim-split-units` must be at least 1"),
        "stderr: {err3}"
    );
}

#[test]
fn cli_sim_parallel_split_large_design_and_clean_cache() {
    if find_cpp_compiler().is_none() {
        return;
    }
    let tmp = TempDir::new("sim_parallel_large");
    let mut src = String::from(
        r#"
@top
module SplitInteractiveTop(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg r0(t): Int(32) = 1#32;
  reg r1(t): Int(32) = 2#32;
"#,
    );
    for i in 0..450 {
        if i == 0 {
            src.push_str("  logic w_0(t): Int(32) = r0 + x;\n");
        } else {
            src.push_str(&format!(
                "  logic w_{i}(t): Int(32) = w_{} ^ ({i}#32 + r1);\n",
                i - 1
            ));
        }
    }
    src.push_str(
        r#"  seq clk {
    r0 = r1 + w_449;
    r1 = r0 ^ 3#32;
  }
  assign y = w_449;
}
"#,
    );
    let neo_file = tmp.write_file("large_inter.neo", &src);
    let (code, out, err) = run_cli_capture(&[
        "neo",
        "sim",
        "-j",
        "4",
        "--cycles",
        "3",
        neo_file.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "stderr:\n{err}");
    assert!(out.contains("r0"), "stdout:\n{out}");

    // Ensure no temporary split build directories linger inside neo-sim-cache.
    let cache_dir = std::env::temp_dir().join("neo-sim-cache");
    if cache_dir.is_dir() {
        for entry in std::fs::read_dir(&cache_dir).unwrap().flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            assert!(
                !s.starts_with("sim_build_"),
                "found leftover split build dir in cache: {s}"
            );
        }
    }
}

#[test]
fn cli_build_cpp_test_header_namespace_compile_and_flag_validation() {
    let dir = TempDir::new("cli_cpp_test");
    let src_path = dir.write_file(
        "counter.neo",
        r#"
@top
module Counter(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  output count(Dynamic(clk)): Int(8);
} {
  reg r(Dynamic(clk)): Int(8) = 0#8;
  seq clk {
    if en { r = r + 1#8; }
  }
  assign count = r;
}
"#,
    );
    let src_str = src_path.to_str().unwrap();

    // 1. `neo build --format cpp-test` to stdout.
    let (code, cpp_out, stderr) =
        run_cli_capture(&["neo", "build", src_str, "--format", "cpp-test"]);
    assert_eq!(code, 0, "cpp-test stdout failed:\n{stderr}");
    assert!(cpp_out.contains("class CounterDut {"));
    assert!(cpp_out.contains("[[nodiscard]] int8_t count() const"));

    // 2. `--out <dir>/` creates `<Top>.test.hpp`.
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out_dir_slash = format!("{}/", out_dir.display());
    let (code, stdout, stderr) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "cpp-test",
        "--out",
        &out_dir_slash,
    ]);
    assert_eq!(code, 0, "cpp-test dir out failed:\n{stderr}");
    assert!(stdout.is_empty());
    let generated_hdr = out_dir.join("Counter.test.hpp");
    assert!(
        generated_hdr.is_file(),
        "expected `{}` to exist",
        generated_hdr.display()
    );
    assert_eq!(std::fs::read_to_string(&generated_hdr).unwrap(), cpp_out);

    // 3. `--cpp-namespace tb::counter` wraps output in `namespace tb::counter {` and compiles.
    let ns_hdr = out_dir.join("CounterNs.test.hpp");
    let (code, _, stderr) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "cpp-test",
        "--cpp-namespace",
        "tb::counter",
        "--out",
        ns_hdr.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "cpp-test namespaced failed:\n{stderr}");
    let ns_text = std::fs::read_to_string(&ns_hdr).unwrap();
    assert!(ns_text.contains("namespace tb::counter {"));
    assert!(ns_text.contains("class CounterDut {"));

    if let Some(cxx) = find_cpp_compiler() {
        let driver = dir.write_file(
            "main.cpp",
            r#"
#include "Counter.test.hpp"
#include "CounterNs.test.hpp"
#include <cassert>

int main() {
  auto c1 = CounterDut::builder().never_wave().build();
  c1.reset(1).set_en(true).step_n(2);
  assert(c1.count() == 2);

  auto c2 = tb::counter::CounterDut::builder().never_wave().build();
  c2.reset(1).set_en(true).step_n(4);
  assert(c2.count() == 4);
  return 0;
}
"#,
        );
        let bin = dir.path().join("cli_cpp_test_bin");
        let compile = std::process::Command::new(cxx)
            .args(["-O2", "-std=c++20", "-Wall", "-Wextra", "-Werror", "-I"])
            .arg(&out_dir)
            .arg(&driver)
            .arg("-o")
            .arg(&bin)
            .output()
            .expect("invoke cpp compiler");
        assert!(
            compile.status.success(),
            "C++ compilation failed:\n{}",
            String::from_utf8_lossy(&compile.stderr)
        );
        let run = std::process::Command::new(&bin)
            .output()
            .expect("run compiled cpp test");
        assert!(
            run.status.success(),
            "C++ test binary failed:\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    // 4. Negative flag validation cases.
    let (c1, _, e1) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "sv",
        "--cpp-namespace",
        "tb",
    ]);
    assert_eq!(c1, 1);
    assert!(e1.contains("--cpp-namespace"), "stderr: {e1}");

    let (c2, _, e2) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "cpp-test",
        "--cpp-namespace",
        "tb::class",
    ]);
    assert_eq!(c2, 1);
    assert!(e2.contains("keyword"), "stderr: {e2}");

    let (c3, _, e3) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "cpp-test",
        "--cpp-namespace",
        "neo_sim",
    ]);
    assert_eq!(c3, 1);
    assert!(e3.contains("reserved"), "stderr: {e3}");

    let (c4, _, e4) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "cpp-test",
        "--sim-trace",
    ]);
    assert_eq!(c4, 1);
    assert!(e4.contains("--sim-trace"), "stderr: {e4}");
}
