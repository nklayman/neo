use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use neo_cli::lsp::{MAX_LSP_MESSAGE_BYTES, path_to_uri, uri_to_path};
use neo_cli::{run_cli, run_lsp_io, run_lsp_io_with_exit_code};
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

    // Sync barrier so v2 is checked before v3 (not coalesced as a single rapid burst).
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": types_uri } }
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
    // Sync barrier so body-only edit is evaluated distinctly from signature edit.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": adder_uri } }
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
    // Sync barrier so signature edit is evaluated distinctly from restore edit.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 102,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": adder_uri } }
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

#[test]
fn lsp_non_ascii_uri_roundtrip_and_did_open_never_panic() {
    let p = Path::new("/tmp/café_🚀.neo");
    let encoded_uri = path_to_uri(p);
    assert_eq!(encoded_uri, "file:///tmp/caf%C3%A9_%F0%9F%9A%80.neo");
    assert_eq!(uri_to_path(&encoded_uri), Some(p.to_path_buf()));

    // Raw unencoded UTF-8 URI and malformed non-ASCII URIs must NEVER panic.
    assert_eq!(uri_to_path("file:///tmp/café_🚀.neo"), Some(p.to_path_buf()));
    assert_eq!(uri_to_path("🚀://invalid"), None);
    assert_eq!(uri_to_path("file:/é"), None);
    assert_eq!(uri_to_path("file://"), None);

    // End-to-end `didOpen` with an actual non-ASCII filename on disk.
    let tmp = TempDir::new("non_ascii_uri");
    let src = "@top\nmodule Cafe {\n  input a: Int(8),\n  output b: Int(8),\n} {\n  assign b = a;\n}\n";
    let file_path = tmp.write_file("café_🚀.neo", src).canonicalize().unwrap();
    let raw_utf8_uri = format!("file://{}", file_path.display());

    let mut input = Vec::new();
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
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": raw_utf8_uri,
                "languageId": "neo",
                "version": 1,
                "text": src
            }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    let exit_code = run_lsp_io_with_exit_code(Cursor::new(input), &mut output).expect("run LSP");
    assert_eq!(exit_code, 0);
    let responses = decode_lsp_messages(&output);
    let diag_msg = responses
        .iter()
        .find(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(raw_utf8_uri))
        })
        .expect("publishDiagnostics for non-ASCII URI");
    assert_eq!(diag_msg.pointer("/params/diagnostics"), Some(&json!([])));
}

#[test]
fn lsp_windows_and_unc_uri_conversion() {
    assert_eq!(
        uri_to_path("file:///C:/proj/main.neo"),
        Some(PathBuf::from("C:/proj/main.neo"))
    );
    assert_eq!(
        uri_to_path("file:///c%3A/proj/main.neo"),
        Some(PathBuf::from("c:/proj/main.neo"))
    );
    assert_eq!(
        uri_to_path("file://localhost/C:/proj/main.neo"),
        Some(PathBuf::from("C:/proj/main.neo"))
    );
    assert_eq!(
        uri_to_path("file://server/share/foo.neo"),
        Some(PathBuf::from("//server/share/foo.neo"))
    );

    // `path_to_uri` normalizes `\` to `/` and emits `file:///<drive>:/...` without `%5C`.
    assert_eq!(
        path_to_uri(Path::new(r"C:\proj\main.neo")),
        "file:///C:/proj/main.neo"
    );
    assert_eq!(
        path_to_uri(Path::new("C:/proj/my file.neo")),
        "file:///C:/proj/my%20file.neo"
    );
    assert_eq!(
        path_to_uri(Path::new(r"\\server\share\foo.neo")),
        "file://server/share/foo.neo"
    );
    assert_eq!(
        path_to_uri(Path::new("//server/share/foo.neo")),
        "file://server/share/foo.neo"
    );
}

#[test]
fn lsp_lifecycle_enforces_initialize_exit_codes_and_message_size_limit() {
    // 1. Request before `initialize` returns -32002; notification is ignored; `exit` without `shutdown` returns 1.
    let mut input_no_shutdown = Vec::new();
    input_no_shutdown.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": "file:///tmp/ignored.neo",
                "languageId": "neo",
                "version": 1,
                "text": ""
            }
        }
    })));
    input_no_shutdown.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": "file:///tmp/ignored.neo" },
            "position": { "line": 0, "character": 0 }
        }
    })));
    input_no_shutdown.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut out1 = Vec::new();
    let code1 = run_lsp_io_with_exit_code(Cursor::new(input_no_shutdown), &mut out1)
        .expect("run LSP without shutdown");
    assert_eq!(code1, 1, "exit without shutdown must return exit code 1");
    let msgs1 = decode_lsp_messages(&out1);
    assert_eq!(msgs1.len(), 1, "only the pre-init error should be sent: {msgs1:#?}");
    assert_eq!(msgs1[0].get("id"), Some(&json!(10)));
    assert_eq!(msgs1[0].pointer("/error/code"), Some(&json!(-32002)));

    // 2. Clean `initialize` + `shutdown` + `exit` returns exit code 0.
    let mut input_clean = Vec::new();
    input_clean.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    })));
    input_clean.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "shutdown",
        "params": null
    })));
    input_clean.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));
    let mut out2 = Vec::new();
    let code2 =
        run_lsp_io_with_exit_code(Cursor::new(input_clean), &mut out2).expect("run clean LSP");
    assert_eq!(code2, 0, "exit after shutdown must return exit code 0");

    // 3. Oversized Content-Length (> MAX_LSP_MESSAGE_BYTES) fails cleanly with InvalidData instead of OOMing.
    let oversized = format!("Content-Length: {}\r\n\r\n{{}}", MAX_LSP_MESSAGE_BYTES + 1);
    let mut out3 = Vec::new();
    let err = run_lsp_io_with_exit_code(Cursor::new(oversized.into_bytes()), &mut out3)
        .expect_err("oversized message should return io::Error");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn lsp_registers_dynamic_file_watchers_and_ignores_client_response() {
    let mut input = Vec::new();
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "capabilities": {
                "workspace": {
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": true
                    }
                }
            }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));
    // Client responds to our `client/registerCapability` request; server must ignore it cleanly.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": "neo-register-watchers",
        "result": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    let code = run_lsp_io_with_exit_code(Cursor::new(input), &mut output).expect("run LSP");
    assert_eq!(code, 0);
    let msgs = decode_lsp_messages(&output);

    let reg_req = msgs
        .iter()
        .find(|m| m.get("method") == Some(&json!("client/registerCapability")))
        .expect("expected client/registerCapability server-to-client request");
    assert_eq!(reg_req.get("id"), Some(&json!("neo-register-watchers")));
    assert_eq!(
        reg_req.pointer("/params/registrations/0/id"),
        Some(&json!("neo-file-watchers"))
    );
    assert_eq!(
        reg_req.pointer("/params/registrations/0/method"),
        Some(&json!("workspace/didChangeWatchedFiles"))
    );
    assert_eq!(
        reg_req.pointer("/params/registrations/0/registerOptions/watchers"),
        Some(&json!([
            { "globPattern": "**/*.neo" },
            { "globPattern": "**/neo.toml" }
        ]))
    );

    // Ensure no error response was emitted for the client's reply.
    assert!(
        !msgs.iter().any(|m| m.get("error").is_some()),
        "unexpected JSON-RPC error in responses: {msgs:#?}"
    );
}

#[test]
fn lsp_surfaces_closed_imported_file_errors_and_clears_when_fixed() {
    let tmp = TempDir::new("lsp_closed_dep_err");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n");

    // Closed dependency has a width-mismatch error inside its module body.
    let helper_broken = concat!(
        "pub module Helper {\n",
        "  input a: Int(8),\n",
        "  output b: Int(16),\n",
        "} {\n",
        "  assign b = a;\n",
        "}\n",
    );
    let helper_fixed = concat!(
        "pub module Helper {\n",
        "  input a: Int(8),\n",
        "  output b: Int(16),\n",
        "} {\n",
        "  assign b = a.zextend(16);\n",
        "}\n",
    );
    let main_src = concat!(
        "import helper::Helper;\n",
        "\n",
        "@top\n",
        "module Top {\n",
        "  input x: Int(8),\n",
        "  output y: Int(16),\n",
        "} {\n",
        "  mod h = Helper();\n",
        "  assign h.a = x;\n",
        "  assign y = h.b;\n",
        "}\n",
    );

    let helper_path = tmp
        .write_file("src/helper.neo", helper_broken)
        .canonicalize()
        .unwrap();
    let main_path = tmp
        .write_file("src/main.neo", main_src)
        .canonicalize()
        .unwrap();
    let helper_uri = path_to_uri(&helper_path);
    let main_uri = path_to_uri(&main_path);

    // Use a two-phase pipe/session: first open main.neo while helper.neo is broken on disk,
    // then fix helper.neo on disk and send workspace/didChangeWatchedFiles!
    let (client_rx, mut server_tx) = std::io::pipe().expect("create pipe");
    let mut output = Vec::new();

    std::thread::scope(|s| {
        let handle = s.spawn(|| {
            let reader = std::io::BufReader::new(client_rx);
            run_lsp_io_with_exit_code(reader, &mut output)
        });

        use std::io::Write;
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "capabilities": {
                        "textDocument": {
                            "publishDiagnostics": { "relatedInformation": true }
                        }
                    }
                }
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            })))
            .unwrap();
        // Open ONLY main.neo (helper.neo remains CLOSED!).
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": main_uri,
                        "languageId": "neo",
                        "version": 1,
                        "text": main_src
                    }
                }
            })))
            .unwrap();
        server_tx.flush().unwrap();

        // Give server a moment to finish checking main.neo before mutating helper.neo on disk.
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Now fix helper.neo on disk and notify server via didChangeWatchedFiles (type 2 = Changed).
        std::fs::write(&helper_path, helper_fixed).unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "workspace/didChangeWatchedFiles",
                "params": {
                    "changes": [{ "uri": helper_uri, "type": 2 }]
                }
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "shutdown",
                "params": null
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "exit",
                "params": null
            })))
            .unwrap();
        server_tx.flush().unwrap();
        drop(server_tx);

        let code = handle.join().unwrap().expect("run LSP");
        assert_eq!(code, 0);
    });

    let msgs = decode_lsp_messages(&output);

    let main_diags: Vec<&Vec<Value>> = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(main_uri))
        })
        .map(|m| m.pointer("/params/diagnostics").unwrap().as_array().unwrap())
        .collect();
    let helper_diags: Vec<&Vec<Value>> = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(helper_uri))
        })
        .map(|m| m.pointer("/params/diagnostics").unwrap().as_array().unwrap())
        .collect();

    assert!(
        main_diags.len() >= 2,
        "expected error then clear on main.neo, got: {main_diags:#?}"
    );
    // Initial check: main.neo gets summary diagnostic pointing to helper.neo!
    assert!(
        main_diags[0].iter().any(|d| {
            d.get("message")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("imported module has errors"))
        }),
        "expected `imported module has errors` summary on main.neo, got: {:#?}",
        main_diags[0]
    );
    assert!(
        main_diags[0][0]
            .pointer("/relatedInformation/0/location/uri")
            == Some(&json!(helper_uri)),
        "expected relatedInformation pointing to helper.neo: {:#?}",
        main_diags[0]
    );
    // After fixing helper.neo: main.neo diagnostics clear.
    assert!(
        main_diags.last().unwrap().is_empty(),
        "expected main.neo diagnostics to clear after fix: {main_diags:#?}"
    );

    // Closed helper.neo ALSO received its exact diagnostics and then cleared!
    assert_eq!(
        helper_diags.len(),
        2,
        "expected publish then clear on closed helper.neo, got: {helper_diags:#?}"
    );
    assert!(
        !helper_diags[0].is_empty(),
        "expected error diagnostics published for closed helper.neo"
    );
    assert!(
        helper_diags[1].is_empty(),
        "expected stale diagnostics on closed helper.neo to clear after fix"
    );
}

#[test]
fn lsp_surfaces_two_file_circular_import_on_open_file_and_clears_when_fixed() {
    let tmp = TempDir::new("lsp_circular_import");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/a.neo\"\n");

    let a_src = "import b::B;\npub enum A { A = 0 }\n";
    let b_cyclic = "import a::A;\npub enum B { B = 0 }\n";
    let a_fixed = "pub enum A { A = 0 }\n";

    let a_path = tmp.write_file("src/a.neo", a_src).canonicalize().unwrap();
    let b_path = tmp.write_file("src/b.neo", b_cyclic).canonicalize().unwrap();
    let a_uri = path_to_uri(&a_path);
    let b_uri = path_to_uri(&b_path);

    let mut input = Vec::new();
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": { "relatedInformation": true }
                }
            }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));
    // Open only a.neo (b.neo stays closed).
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": a_uri,
                "languageId": "neo",
                "version": 1,
                "text": a_src
            }
        }
    })));
    // Barrier before fixing a.neo.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": a_uri } }
    })));
    // Break the cycle in a.neo.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": a_uri, "version": 2 },
            "contentChanges": [{ "text": a_fixed }]
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    let code = run_lsp_io_with_exit_code(Cursor::new(input), &mut output).expect("run LSP");
    assert_eq!(code, 0);
    let msgs = decode_lsp_messages(&output);

    let a_diags: Vec<&Vec<Value>> = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(a_uri))
        })
        .map(|m| m.pointer("/params/diagnostics").unwrap().as_array().unwrap())
        .collect();
    let b_diags: Vec<&Vec<Value>> = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(b_uri))
        })
        .map(|m| m.pointer("/params/diagnostics").unwrap().as_array().unwrap())
        .collect();

    assert_eq!(a_diags.len(), 2, "expected error then clear on a.neo: {a_diags:#?}");
    assert!(
        a_diags[0]
            .iter()
            .any(|d| d.get("code") == Some(&json!("circular_import"))),
        "expected circular_import anchored on open a.neo, got: {:#?}",
        a_diags[0]
    );
    assert!(a_diags[1].is_empty(), "expected a.neo diagnostics to clear");

    assert_eq!(b_diags.len(), 2, "expected error then clear on closed b.neo: {b_diags:#?}");
    assert!(
        b_diags[0]
            .iter()
            .any(|d| d.get("code") == Some(&json!("circular_import"))),
        "expected circular_import published on closed b.neo, got: {:#?}",
        b_diags[0]
    );
    assert!(b_diags[1].is_empty(), "expected b.neo stale diagnostics to clear");
}

#[test]
fn lsp_clears_import_not_found_when_missing_file_is_created() {
    let tmp = TempDir::new("lsp_create_missing");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n");

    let main_src = concat!(
        "import missing::Foo;\n",
        "\n",
        "@top\n",
        "module Top {\n",
        "  input a: Foo,\n",
        "  output b: Foo,\n",
        "} {\n",
        "  assign b = a;\n",
        "}\n",
    );
    let main_path = tmp
        .write_file("src/main.neo", main_src)
        .canonicalize()
        .unwrap();
    let missing_path = main_path.parent().unwrap().join("missing.neo");
    let main_uri = path_to_uri(&main_path);
    let missing_uri = path_to_uri(&missing_path);

    let (client_rx, mut server_tx) = std::io::pipe().expect("create pipe");
    let mut output = Vec::new();

    std::thread::scope(|s| {
        let handle = s.spawn(|| {
            let reader = std::io::BufReader::new(client_rx);
            run_lsp_io_with_exit_code(reader, &mut output)
        });

        use std::io::Write;
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "capabilities": {} }
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": main_uri,
                        "languageId": "neo",
                        "version": 1,
                        "text": main_src
                    }
                }
            })))
            .unwrap();
        server_tx.flush().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(100));

        // Create the previously missing file and send didChangeWatchedFiles (type 1 = Created).
        std::fs::write(&missing_path, "pub enum Foo { Zero = 0, One = 1 }\n").unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "workspace/didChangeWatchedFiles",
                "params": {
                    "changes": [{ "uri": missing_uri, "type": 1 }]
                }
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "shutdown",
                "params": null
            })))
            .unwrap();
        server_tx
            .write_all(&encode_lsp_message(&json!({
                "jsonrpc": "2.0",
                "method": "exit",
                "params": null
            })))
            .unwrap();
        server_tx.flush().unwrap();
        drop(server_tx);

        let code = handle.join().unwrap().expect("run LSP");
        assert_eq!(code, 0);
    });

    let msgs = decode_lsp_messages(&output);
    let main_diags: Vec<&Vec<Value>> = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(main_uri))
        })
        .map(|m| m.pointer("/params/diagnostics").unwrap().as_array().unwrap())
        .collect();

    assert_eq!(main_diags.len(), 2, "expected error then clear on main.neo: {main_diags:#?}");
    assert!(
        main_diags[0]
            .iter()
            .any(|d| d.get("code") == Some(&json!("import_not_found"))),
        "expected import_not_found initially, got: {:#?}",
        main_diags[0]
    );
    assert!(
        main_diags[1].is_empty(),
        "expected import_not_found to clear after file creation, got: {:#?}",
        main_diags[1]
    );
}

#[test]
fn lsp_skips_identical_did_change_and_coalesces_burst_and_handles_cancel() {
    let tmp = TempDir::new("lsp_coalesce");
    let v1 = "@top\nmodule Top {\n  input a: Int(8),\n  output b: Int(8),\n} {\n  assign b = a;\n}\n";
    let v2_bad = "@top\nmodule Top {\n  input a: Int(8),\n  output b: Int(16),\n} {\n  assign b = a;\n}\n";
    let v3_bad = "@top\nmodule Top {\n  input a: Int(8),\n  output b: Int(32),\n} {\n  assign b = a;\n}\n";
    let v4_bad = "@top\nmodule Top {\n  input a: Int(8),\n  output b: Int(64),\n} {\n  assign b = a;\n}\n";
    let v5_good = "@top\nmodule Top {\n  input a: Int(16),\n  output b: Int(16),\n} {\n  assign b = a;\n}\n";

    let main_path = tmp.write_file("top.neo", v1).canonicalize().unwrap();
    let main_uri = path_to_uri(&main_path);

    let mut input = Vec::new();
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
    // 1. didOpen v1 -> publish #1 (clean)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": main_uri,
                "languageId": "neo",
                "version": 1,
                "text": v1
            }
        }
    })));
    // 2. Identical-text didChange -> MUST NOT republish!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": main_uri, "version": 2 },
            "contentChanges": [{ "text": v1 }]
        }
    })));
    // Barrier before burst so identical-text didChange is evaluated on its own.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": main_uri } }
    })));
    // 3. Rapid burst of 4 queued didChanges (v2_bad, v3_bad, v4_bad, v5_good) ->
    //    coalesces to ONLY v5_good (1 publish, 0 errors)!
    for (ver, txt) in [(3, v2_bad), (4, v3_bad), (5, v4_bad), (6, v5_good)] {
        input.extend(encode_lsp_message(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": main_uri, "version": ver },
                "contentChanges": [{ "text": txt }]
            }
        })));
    }
    // 4. Queued request cancelled by `$/cancelRequest` -> replies -32800 RequestCancelled!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 5, "character": 13 }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancelRequest",
        "params": { "id": 99 }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    let code = run_lsp_io_with_exit_code(Cursor::new(input), &mut output).expect("run LSP");
    assert_eq!(code, 0);
    let msgs = decode_lsp_messages(&output);

    let diag_events: Vec<&Vec<Value>> = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(main_uri))
        })
        .map(|m| m.pointer("/params/diagnostics").unwrap().as_array().unwrap())
        .collect();

    // Only 2 publishDiagnostics events total:
    //   [0]: didOpen (v1) -> clean
    //   (identical-text v2 skipped!)
    //   (burst v2_bad, v3_bad, v4_bad coalesced away!)
    //   [1]: v5_good -> clean
    assert_eq!(
        diag_events.len(),
        2,
        "expected exactly 2 publishDiagnostics (identical skipped & 4-edit burst coalesced), got: {diag_events:#?}"
    );
    assert!(diag_events[0].is_empty());
    assert!(diag_events[1].is_empty());

    // Cancelled request id=99 returned -32800.
    let cancel_resp = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(99)))
        .expect("expected response for cancelled request 99");
    assert_eq!(cancel_resp.pointer("/error/code"), Some(&json!(-32800)));
}

#[test]
fn cli_build_refuses_to_overwrite_input_source_file() {
    let tmp = TempDir::new("build_no_overwrite");
    let src = "@top\nmodule Safe {\n  input a: Int(8),\n  output b: Int(8),\n} {\n  assign b = a;\n}\n";
    let src_path = tmp.write_file("safe.neo", src);
    let src_str = src_path.to_str().unwrap();

    let (code, stdout, stderr) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "sv",
        "--out",
        src_str,
    ]);
    assert_eq!(code, 1, "expected exit code 1 when --out targets input .neo file");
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
fn lsp_hover_formats_symbolic_widths_and_generics_cleanly() {
    let tmp = TempDir::new("lsp_symbolic_hover");
    let src = concat!(
        "module ArrayEx(T: LogicType, len: Pos, t: Timing) where len: len >= 2 {\n",
        "  input raddr(t): Bits(clog2(len)),\n",
        "  output rdata(t): T,\n",
        "} {\n",
        "  logic mem(t): Array(T, len);\n",
        "  assign rdata = mem.select(raddr);\n",
        "}\n",
    );
    let path = tmp.write_file("array_ex.neo", src);
    let uri = path_to_uri(&path);

    let mut input = Vec::new();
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
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": uri,
                "languageId": "neo",
                "version": 1,
                "text": src
            }
        }
    })));
    // Hover on `raddr` in `assign rdata = mem.select(raddr);` (line 5, col 30).
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 5, "character": 30 }
        }
    })));
    // Hover on `rdata` in `assign rdata = mem.select(raddr);` (line 5, col 10).
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 5, "character": 10 }
        }
    })));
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

    let raddr_val = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .and_then(|m| m.pointer("/result/contents/value"))
        .and_then(Value::as_str)
        .expect("hover response for `raddr`");
    assert!(
        raddr_val.contains("raddr: Bits(clog2(len))"),
        "expected clean type in raddr hover, got:\n{raddr_val}"
    );
    assert!(
        raddr_val.contains("timing: t (__defaultClock), width: clog2(len)"),
        "expected clean width in raddr hover, got:\n{raddr_val}"
    );
    assert!(
        !raddr_val.contains('!'),
        "unexpected Z3 fresh suffix `!` in raddr hover:\n{raddr_val}"
    );

    let rdata_val = responses
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .and_then(|m| m.pointer("/result/contents/value"))
        .and_then(Value::as_str)
        .expect("hover response for `rdata`");
    assert!(
        rdata_val.contains("rdata: T"),
        "expected generic parameter name `T` in rdata hover, got:\n{rdata_val}"
    );
    assert!(
        rdata_val.contains("timing: t (__defaultClock), width: T.width"),
        "expected clean `T.width` in rdata hover, got:\n{rdata_val}"
    );
    assert!(
        !rdata_val.contains('!') && !rdata_val.contains("T#") && !rdata_val.contains("__generic_width_"),
        "leaked internal identifier in rdata hover:\n{rdata_val}"
    );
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
  input a(t): Bits(4),
  output b(t): Bits(4),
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
fn lsp_untitled_document_diagnostics_hover_and_inlay_hints() {
    let untitled_uri = "untitled:Untitled-1";
    let src = concat!(
        "module Scratch(t: Timing) {\n",
        "  input a(t): Int(8),\n",
        "  input opt(t): Option(Int(8)),\n",
        "  output y(t): Int(8),\n",
        "} {\n",
        "  let doubled = a + a;\n",
        "  assign y = match opt {\n",
        "    Valid(v) => v + doubled,\n",
        "    Invalid => 0#8,\n",
        "  };\n",
        "}\n",
    );

    let mut input = Vec::new();
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "capabilities": {},
            "initializationOptions": { "z3TimeoutMs": 3000, "inlayHints": true }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": untitled_uri,
                "languageId": "neo",
                "version": 1,
                "text": src
            }
        }
    })));
    // Hover on `doubled` (line 5, col 6)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": untitled_uri },
            "position": { "line": 5, "character": 6 }
        }
    })));
    // Inlay hints for whole file
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/inlayHint",
        "params": {
            "textDocument": { "uri": untitled_uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 11, "character": 0 }
            }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": untitled_uri } }
    })));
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
    run_lsp_io(&input[..], &mut output).expect("lsp session");
    let messages = decode_lsp_messages(&output);

    // Published diagnostics for `untitled:Untitled-1` must exist and be clean.
    let diag_msg = messages
        .iter()
        .find(|m| {
            m.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && m.pointer("/params/uri").and_then(Value::as_str) == Some(untitled_uri)
        })
        .expect("publishDiagnostics for untitled document");
    assert_eq!(
        diag_msg
            .pointer("/params/diagnostics")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "expected zero diagnostics on valid untitled buffer, got: {diag_msg}"
    );

    // Hover on `doubled` reports `Int(8)`.
    let hover_val = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .and_then(|m| m.pointer("/result/contents/value"))
        .and_then(Value::as_str)
        .expect("hover on untitled buffer");
    assert!(hover_val.contains("doubled: Int(8)"), "{hover_val}");

    // Inlay hints include `: Int(8)` for both `let doubled` (line 5) and `Valid(v)` (line 7).
    let hints = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("inlayHint array");
    assert!(
        hints.iter().any(|h| {
            h.pointer("/position/line") == Some(&json!(5))
                && h.get("label") == Some(&json!(": Int(8)"))
        }),
        "expected inlay hint for `let doubled`, got: {hints:?}"
    );
    assert!(
        hints.iter().any(|h| {
            h.pointer("/position/line") == Some(&json!(7))
                && h.get("label") == Some(&json!(": Int(8)"))
        }),
        "expected inlay hint for `match` binding `v`, got: {hints:?}"
    );
}

#[test]
fn lsp_hierarchical_symbols_highlight_rename_workspace_symbols_and_signature_help() {
    let tmp = TempDir::new("lsp_ide_features");
    tmp.write_file(
        "neo.toml",
        "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n",
    );
    let types_src = concat!(
        "pub struct Pair(w: Pos) {\n",
        "  lo: Int(w),\n",
        "  hi: Int(w),\n",
        "  get sum: Int(w) => lo + hi,\n",
        "}\n",
        "\n",
        "pub enum Op {\n",
        "  Add = 0,\n",
        "  Sub = 1,\n",
        "}\n",
    );
    let main_src = concat!(
        "import types::{ Pair, Op };\n",
        "\n",
        "@top\n",
        "module Top(w: Pos, t: Timing) {\n",
        "  input p(t): Pair(w),\n",
        "  input op(t): Op,\n",
        "  output out(t): Int(w),\n",
        "} {\n",
        "  logic acc(t): Int(w) = p.lo + p.hi;\n",
        "  assign out = (op == Op.Add) ? acc : p.sum;\n",
        "}\n",
    );
    let extra_src = concat!(
        "pub module ExtraUnopenedModule(t: Timing) {\n",
        "  input x(t): Bits(4),\n",
        "  output y(t): Bits(4),\n",
        "} {\n",
        "  assign y = x;\n",
        "}\n",
    );
    let sig_src = concat!(
        "import types::Pair;\n",
        "module SigTest(w: Pos, t: Timing) {\n",
        "  input x(t): Int(8),\n",
        "  output y(t): Int(16),\n",
        "} {\n",
        "  logic p(t): Pair(8);\n",
        "  assign p = .{ lo: x, hi: x };\n",
        "  assign y = x.zextend(16) + p.sum.zextend(16);\n",
        "  mod sub = SigTest(8, t);\n",
        "}\n",
    );

    let types_path = tmp.write_file("src/types.neo", types_src).canonicalize().unwrap();
    let main_path = tmp.write_file("src/main.neo", main_src).canonicalize().unwrap();
    let _extra_path = tmp.write_file("src/extra.neo", extra_src).canonicalize().unwrap();
    let sig_path = tmp.write_file("src/sig.neo", sig_src).canonicalize().unwrap();

    let root_uri = path_to_uri(tmp.path());
    let types_uri = path_to_uri(&types_path);
    let main_uri = path_to_uri(&main_path);
    let sig_uri = path_to_uri(&sig_path);

    let mut input = Vec::new();
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "workspaceFolders": [{ "uri": root_uri, "name": "proj" }],
            "capabilities": {
                "textDocument": {
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true }
                }
            }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));
    for (uri, text) in [(&types_uri, types_src), (&main_uri, main_src), (&sig_uri, sig_src)] {
        input.extend(encode_lsp_message(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": uri, "languageId": "neo", "version": 1, "text": text }
            }
        })));
    }
    // id 2: hierarchical documentSymbol on types.neo
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": types_uri } }
    })));
    // id 3: hierarchical documentSymbol on main.neo
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": main_uri } }
    })));
    // id 4: documentHighlight on `acc` (line 8, col 8 in main.neo)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "textDocument/documentHighlight",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 8, "character": 8 }
        }
    })));
    // id 5: prepareRename on `Pair` in types.neo (line 0, col 12)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "textDocument/prepareRename",
        "params": {
            "textDocument": { "uri": types_uri },
            "position": { "line": 0, "character": 12 }
        }
    })));
    // id 6: rename `Pair` -> `WordPair` across types.neo, main.neo, sig.neo
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": types_uri },
            "position": { "line": 0, "character": 12 },
            "newName": "WordPair"
        }
    })));
    // id 7: invalid rename to keyword `module` must fail with error
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": types_uri },
            "position": { "line": 0, "character": 12 },
            "newName": "module"
        }
    })));
    // id 8: workspace/symbol query "extra" finds unopened `ExtraUnopenedModule`
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "workspace/symbol",
        "params": { "query": "extra" }
    })));
    // id 9: signatureHelp inside `SigTest(8, t)` at `t` (line 8, col 24)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "textDocument/signatureHelp",
        "params": {
            "textDocument": { "uri": sig_uri },
            "position": { "line": 8, "character": 24 }
        }
    })));
    // id 10: signatureHelp inside `x.zextend(16)` at `16` (line 7, col 24)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "textDocument/signatureHelp",
        "params": {
            "textDocument": { "uri": sig_uri },
            "position": { "line": 7, "character": 24 }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    run_lsp_io(&input[..], &mut output).expect("lsp session");
    let msgs = decode_lsp_messages(&output);

    // Capabilities advertised
    let init_resp = msgs.iter().find(|m| m.get("id") == Some(&json!(1))).unwrap();
    assert_eq!(init_resp.pointer("/result/capabilities/documentHighlightProvider"), Some(&json!(true)));
    assert_eq!(init_resp.pointer("/result/capabilities/workspaceSymbolProvider"), Some(&json!(true)));
    assert_eq!(init_resp.pointer("/result/capabilities/inlayHintProvider"), Some(&json!(true)));
    assert_eq!(
        init_resp.pointer("/result/capabilities/renameProvider/prepareProvider"),
        Some(&json!(true))
    );
    assert_eq!(
        init_resp.pointer("/result/capabilities/signatureHelpProvider/triggerCharacters"),
        Some(&json!(["(", ","]))
    );

    // Hierarchical documentSymbol on types.neo: Pair has children lo, hi, sum; Op has Add, Sub.
    let type_syms = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .unwrap();
    let pair_sym = type_syms.iter().find(|s| s.get("name") == Some(&json!("Pair"))).unwrap();
    assert_eq!(pair_sym.get("detail"), Some(&json!("(w: Pos)")));
    let pair_children: Vec<&str> = pair_sym
        .get("children")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(pair_children, vec!["lo", "hi", "sum"]);

    // Hierarchical documentSymbol on main.neo: Top has `@top (w: Pos, t: Timing)` and children p, op, out, acc.
    let main_syms = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .unwrap();
    let top_sym = main_syms.iter().find(|s| s.get("name") == Some(&json!("Top"))).unwrap();
    assert_eq!(top_sym.get("detail"), Some(&json!("@top (w: Pos, t: Timing)")));
    let top_children: Vec<&str> = top_sym
        .get("children")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(top_children, vec!["p", "op", "out", "acc"]);

    // documentHighlight on `acc`: 1 Write (def on line 8) + 1 Read (use on line 9).
    let highlights = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(4)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .unwrap();
    assert_eq!(highlights.len(), 2, "{highlights:?}");
    assert_eq!(highlights[0].get("kind"), Some(&json!(3)));
    assert_eq!(highlights[1].get("kind"), Some(&json!(2)));

    // prepareRename returns placeholder `"Pair"`.
    let prep = msgs.iter().find(|m| m.get("id") == Some(&json!(5))).unwrap();
    assert_eq!(prep.pointer("/result/placeholder"), Some(&json!("Pair")));

    // rename produces cross-file edits in types.neo, main.neo, and sig.neo.
    let rename_changes = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(6)))
        .and_then(|m| m.pointer("/result/changes"))
        .and_then(Value::as_object)
        .unwrap();
    assert!(rename_changes.contains_key(&types_uri), "{rename_changes:?}");
    assert!(rename_changes.contains_key(&main_uri), "{rename_changes:?}");
    assert!(rename_changes.contains_key(&sig_uri), "{rename_changes:?}");

    // Invalid rename returns JSON-RPC error.
    let bad_rename = msgs.iter().find(|m| m.get("id") == Some(&json!(7))).unwrap();
    assert!(bad_rename.get("error").is_some(), "{bad_rename:?}");

    // workspace/symbol finds unopened `ExtraUnopenedModule`.
    let ws_syms = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(8)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .unwrap();
    assert!(
        ws_syms
            .iter()
            .any(|s| s.get("name") == Some(&json!("ExtraUnopenedModule"))),
        "expected ExtraUnopenedModule in workspace/symbol, got: {ws_syms:?}"
    );

    // signatureHelp for `SigTest(8, t)` has activeParameter = 1.
    let sig_mod = msgs.iter().find(|m| m.get("id") == Some(&json!(9))).unwrap();
    assert_eq!(
        sig_mod.pointer("/result/signatures/0/label"),
        Some(&json!("SigTest(w: Pos, t: Timing)"))
    );
    assert_eq!(sig_mod.pointer("/result/activeParameter"), Some(&json!(1)));

    // signatureHelp for `.zextend(16)`.
    let sig_method = msgs.iter().find(|m| m.get("id") == Some(&json!(10))).unwrap();
    assert_eq!(
        sig_method.pointer("/result/signatures/0/label"),
        Some(&json!("zextend(w: UInt)"))
    );
    assert_eq!(sig_method.pointer("/result/activeParameter"), Some(&json!(0)));
}

#[test]
fn lsp_scoped_completion_type_colon_and_import_double_colon() {
    let tmp = TempDir::new("lsp_scoped_comp");
    tmp.write_file(
        "neo.toml",
        "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n",
    );
    let types_src = concat!(
        "pub struct PublicPair {\n",
        "  a: Int(8),\n",
        "}\n",
        "struct PrivateHidden {\n",
        "  b: Int(8),\n",
        "}\n",
    );
    let main_src = concat!(
        "import types::PublicPair;\n",
        "\n",
        "module ModA(t: Timing) {\n",
        "  input only_in_a(t): Int(8),\n",
        "  output out_a(t): Int(8),\n",
        "} {\n",
        "  assign out_a = only_in_a;\n",
        "}\n",
        "\n",
        "module ModB(w_param: Pos, t: Timing) {\n",
        "  input in_b(t): Int(w_param),\n",
        "  output out_b(t): Int(w_param),\n",
        "} {\n",
        "  let local_let = in_b + 1#w_param;\n",
        "  assign out_b = local_let;\n",
        "}\n",
    );
    let _types_path = tmp.write_file("src/types.neo", types_src).canonicalize().unwrap();
    let main_path = tmp.write_file("src/main.neo", main_src).canonicalize().unwrap();
    let main_uri = path_to_uri(&main_path);

    // Variant 1: edit line 0 to `import types::`
    let main_import_trigger = main_src.replace("import types::PublicPair;", "import types::");
    // Variant 2: edit line 11 to `  output out_b(t): `
    let main_type_trigger =
        main_src.replace("output out_b(t): Int(w_param),", "output out_b(t): ");

    let mut input = Vec::new();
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
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": { "uri": main_uri, "languageId": "neo", "version": 1, "text": main_src }
        }
    })));
    // id 2: completion inside ModB body (line 14, col 17 after `assign out_b = `)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 14, "character": 17 }
        }
    })));
    // Switch to `import types::` and request completion at line 0, col 14
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": main_uri, "version": 2 },
            "contentChanges": [{ "text": main_import_trigger }]
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 0, "character": 14 }
        }
    })));
    // Switch to `output out_b(t): ` and request completion at line 11, col 19
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": main_uri, "version": 3 },
            "contentChanges": [{ "text": main_type_trigger }]
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 11, "character": 19 }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "shutdown",
        "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let mut output = Vec::new();
    run_lsp_io(&input[..], &mut output).expect("lsp session");
    let msgs = decode_lsp_messages(&output);

    let labels_for = |req_id: i64| -> Vec<String> {
        msgs.iter()
            .find(|m| m.get("id") == Some(&json!(req_id)))
            .and_then(|m| m.get("result"))
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|it| it.get("label").and_then(Value::as_str).map(str::to_string))
            .collect()
    };

    // ModB scope completion includes `in_b`, `local_let`, `w_param`, and does NOT leak `only_in_a`.
    let mod_b_labels = labels_for(2);
    assert!(mod_b_labels.contains(&"in_b".to_string()), "{mod_b_labels:?}");
    assert!(mod_b_labels.contains(&"local_let".to_string()), "{mod_b_labels:?}");
    assert!(mod_b_labels.contains(&"w_param".to_string()), "{mod_b_labels:?}");
    assert!(
        !mod_b_labels.contains(&"only_in_a".to_string()),
        "ModA port leaked into ModB completion: {mod_b_labels:?}"
    );

    // `import types::` offers `PublicPair` and hides `PrivateHidden`.
    let import_labels = labels_for(3);
    assert!(import_labels.contains(&"PublicPair".to_string()), "{import_labels:?}");
    assert!(!import_labels.contains(&"PrivateHidden".to_string()), "{import_labels:?}");

    // `output out_b(t): ` offers types (`Bits`, `Int`, `PublicPair`) and excludes keywords (`assign`).
    let type_labels = labels_for(4);
    assert!(type_labels.contains(&"Bits".to_string()), "{type_labels:?}");
    assert!(type_labels.contains(&"Int".to_string()), "{type_labels:?}");
    assert!(type_labels.contains(&"PublicPair".to_string()), "{type_labels:?}");
    assert!(!type_labels.contains(&"assign".to_string()), "{type_labels:?}");
}

#[test]
fn lsp_watched_closed_dep_body_error_surfaces_with_unchanged_interface() {
    let tmp = TempDir::new("lsp_closed_dep_body_err");
    tmp.write_file(
        "neo.toml",
        "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n",
    );
    let alu_ok = concat!(
        "pub module Alu(t: Timing) {\n",
        "  input a(t): Int(8),\n",
        "  output y(t): Int(8),\n",
        "} {\n",
        "  assign y = a;\n",
        "}\n",
    );
    let alu_bad_body = concat!(
        "pub module Alu(t: Timing) {\n",
        "  input a(t): Int(8),\n",
        "  output y(t): Int(8),\n",
        "} {\n",
        "  assign y = a.zextend(16);\n",
        "}\n",
    );
    let main_src = concat!(
        "import alu::Alu;\n",
        "@top\n",
        "module Top(t: Timing) {\n",
        "  input a(t): Int(8),\n",
        "  output y(t): Int(8),\n",
        "} {\n",
        "  mod u = Alu(t);\n",
        "  assign u.a = a;\n",
        "  assign y = u.y;\n",
        "}\n",
    );
    let alu_path = tmp.write_file("src/alu.neo", alu_ok).canonicalize().unwrap();
    let main_path = tmp.write_file("src/main.neo", main_src).canonicalize().unwrap();
    let alu_uri = path_to_uri(&alu_path);
    let main_uri = path_to_uri(&main_path);

    // Step 1: open main.neo while alu.neo is clean; wait until the server replies to hover
    // id=2 (proving didOpen finished and cached alu_ok's interface_hash), then mutate alu.neo
    // on disk with an identical interface signature and send didChangeWatchedFiles.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();

    struct SignalingWriter {
        buf: Vec<u8>,
        tx: Option<std::sync::mpsc::Sender<()>>,
    }
    impl std::io::Write for SignalingWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if let Some(ref tx) = self.tx
                && decode_lsp_messages(&self.buf)
                    .iter()
                    .any(|m| m.get("id") == Some(&json!(2)))
            {
                let _ = tx.send(());
                self.tx = None;
            }
            Ok(())
        }
    }

    struct MutatingReader {
        phase1: Vec<u8>,
        phase2: Vec<u8>,
        alu_path: PathBuf,
        alu_bad: String,
        pos: usize,
        mutated: bool,
        ready_rx: std::sync::mpsc::Receiver<()>,
    }
    impl std::io::Read for MutatingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.phase1.len() {
                let n = (self.phase1.len() - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.phase1[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if !self.mutated {
                let _ = self.ready_rx.recv_timeout(std::time::Duration::from_secs(5));
                std::fs::write(&self.alu_path, &self.alu_bad)?;
                self.mutated = true;
            }
            let p2_pos = self.pos - self.phase1.len();
            if p2_pos < self.phase2.len() {
                let n = (self.phase2.len() - p2_pos).min(buf.len());
                buf[..n].copy_from_slice(&self.phase2[p2_pos..p2_pos + n]);
                self.pos += n;
                return Ok(n);
            }
            Ok(0)
        }
    }

    let mut phase1 = Vec::new();
    phase1.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    })));
    phase1.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));
    phase1.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": { "uri": main_uri, "languageId": "neo", "version": 1, "text": main_src }
        }
    })));
    phase1.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": main_uri },
            "position": { "line": 3, "character": 8 }
        }
    })));

    let mut phase2 = Vec::new();
    phase2.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeWatchedFiles",
        "params": {
            "changes": [{ "uri": alu_uri, "type": 2 }]
        }
    })));
    phase2.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "shutdown",
        "params": null
    })));
    phase2.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0",
        "method": "exit",
        "params": null
    })));

    let reader = MutatingReader {
        phase1,
        phase2,
        alu_path,
        alu_bad: alu_bad_body.to_string(),
        pos: 0,
        mutated: false,
        ready_rx,
    };
    let mut writer = SignalingWriter {
        buf: Vec::new(),
        tx: Some(ready_tx),
    };
    run_lsp_io(std::io::BufReader::new(reader), &mut writer).expect("lsp session");
    let msgs = decode_lsp_messages(&writer.buf);

    let alu_error_published = msgs.iter().any(|m| {
        m.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            && m.pointer("/params/uri").and_then(Value::as_str) == Some(alu_uri.as_str())
            && m.pointer("/params/diagnostics")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty())
    });
    assert!(
        alu_error_published,
        "expected closed dependency body error to be published for {alu_uri}, got: {msgs:#?}"
    );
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
    assert_eq!(run_cli(["neo", "init", proj_str], &mut Vec::new(), &mut err2), 1);
    assert!(String::from_utf8_lossy(&err2).contains("already exists"));

    let mut err3 = Vec::new();
    assert_eq!(
        run_cli(["neo", "init", proj_str, "--force"], &mut Vec::new(), &mut err3),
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
  input a(t): Bits(4),
  output b(t): Bits(4),
  output unused_out(t): Bits(4),
} {
  assign b = a;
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
    assert_eq!(parsed.get("code"), Some(&json!("undriven_output")));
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
  input x(t): Int(8),
  output y(t): Int(8),
} {
  assign y = x + 1#8;
}

module AltTop(t: Timing) {
  input a(t): Int(8),
  output b(t): Int(8),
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
fn lsp_remaps_stale_cross_file_def_spans_after_interface_preserving_edit() {
    let tmp = TempDir::new("lsp_live_def_span");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n");

    let helper_v1 = concat!(
        "pub enum Mode { Off = 0, On = 1 }\n",
        "pub module Buf(t: Timing) {\n",
        "  input a(t): Mode,\n",
        "  output y(t): Mode,\n",
        "} {\n",
        "  assign y = a;\n",
        "}\n",
    );
    // Insert 5 comment lines above `Mode` without changing its interface hash.
    let helper_v2 = format!(
        "// comment 1\n// comment 2\n// comment 3\n// comment 4\n// comment 5\n{helper_v1}"
    );
    let main_src = concat!(
        "import helper::{ Mode, Buf };\n",
        "@top\n",
        "module Top(t: Timing) {\n",
        "  input x(t): Mode,\n",
        "  output y(t): Mode,\n",
        "} {\n",
        "  mod u = Buf(t);\n",
        "  assign u.a = x;\n",
        "  assign y = u.y;\n",
        "}\n",
    );

    let helper_path = tmp.write_file("src/helper.neo", helper_v1).canonicalize().unwrap();
    let main_path = tmp.write_file("src/main.neo", main_src).canonicalize().unwrap();
    let helper_uri = path_to_uri(&helper_path);
    let main_uri = path_to_uri(&main_path);
    let root_uri = path_to_uri(&tmp.path().canonicalize().unwrap());

    let mut input = Vec::new();
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "rootUri": root_uri, "capabilities": {} }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "initialized", "params": {}
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": helper_uri, "languageId": "neo", "version": 1, "text": helper_v1 } }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": main_uri, "languageId": "neo", "version": 1, "text": main_src } }
    })));
    // Interface-preserving edit to helper.neo shifts `Mode` from line 0 to line 5!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": helper_uri, "version": 2 },
            "contentChanges": [{ "text": helper_v2 }]
        }
    })));
    // Go-to-definition on `Mode` in main.neo line 3 (`  input x(t): Mode,`)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "textDocument/definition",
        "params": { "textDocument": { "uri": main_uri }, "position": { "line": 3, "character": 15 } }
    })));
    // Find references on `Mode` in helper.neo line 5 (`pub enum Mode ...`)
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": helper_uri },
            "position": { "line": 5, "character": 10 },
            "context": { "includeDeclaration": true }
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "shutdown", "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "exit", "params": null
    })));

    let mut output = Vec::new();
    assert_eq!(run_lsp_io_with_exit_code(Cursor::new(input), &mut output).unwrap(), 0);
    let msgs = decode_lsp_messages(&output);

    // Tier-2 cache hit: main.neo should only have been published ONCE (not re-checked on comment edit).
    let main_diag_count = msgs
        .iter()
        .filter(|m| {
            m.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && m.pointer("/params/uri") == Some(&json!(main_uri))
        })
        .count();
    assert_eq!(main_diag_count, 1, "expected Tier-2 cache hit skipping main.neo recheck");

    // Definition from cached main.neo must jump to UPDATED line 5 in helper.neo (not stale line 0).
    let def_resp = msgs.iter().find(|m| m.get("id") == Some(&json!(2))).unwrap();
    assert_eq!(def_resp.pointer("/result/uri"), Some(&json!(helper_uri)));
    assert_eq!(
        def_resp.pointer("/result/range/start/line"),
        Some(&json!(5)),
        "expected updated line 5, got: {def_resp:#?}"
    );

    // References from helper.neo line 5 must match references in main.neo as well as helper.neo.
    let refs = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("references array");
    assert!(
        refs.iter().any(|loc| loc.get("uri") == Some(&json!(main_uri))),
        "expected references in cached main.neo, got: {refs:#?}"
    );
    assert!(
        refs.iter().any(|loc| {
            loc.get("uri") == Some(&json!(helper_uri))
                && loc.pointer("/range/start/line") == Some(&json!(5))
        }),
        "expected declaration at line 5 in helper.neo, got: {refs:#?}"
    );
}

#[test]
fn lsp_workspace_index_finds_closed_file_symbols_references_and_rename() {
    let tmp = TempDir::new("lsp_closed_workspace_index");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/closed_consumer.neo\"\n");

    let defs_src = "pub struct SharedType { a: Int(8) }\n";
    let closed_src = concat!(
        "import defs::SharedType;\n",
        "@top\n",
        "module ClosedTop(t: Timing) {\n",
        "  input x(t): SharedType,\n",
        "  output y(t): SharedType,\n",
        "} {\n",
        "  assign y = x;\n",
        "}\n",
    );

    let defs_path = tmp.write_file("src/defs.neo", defs_src).canonicalize().unwrap();
    let closed_path = tmp
        .write_file("src/closed_consumer.neo", closed_src)
        .canonicalize()
        .unwrap();
    let defs_uri = path_to_uri(&defs_path);
    let closed_uri = path_to_uri(&closed_path);
    let root_uri = path_to_uri(&tmp.path().canonicalize().unwrap());

    let mut input = Vec::new();
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "rootUri": root_uri, "capabilities": {} }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "initialized", "params": {}
    })));
    // Open ONLY defs.neo; closed_consumer.neo remains CLOSED on disk.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": defs_uri, "languageId": "neo", "version": 1, "text": defs_src } }
    })));
    // 1. workspace/symbol finds ClosedTop in the closed file.
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "workspace/symbol",
        "params": { "query": "Closed" }
    })));
    // 2. textDocument/references on SharedType in defs.neo finds references in closed_consumer.neo!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": defs_uri },
            "position": { "line": 0, "character": 13 },
            "context": { "includeDeclaration": false }
        }
    })));
    // 3. textDocument/rename on SharedType edits BOTH defs.neo AND closed_consumer.neo!
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": defs_uri },
            "position": { "line": 0, "character": 13 },
            "newName": "RenamedType"
        }
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null
    })));
    input.extend(encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "exit", "params": null
    })));

    let mut output = Vec::new();
    assert_eq!(run_lsp_io_with_exit_code(Cursor::new(input), &mut output).unwrap(), 0);
    let msgs = decode_lsp_messages(&output);

    let ws_syms = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("workspace/symbol array");
    assert!(
        ws_syms.iter().any(|s| {
            s.get("name") == Some(&json!("ClosedTop"))
                && s.pointer("/location/uri") == Some(&json!(closed_uri))
        }),
        "expected ClosedTop from closed file in workspace/symbol: {ws_syms:#?}"
    );

    let refs = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .and_then(|m| m.get("result"))
        .and_then(Value::as_array)
        .expect("references array");
    assert!(
        refs.iter().any(|loc| loc.get("uri") == Some(&json!(closed_uri))),
        "expected cross-file references in closed file, got: {refs:#?}"
    );

    let rename = msgs
        .iter()
        .find(|m| m.get("id") == Some(&json!(4)))
        .and_then(|m| m.pointer("/result/changes"))
        .and_then(Value::as_object)
        .expect("rename changes map");
    assert!(rename.contains_key(&defs_uri), "rename should edit defs.neo");
    assert!(
        rename.contains_key(&closed_uri),
        "rename should edit closed_consumer.neo: {rename:#?}"
    );
}

#[test]
fn lsp_import_completion_suggests_accessible_paths_subdirs_relative_and_groups() {
    let tmp = TempDir::new("lsp_import_paths");
    tmp.write_file("neo.toml", "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n");
    tmp.write_file(
        "src/types.neo",
        "pub struct Pair { a: Int(8), }\npub enum Op { Add = 0, Sub = 1, }\nstruct Hidden { x: Bits(1), }\n",
    );
    tmp.write_file("src/reexport.neo", "pub import types::Pair as AliasPair;\n");
    let adder_src = "import \n\npub module Adder { input a: Int(8), output y: Int(8), } { assign y = a; }\n";
    let adder_path = tmp.write_file("src/alu/adder.neo", adder_src).canonicalize().unwrap();
    let leaf_src = "import super::\n\npub struct Leaf { v: Bits(4), }\n";
    let leaf_path = tmp.write_file("src/alu/deep/leaf.neo", leaf_src).canonicalize().unwrap();
    let main_base = "import \nimport reexport::AliasPair;\n\n@top\nmodule Top { input x: Int(8), output y: Int(8), } { assign y = x; }\n";
    let main_path = tmp.write_file("src/main.neo", main_base).canonicalize().unwrap();

    let main_uri = path_to_uri(&main_path);
    let adder_uri = path_to_uri(&adder_path);
    let leaf_uri = path_to_uri(&leaf_path);
    let overlay_uri = path_to_uri(&main_path.parent().unwrap().join("draft_mod.neo"));

    let mut input = Vec::new();
    let push = |buf: &mut Vec<u8>, msg: Value| buf.extend(encode_lsp_message(&msg));
    let open = |buf: &mut Vec<u8>, uri: &str, text: &str| {
        push(buf, json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "languageId": "neo", "version": 1, "text": text } }
        }));
    };
    let edit_and_complete = |buf: &mut Vec<u8>, uri: &str, ver: i64, text: &str, id: i64, line: u32, ch: u32| {
        push(buf, json!({
            "jsonrpc": "2.0", "method": "textDocument/didChange",
            "params": { "textDocument": { "uri": uri, "version": ver }, "contentChanges": [{ "text": text }] }
        }));
        push(buf, json!({
            "jsonrpc": "2.0", "id": id, "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": { "line": line, "character": ch } }
        }));
    };
    let complete = |buf: &mut Vec<u8>, uri: &str, id: i64, line: u32, ch: u32| {
        push(buf, json!({
            "jsonrpc": "2.0", "id": id, "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": { "line": line, "character": ch } }
        }));
    };

    push(&mut input, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }));
    push(&mut input, json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
    open(&mut input, &overlay_uri, "pub struct Draft { x: Bits(1), }\n");
    open(&mut input, &main_uri, main_base);
    complete(&mut input, &main_uri, 2, 0, 7); // `import ` in src/main.neo

    let main_edits: &[(i64, &str, u32, u32)] = &[
        (3, "// note;\nimport al\n", 1, 9),      // comment + partial first segment
        (4, "import alu:\n", 0, 11),             // single `:` suppressed (no type leak)
        (5, "import alu::\n", 0, 12),            // directory without alu.neo
        (6, "import alu::adder::\n", 0, 19),     // nested module file
        (7, "import types::{ Op, \n", 0, 20),    // group excludes Op & Hidden
        (8, "import types::Op \n", 0, 17),       // suggests `as`
        (9, "import types::Op as \n", 0, 20),    // alias suppressed
    ];
    for (idx, &(id, replacement, line, ch)) in main_edits.iter().enumerate() {
        let text = main_base.replace("import \n", replacement);
        edit_and_complete(&mut input, &main_uri, (idx + 2) as i64, &text, id, line, ch);
    }

    open(&mut input, &adder_uri, adder_src);
    complete(&mut input, &adder_uri, 10, 0, 7); // `import ` in src/alu/adder.neo
    edit_and_complete(&mut input, &adder_uri, 2, &adder_src.replace("import \n", "import super::\n"), 11, 0, 14);
    edit_and_complete(&mut input, &adder_uri, 3, &adder_src.replace("import \n", "import super::super::\n"), 12, 0, 21);

    open(&mut input, &leaf_uri, leaf_src);
    complete(&mut input, &leaf_uri, 13, 0, 14); // `import super::` in src/alu/deep/leaf.neo

    push(&mut input, json!({ "jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null }));
    push(&mut input, json!({ "jsonrpc": "2.0", "method": "exit", "params": null }));

    let mut output = Vec::new();
    assert_eq!(run_lsp_io_with_exit_code(Cursor::new(input), &mut output).unwrap(), 0);
    let msgs = decode_lsp_messages(&output);
    let labels_for = |req_id: i64| -> Vec<String> {
        msgs.iter()
            .find(|m| m.get("id") == Some(&json!(req_id)))
            .and_then(|m| m.get("result"))
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|it| it.get("label").and_then(Value::as_str).map(str::to_string))
            .collect()
    };

    let root_labels = labels_for(2);
    for exp in ["alu", "types", "reexport", "draft_mod", "self"] {
        assert!(root_labels.contains(&exp.to_string()), "missing `{exp}`: {root_labels:?}");
    }
    for bad in ["main", "super", "Top", "Bits", "Int", "assign", "module"] {
        assert!(!root_labels.contains(&bad.to_string()), "unexpected `{bad}`: {root_labels:?}");
    }
    assert!(labels_for(3).contains(&"alu".to_string()) && !labels_for(3).contains(&"Top".to_string()));
    assert!(labels_for(4).is_empty());
    assert_eq!(labels_for(5), vec!["adder", "deep"]);
    assert_eq!(labels_for(6), vec!["Adder"]);
    assert_eq!(labels_for(7), vec!["Pair"]);
    assert_eq!(labels_for(8), vec!["as"]);
    assert!(labels_for(9).is_empty());
    for exp in ["alu", "main", "types", "reexport", "self", "super"] {
        assert!(labels_for(10).contains(&exp.to_string()));
    }
    assert!(labels_for(11).contains(&"types".to_string()) && !labels_for(11).contains(&"super".to_string()));
    assert!(labels_for(12).is_empty());
    for exp in ["adder", "deep", "super"] {
        assert!(labels_for(13).contains(&exp.to_string()));
    }
}
