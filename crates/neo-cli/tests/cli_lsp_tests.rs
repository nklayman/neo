use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use neo_cli::lsp::{path_to_uri, uri_to_path};
use neo_cli::{run_cli, run_lsp_io};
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

fn encode_lsp_message(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_string(msg).expect("serialize LSP JSON");
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body).into_bytes()
}

fn decode_lsp_messages(mut raw: &[u8]) -> Vec<Value> {
    let mut msgs = Vec::new();
    while !raw.is_empty() {
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("find LSP header terminator");
        let header_str = std::str::from_utf8(&raw[..header_end]).expect("utf8 header");
        let mut content_len = None;
        for line in header_str.split("\r\n") {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_len = Some(v.trim().parse::<usize>().expect("parse Content-Length"));
            }
        }
        let len = content_len.expect("Content-Length header present");
        let body_start = header_end + 4;
        let body = &raw[body_start..body_start + len];
        msgs.push(serde_json::from_slice(body).expect("parse LSP JSON body"));
        raw = &raw[body_start + len..];
    }
    msgs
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
        "@top\nmodule Bad {\n  input a: Int(8),\n  output b: Int(16),\n} {\n  assign b = a;\n}\n",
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
fn cli_build_emits_all_formats_to_stdout_and_files_and_directory() {
    let main_neo = examples_imports_main();
    let main_str = main_neo.to_str().unwrap();

    // 1. SystemVerilog to stdout (default format)
    let (code, sv_out, stderr) = run_cli_capture(&["neo", "build", main_str]);
    assert_eq!(code, 0, "sv build failed:\n{stderr}");
    assert!(sv_out.contains("module Top"), "missing module Top:\n{sv_out}");
    assert!(
        !sv_out.contains("__defaultClock"),
        "comb-only imports example should not emit __defaultClock:\n{sv_out}"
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
        !fir_out.contains("__defaultClock"),
        "comb-only imports example should not emit __defaultClock in FIRRTL:\n{fir_out}"
    );

    // 3. IR JSON to stdout and roundtrip via IrDesign::from_json
    let (code, ir_out, stderr) =
        run_cli_capture(&["neo", "build", main_str, "--format", "ir"]);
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
        "@top\nmodule Top {\n  output y: Bits(4),\n} {\n  assign y = \"01xz\";\n}\n",
    );
    let src_str = src.to_str().unwrap();

    let (code, _stdout, stderr) =
        run_cli_capture(&["neo", "build", src_str, "--color", "never"]);
    assert_eq!(code, 1, "expected 4-state literal error in neo build");
    assert!(
        stderr.contains("error["),
        "expected formatted diagnostic error, got:\n{stderr}"
    );

    // 2. Comb-only module emits zero `__defaultClock` ports across SV, FIRRTL, and ROHD stubs.
    let comb_src = tmp.write_file(
        "comb.neo",
        "@top\nmodule CombAdd {\n  input a: Int(8),\n  input b: Int(8),\n  output out: Int(8),\n} {\n  assign out = a + b;\n}\n",
    );
    let comb_str = comb_src.to_str().unwrap();

    let (code, comb_sv, stderr) = run_cli_capture(&["neo", "build", comb_str, "--format", "sv"]);
    assert_eq!(code, 0, "comb sv build failed:\n{stderr}");
    assert!(
        !comb_sv.contains("__defaultClock"),
        "comb-only SV must not contain __defaultClock:\n{comb_sv}"
    );

    let (code, comb_fir, stderr) =
        run_cli_capture(&["neo", "build", comb_str, "--format", "firrtl"]);
    assert_eq!(code, 0, "comb firrtl build failed:\n{stderr}");
    assert!(
        !comb_fir.contains("__defaultClock"),
        "comb-only FIRRTL must not contain __defaultClock:\n{comb_fir}"
    );

    let (code, comb_rohd, stderr) =
        run_cli_capture(&["neo", "build", comb_str, "--format", "rohd-stub"]);
    assert_eq!(code, 0, "comb rohd-stub build failed:\n{stderr}");
    assert!(
        !comb_rohd.contains("defaultClock"),
        "comb-only ROHD stub must not contain defaultClock:\n{comb_rohd}"
    );

    // 3. Default-clocked `seq.neo` emits `__defaultClock` across SV and FIRRTL.
    let seq_neo = examples_seq_neo();
    let seq_str = seq_neo.to_str().unwrap();

    let (code, seq_sv, stderr) = run_cli_capture(&["neo", "build", seq_str, "--format", "sv"]);
    assert_eq!(code, 0, "seq sv build failed:\n{stderr}");
    assert!(
        seq_sv.contains("input logic __defaultClock"),
        "seq.neo SV must contain __defaultClock input:\n{seq_sv}"
    );

    let (code, seq_fir, stderr) =
        run_cli_capture(&["neo", "build", seq_str, "--format", "firrtl"]);
    assert_eq!(code, 0, "seq firrtl build failed:\n{stderr}");
    assert!(
        seq_fir.contains("input __defaultClock : Clock"),
        "seq.neo FIRRTL must contain __defaultClock input:\n{seq_fir}"
    );
}

#[test]
fn lsp_uri_roundtrip_handles_spaces_and_special_chars() {
    let p = Path::new("/tmp/my project/src/hello world#1.neo");
    let uri = path_to_uri(p);
    assert_eq!(uri, "file:///tmp/my%20project/src/hello%20world%231.neo");
    assert_eq!(uri_to_path(&uri), Some(p.to_path_buf()));
}

#[test]
fn lsp_end_to_end_session_diagnostics_symbols_definition_and_lifecycle() {
    let tmp = TempDir::new("lsp_e2e");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n");

    let types_valid = "pub struct Pair {\n  a: Int(32),\n  b: Int(32),\n}\n";
    let types_broken = "struct Pair {\n  a: Int(32),\n  b: Int(32),\n}\n";
    let main_source = concat!(
        "import types::Pair;\n",
        "\n",
        "@top\n",
        "module Top {\n",
        "  input p: Pair,\n",
        "  output out: Int(32),\n",
        "} {\n",
        "  assign out = p.a;\n",
        "}\n",
    );

    let types_path = tmp.write_file("src/types.neo", types_valid);
    let main_path = tmp.write_file("src/main.neo", main_source);
    let types_canon = types_path.canonicalize().unwrap();
    let main_canon = main_path.canonicalize().unwrap();
    let types_uri = path_to_uri(&types_canon);
    let main_uri = path_to_uri(&main_canon);

    let mut input = Vec::new();

    // 1. initialize (with relatedInformation support)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {
                        "relatedInformation": true
                    }
                }
            }
        }
    })));

    // 2. initialized
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));

    // 3. didOpen types.neo and main.neo
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": types_uri,
                "languageId": "neo",
                "version": 1,
                "text": types_valid
            }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": main_uri,
                "languageId": "neo",
                "version": 1,
                "text": main_source
            }
        }
    })));

    // 4. didChange types.neo to remove `pub` -> breaks main.neo!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": {
                "uri": types_uri,
                "version": 2
            },
            "contentChanges": [
                { "text": types_broken }
            ]
        }
    })));

    // 5. didChange types.neo back to valid -> clears main.neo diagnostics!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": {
                "uri": types_uri,
                "version": 3
            },
            "contentChanges": [
                { "text": types_valid }
            ]
        }
    })));

    // 6. documentSymbol on main.neo
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/documentSymbol",
        "params": {
            "textDocument": { "uri": main_uri }
        }
    })));

    // 7. definition on `Pair` in `input p: Pair,` (line 4, character 12)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/definition",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 4, "character": 12 }
        }
    })));

    // 8. didClose main.neo -> clears diagnostics
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": {
            "textDocument": { "uri": main_uri }
        }
    })));

    // 9. shutdown + exit
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    run_lsp_io(Cursor::new(input), &mut output).expect("run LSP session");
    let responses = decode_lsp_messages(&output);

    // Verify initialize response (id: 1)
    let init_resp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(1)))
        .expect("initialize response");
    assert_eq!(
        init_resp.pointer("/result/capabilities/textDocumentSync"),
        Some(&json!(1))
    );
    assert_eq!(
        init_resp.pointer("/result/capabilities/definitionProvider"),
        Some(&json!(true))
    );
    assert_eq!(
        init_resp.pointer("/result/capabilities/documentSymbolProvider"),
        Some(&json!(true))
    );
    assert_eq!(
        init_resp.pointer("/result/serverInfo/name"),
        Some(&json!("neo"))
    );
    assert_eq!(
        init_resp.pointer("/result/serverInfo/version"),
        Some(&json!("0.1.0"))
    );

    // Collect publishDiagnostics notifications for main.neo in chronological order:
    //   [0]: didOpen main.neo -> 0 diagnostics
    //   [1]: didChange types.neo (broken) -> private_import error with relatedInformation pointing to types.neo
    //   [2]: didChange types.neo (valid) -> 0 diagnostics
    //   [3]: didClose main.neo -> 0 diagnostics
    let main_diag_events: Vec<&Vec<Value>> = responses
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(main_uri))
        })
        .map(|m| {
            m.pointer("/params/diagnostics")
                .and_then(Value::as_array)
                .expect("diagnostics array")
        })
        .collect();

    assert_eq!(
        main_diag_events.len(),
        4,
        "expected 4 publishDiagnostics events for main.neo, got: {main_diag_events:#?}"
    );
    assert!(main_diag_events[0].is_empty(), "initial open should be clean");

    // Broken state: error in main.neo with relatedInformation pointing to types.neo
    assert!(
        !main_diag_events[1].is_empty(),
        "expected error diagnostic in main.neo after breaking types.neo"
    );
    let err_diag = &main_diag_events[1][0];
    assert_eq!(err_diag.get("severity"), Some(&json!(1)));
    assert_eq!(err_diag.get("code"), Some(&json!("private_import")));
    assert_eq!(err_diag.get("source"), Some(&json!("neo")));
    let related = err_diag
        .get("relatedInformation")
        .and_then(Value::as_array)
        .expect("relatedInformation should be present");
    assert!(!related.is_empty());
    assert_eq!(
        related[0].pointer("/location/uri"),
        Some(&json!(types_uri))
    );

    // Restored state: diagnostics cleared
    assert!(
        main_diag_events[2].is_empty(),
        "expected main.neo diagnostics to clear after fixing types.neo, got: {:#?}",
        main_diag_events[2]
    );
    // Closed state: diagnostics cleared
    assert!(main_diag_events[3].is_empty());

    // Verify types.neo initial open had 0 diagnostics
    let types_first_diag = responses
        .iter()
        .find(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(types_uri))
        })
        .and_then(|m| m.pointer("/params/diagnostics"))
        .and_then(Value::as_array)
        .expect("types.neo initial diagnostics");
    assert!(types_first_diag.is_empty());

    // Verify documentSymbol response (id: 2)
    let sym_resp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .expect("documentSymbol response");
    let symbols = sym_resp
        .get("result")
        .and_then(Value::as_array)
        .expect("symbols array");
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0].get("name"), Some(&json!("Top")));
    assert_eq!(symbols[0].get("kind"), Some(&json!(2))); // SymbolKind.Module
    assert_eq!(
        symbols[0].pointer("/selectionRange/start/line"),
        Some(&json!(3))
    );

    // Verify definition response (id: 3) points to Pair in types.neo (line 0)
    let def_resp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .expect("definition response");
    assert_eq!(def_resp.pointer("/result/uri"), Some(&json!(types_uri)));
    assert_eq!(
        def_resp.pointer("/result/range/start/line"),
        Some(&json!(0))
    );
    assert_eq!(
        def_resp.pointer("/result/range/start/character"),
        Some(&json!(11))
    );
    assert_eq!(
        def_resp.pointer("/result/range/end/character"),
        Some(&json!(15))
    );

    // Verify shutdown response (id: 4)
    let shutdown_resp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(4)))
        .expect("shutdown response");
    assert_eq!(shutdown_resp.get("result"), Some(&Value::Null));
}

#[test]
fn lsp_hover_references_completion_and_interface_fingerprinted_caching() {
    let tmp = TempDir::new("lsp_ux_cache");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n");

    let types_src = concat!(
        "pub struct Pair {\n",
        "  a: Int(8),\n",
        "  b: Int(8),\n",
        "  get sum: Int(8) => a + b,\n",
        "}\n",
    );
    let adder_v1 = concat!(
        "import types::Pair;\n",
        "\n",
        "pub module Adder {\n",
        "  input pair: Pair,\n",
        "  input op: Bits(1),\n",
        "  output out: Int(8),\n",
        "} {\n",
        "  assign out = pair.sum;\n",
        "}\n",
    );
    // Body-only edit inside Adder: interface_hash is IDENTICAL!
    let adder_v2_body_only = concat!(
        "import types::Pair;\n",
        "\n",
        "pub module Adder {\n",
        "  input pair: Pair,\n",
        "  input op: Bits(1),\n",
        "  output out: Int(8),\n",
        "} {\n",
        "  // Changed implementation body only\n",
        "  logic tmp: Int(8) = pair.a + pair.b;\n",
        "  assign out = tmp;\n",
        "}\n",
    );
    // Signature edit inside Adder: port `out` width changes to Int(16) -> breaks main.neo!
    let adder_v3_sig_change = concat!(
        "import types::Pair;\n",
        "\n",
        "pub module Adder {\n",
        "  input pair: Pair,\n",
        "  input op: Bits(1),\n",
        "  output out: Int(16),\n",
        "} {\n",
        "  assign out = pair.sum.zextend(16);\n",
        "}\n",
    );
    let main_src = concat!(
        "import types::Pair;\n",
        "import adder::Adder;\n",
        "\n",
        "@top\n",
        "module Top {\n",
        "  input clk_a: Clock,\n",
        "  input pair: Pair,\n",
        "  input dyn_in(Dynamic(clk_a)): Int(8),\n",
        "  output res: Int(8),\n",
        "  output dyn_out(Dynamic(clk_a)): Int(8),\n",
        "} {\n",
        "  mod alu = Adder();\n",
        "  assign alu.pair = pair;\n",
        "  assign alu.op = 0;\n",
        "  assign res = alu.out;\n",
        "  assign dyn_out = dyn_in;\n",
        "}\n",
    );
    // Mid-keystroke edit with trailing `.` on `pair.` and `alu.`
    let main_dot_pair = main_src.replace("assign res = alu.out;", "assign res = pair.;");
    let main_dot_alu = main_src.replace("assign res = alu.out;", "assign res = alu.;");

    let types_path = tmp.write_file("src/types.neo", types_src).canonicalize().unwrap();
    let adder_path = tmp.write_file("src/adder.neo", adder_v1).canonicalize().unwrap();
    let main_path = tmp.write_file("src/main.neo", main_src).canonicalize().unwrap();

    let types_uri = path_to_uri(&types_path);
    let adder_uri = path_to_uri(&adder_path);
    let main_uri = path_to_uri(&main_path);

    let mut input = Vec::new();

    // 1. initialize + initialized
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));

    // 2. Open types.neo, adder.neo, and main.neo
    for (uri, text) in [
        (&types_uri, types_src),
        (&adder_uri, adder_v1),
        (&main_uri, main_src),
    ] {
        input.extend(encode_lsp_message(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "neo",
                    "version": 1,
                    "text": text
                }
            }
        })));
    }

    // 3. Hover on `dyn_in` in `assign dyn_out = dyn_in;` (line 15, char 20)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 15, "character": 20 }
        }
    })));

    // 4. Cross-file references from `Pair` declaration in types.neo (line 0, char 12)
    //    (a) includeDeclaration = false
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": types_uri },
            "position": { "line": 0, "character": 12 },
            "context": { "includeDeclaration": false }
        }
    })));
    //    (b) includeDeclaration = true
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": types_uri },
            "position": { "line": 0, "character": 12 },
            "context": { "includeDeclaration": true }
        }
    })));

    // 5. Scope/builtin completion in main.neo (line 14, char 2 -> before `assign`)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 14, "character": 2 }
        }
    })));

    // 6. Body-only edit in adder.neo -> MUST NOT republish diagnostics for main.neo!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": adder_uri, "version": 2 },
            "contentChanges": [{ "text": adder_v2_body_only }]
        }
    })));

    // 7. Signature edit in adder.neo -> MUST republish diagnostics for main.neo (type_mismatch)!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": adder_uri, "version": 3 },
            "contentChanges": [{ "text": adder_v3_sig_change }]
        }
    })));

    // Restore adder.neo to valid v1 for dot-completion checks
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": adder_uri, "version": 4 },
            "contentChanges": [{ "text": adder_v1 }]
        }
    })));

    // 8. Dot-member completion after `pair.` (mid-keystroke trailing `.`!)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": main_uri, "version": 2 },
            "contentChanges": [{ "text": main_dot_pair }]
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 14, "character": 20 }
        }
    })));

    // 9. Dot-member completion after `alu.` (mid-keystroke trailing `.`!)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": main_uri, "version": 3 },
            "contentChanges": [{ "text": main_dot_alu }]
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 14, "character": 19 }
        }
    })));

    // 10. shutdown + exit
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    run_lsp_io(Cursor::new(input), &mut output).expect("run LSP session");
    let responses = decode_lsp_messages(&output);

    // Check initialize capabilities advertise hover, references, completion
    let init_resp = responses.iter().find(|m| m.get("id") == Some(&json!(1))).unwrap();
    assert_eq!(init_resp.pointer("/result/capabilities/hoverProvider"), Some(&json!(true)));
    assert_eq!(init_resp.pointer("/result/capabilities/referencesProvider"), Some(&json!(true)));
    assert_eq!(
        init_resp.pointer("/result/capabilities/completionProvider/triggerCharacters"),
        Some(&json!([".", ":"]))
    );

    // 1. Verify hover response (id: 2)
    let hover_resp = responses.iter().find(|m| m.get("id") == Some(&json!(2))).unwrap();
    let hover_val = hover_resp
        .pointer("/result/contents/value")
        .and_then(Value::as_str)
        .expect("hover markdown string");
    assert_eq!(
        hover_resp.pointer("/result/contents/kind"),
        Some(&json!("markdown"))
    );
    assert!(hover_val.contains("Int(8)"), "hover missing type: {hover_val}");
    assert!(
        hover_val.contains("Dynamic (clk_a)"),
        "hover missing timing & clock domain: {hover_val}"
    );
    assert!(hover_val.contains("width: 8"), "hover missing width: {hover_val}");

    // 2. Verify cross-file references (id: 3 without decl, id: 4 with decl)
    let refs_no_decl = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("references array (no decl)");
    assert!(
        refs_no_decl.iter().any(|loc| loc.get("uri") == Some(&json!(main_uri))),
        "expected cross-file reference in main.neo: {refs_no_decl:#?}"
    );
    assert!(
        refs_no_decl.iter().any(|loc| loc.get("uri") == Some(&json!(adder_uri))),
        "expected cross-file reference in adder.neo: {refs_no_decl:#?}"
    );
    assert!(
        !refs_no_decl.iter().any(|loc| loc.get("uri") == Some(&json!(types_uri))),
        "did not expect declaration in types.neo when includeDeclaration=false: {refs_no_decl:#?}"
    );

    let refs_with_decl = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(4)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("references array (with decl)");
    assert_eq!(refs_with_decl.len(), refs_no_decl.len() + 1);
    assert!(
        refs_with_decl.iter().any(|loc| loc.get("uri") == Some(&json!(types_uri))),
        "expected declaration in types.neo when includeDeclaration=true: {refs_with_decl:#?}"
    );

    // 3. Verify scope/builtin/keyword completion (id: 5)
    let scope_comp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(5)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("scope completion array");
    let scope_labels: Vec<&str> = scope_comp
        .iter()
        .filter_map(|item| item.get("label").and_then(Value::as_str))
        .collect();
    for expected in ["Top", "Pair", "Adder", "Int", "Bits", "Pos", "Dynamic", "assign", "module"] {
        assert!(
            scope_labels.contains(&expected),
            "expected `{expected}` in scope completions, got: {scope_labels:?}"
        );
    }

    // 4. Verify interface-fingerprinted caching on main.neo diagnostics!
    // Chronological main.neo publishDiagnostics BEFORE step 8 (`didChange` on main.neo itself):
    //   [0]: didOpen main.neo -> 0 diagnostics
    //   (step 6: body-only edit to adder.neo -> SKIPPED! NO publishDiagnostics for main.neo!)
    //   [1]: step 7 signature edit to adder.neo -> type_mismatch error in main.neo!
    //   [2]: restore adder.neo to v1 -> 0 diagnostics!
    //   [3]: step 8 didChange main.neo (pair.)
    //   [4]: step 9 didChange main.neo (alu.)
    let main_diag_events: Vec<&Vec<Value>> = responses
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(main_uri))
        })
        .map(|m| {
            m.pointer("/params/diagnostics")
                .and_then(Value::as_array)
                .expect("diagnostics array")
        })
        .collect();
    assert_eq!(
        main_diag_events.len(),
        5,
        "expected exactly 5 publishDiagnostics for main.neo (body-only edit to adder.neo skipped!), got: {main_diag_events:#?}"
    );
    assert!(main_diag_events[0].is_empty(), "initial open should be clean");
    assert!(
        main_diag_events[1]
            .iter()
            .any(|d| d.get("code") == Some(&json!("type_mismatch"))),
        "signature change in adder.neo should trigger type_mismatch in main.neo: {:#?}",
        main_diag_events[1]
    );
    assert!(
        main_diag_events[2].is_empty(),
        "restoring adder.neo should clear main.neo diagnostics: {:#?}",
        main_diag_events[2]
    );

    // 5. Verify dot-member completions for `pair.` (id: 6) -> `a`, `b`, `sum`
    let pair_comp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(6)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("pair dot completion array");
    let pair_labels: Vec<&str> = pair_comp
        .iter()
        .filter_map(|item| item.get("label").and_then(Value::as_str))
        .collect();
    for expected in ["a", "b", "sum", "castTo"] {
        assert!(
            pair_labels.contains(&expected),
            "expected `{expected}` in `pair.` completions, got: {pair_labels:?}"
        );
    }

    // 6. Verify dot-member completions for `alu.` (id: 7) -> `pair`, `op`, `out`
    let alu_comp = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(7)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("alu dot completion array");
    let alu_labels: Vec<&str> = alu_comp
        .iter()
        .filter_map(|item| item.get("label").and_then(Value::as_str))
        .collect();
    for expected in ["pair", "op", "out"] {
        assert!(
            alu_labels.contains(&expected),
            "expected `{expected}` in `alu.` completions, got: {alu_labels:?}"
        );
    }
}
