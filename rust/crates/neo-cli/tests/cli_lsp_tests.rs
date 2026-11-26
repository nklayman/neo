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
        .join("../../../examples/simple/imports/src/main.neo")
        .canonicalize()
        .expect("locate examples/simple/imports/src/main.neo")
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

    // 2. FIRRTL to stdout
    let (code, fir_out, stderr) = run_cli_capture(&[
        "neo",
        "build",
        main_str,
        "--format",
        "firrtl",
        "--prune-unused-clocks",
    ]);
    assert_eq!(code, 0, "firrtl build failed:\n{stderr}");
    assert!(
        fir_out.contains("FIRRTL version 3.3.0"),
        "missing FIRRTL header:\n{fir_out}"
    );
    assert!(
        fir_out.contains("circuit Top :"),
        "missing circuit Top:\n{fir_out}"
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
fn cli_build_firrtl_four_state_error_and_allow_x_as_zero() {
    let tmp = TempDir::new("build_firrtl_x");
    let src = tmp.write_file(
        "top.neo",
        "@top\nmodule Top {\n  output y: Bits(4),\n} {\n  assign y = \"10x0\";\n}\n",
    );
    let src_str = src.to_str().unwrap();

    let (code, _stdout, stderr) =
        run_cli_capture(&["neo", "build", src_str, "--format", "firrtl"]);
    assert_eq!(code, 1, "expected 4-state literal error in FIRRTL");
    assert!(
        stderr.contains("4-state") || stderr.contains("allow_x_as_zero"),
        "unexpected stderr:\n{stderr}"
    );

    let (code_ok, fir_out, stderr_ok) = run_cli_capture(&[
        "neo",
        "build",
        src_str,
        "--format",
        "firrtl",
        "--allow-x-as-zero",
    ]);
    assert_eq!(code_ok, 0, "expected --allow-x-as-zero to succeed:\n{stderr_ok}");
    assert!(fir_out.contains("FIRRTL version 3.3.0"));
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
