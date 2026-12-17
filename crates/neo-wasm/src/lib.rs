//! In-memory Neo LSP and hardware compiler facade for native tests and `wasm32-unknown-emscripten`
//! C-ABI exports.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use neo_check::CheckOptions;
use neo_diag::{Diagnostic, DiagnosticFormatter, SourceDb};
#[cfg(feature = "dyno")]
use neo_dyno::{DynoOptions, emit_dyno};
use neo_firrtl::{FirrtlOptions, emit_firrtl};
use neo_ir::IrDesign;
use neo_lsp::LspSession;
use neo_sv::{SvOptions, emit_rohd_stubs, emit_sv};
use neo_workspace::{MemorySourceProvider, Workspace, normalize_lexical_path};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CompileDiagnostic {
    severity: String,
    code: String,
    message: String,
    line: usize,
    col: usize,
    end_line: usize,
    end_col: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CompileResponse {
    ok: bool,
    format: String,
    output: String,
    diagnostics: Vec<CompileDiagnostic>,
    formatted_diagnostics: String,
}

/// Stateful, single-threaded, in-memory Neo playground instance combining the real Neo LSP
/// server and the full check/elaborate/emit compiler pipeline.
pub struct Playground {
    lsp: LspSession,
    virtual_files: HashMap<PathBuf, String>,
}

impl Default for Playground {
    fn default() -> Self {
        Self::new()
    }
}

impl Playground {
    /// Creates a new playground instance.
    ///
    /// Clients should send standard LSP `initialize` and `initialized` JSON-RPC messages via
    /// [`Self::lsp_message`] before issuing document notifications or IDE requests.
    pub fn new() -> Self {
        Self {
            lsp: LspSession::new(),
            virtual_files: HashMap::new(),
        }
    }

    /// Inserts or updates a virtual file available to both LSP sessions and [`Self::compile`].
    pub fn set_file(&mut self, path: &str, content: &str) {
        let norm = normalize_lexical_path(Path::new(path));
        self.virtual_files.insert(norm.clone(), content.to_string());
        self.lsp.set_virtual_file(&norm, content);
    }

    /// Removes a previously added virtual file from both LSP sessions and [`Self::compile`].
    pub fn remove_file(&mut self, path: &str) {
        let norm = normalize_lexical_path(Path::new(path));
        self.virtual_files.remove(&norm);
        self.lsp.remove_virtual_file(&norm);
    }

    /// Processes a single JSON-RPC 2.0 LSP message and returns a JSON array string of all outgoing
    /// LSP messages (responses, server requests, and `textDocument/publishDiagnostics` notifications).
    pub fn lsp_message(&mut self, msg_json: &str) -> String {
        match self.lsp.handle_json_rpc(msg_json) {
            Ok(messages) => format!("[{}]", messages.join(",")),
            Err(err) => {
                let id = serde_json::from_str::<Value>(msg_json)
                    .ok()
                    .and_then(|v| v.get("id").cloned())
                    .unwrap_or(Value::Null);
                let code = if err.starts_with("invalid JSON-RPC") {
                    -32700
                } else {
                    -32603
                };
                json!([{
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": code,
                        "message": err,
                    }
                }])
                .to_string()
            }
        }
    }

    /// Checks, elaborates, and emits `source` (identified by `uri`) into the requested `format`
    /// (`"sv"`, `"firrtl"`, `"dyno"`, `"rohd-stub"`, or `"ir"`), returning a JSON response string.
    pub fn compile(&mut self, uri: &str, source: &str, format: &str) -> String {
        let resp = self.compile_inner(uri, source, format);
        serde_json::to_string(&resp).unwrap_or_else(|err| {
            compile_error_json(format, "serialization_error", format!("JSON error: {err}"))
        })
    }

    fn compile_inner(&self, uri: &str, source: &str, format: &str) -> CompileResponse {
        if !matches!(format, "sv" | "firrtl" | "dyno" | "rohd-stub" | "ir") {
            let msg = format!(
                "unsupported output format `{format}` (expected `sv`, `firrtl`, `dyno`, `rohd-stub`, or `ir`)"
            );
            return single_error_response(format, "invalid_format", msg);
        }

        #[cfg(not(feature = "dyno"))]
        if format == "dyno" {
            return single_error_response(
                format,
                "unsupported_feature",
                "Dyno-IR output is not enabled in this build (rebuild `neo-wasm` with `--features dyno`)"
                    .to_string(),
            );
        }

        let path = neo_lsp::uri_to_path(uri)
            .map(|p| normalize_lexical_path(&p))
            .unwrap_or_else(|| PathBuf::from("/main.neo"));

        let mut provider = MemorySourceProvider::new();
        for (vpath, vcontent) in &self.virtual_files {
            provider.insert(vpath, vcontent.clone());
        }
        provider.insert(&path, source);

        let mut workspace = Workspace::new();
        let (_config, program) = match workspace.load_project(&path, &provider, None) {
            Ok(loaded) => loaded,
            Err(err) => {
                return single_error_response(format, "workspace_error", err.to_string());
            }
        };

        let checked = neo_check::check_program_with_options(
            &program,
            &CheckOptions {
                collect_ide_info: false,
                ..Default::default()
            },
        );

        let mut all_diags = checked.diagnostics.clone();
        if Diagnostic::has_errors(&all_diags) {
            return build_compile_response(format, false, String::new(), &all_diags, workspace.source_db());
        }

        let elab = neo_elab::elaborate(&program, &checked);
        all_diags.extend(elab.diagnostics);
        let Some(design) = elab.design else {
            return build_compile_response(format, false, String::new(), &all_diags, workspace.source_db());
        };
        if Diagnostic::has_errors(&all_diags) {
            return build_compile_response(format, false, String::new(), &all_diags, workspace.source_db());
        }

        match emit_artifact(&design, format) {
            Ok(output) => {
                build_compile_response(format, true, output, &all_diags, workspace.source_db())
            }
            Err(err) => {
                let mut resp = build_compile_response(
                    format,
                    false,
                    String::new(),
                    &all_diags,
                    workspace.source_db(),
                );
                resp.diagnostics.push(CompileDiagnostic {
                    severity: "error".to_string(),
                    code: "emit_error".to_string(),
                    message: err.clone(),
                    line: 1,
                    col: 1,
                    end_line: 1,
                    end_col: 1,
                });
                if !resp.formatted_diagnostics.is_empty() {
                    resp.formatted_diagnostics.push('\n');
                }
                resp.formatted_diagnostics
                    .push_str(&format!("error[emit_error]: {err}\n"));
                resp
            }
        }
    }
}

fn emit_artifact(design: &IrDesign, format: &str) -> Result<String, String> {
    match format {
        "sv" => Ok(emit_sv(design, &SvOptions::default())),
        "firrtl" => emit_firrtl(design, &FirrtlOptions::default()).map_err(|e| e.to_string()),
        #[cfg(feature = "dyno")]
        "dyno" => emit_dyno(design, &DynoOptions::default()).map_err(|e| e.to_string()),
        #[cfg(not(feature = "dyno"))]
        "dyno" => Err(
            "Dyno-IR output is not enabled in this build (rebuild `neo-wasm` with `--features dyno`)"
                .to_string(),
        ),
        "rohd-stub" => Ok(emit_rohd_stubs(design)),
        "ir" => design.to_json_pretty().map_err(|e| e.to_string()),
        other => Err(format!("unsupported output format `{other}`")),
    }
}

fn build_compile_response(
    format: &str,
    ok: bool,
    output: String,
    diags: &[Diagnostic],
    db: &SourceDb,
) -> CompileResponse {
    let diagnostics = diags
        .iter()
        .map(|d| {
            let (line, col, end_line, end_col) = if let Some(sf) = db.get(d.span.file) {
                let s = sf.line_col(d.span.start);
                let e = sf.line_col(d.span.end.max(d.span.start));
                (s.line + 1, s.col + 1, e.line + 1, e.col + 1)
            } else {
                (1, 1, 1, 1)
            };
            let mut message = d.message.clone();
            for note in &d.notes {
                message.push_str("\nnote: ");
                message.push_str(note);
            }
            CompileDiagnostic {
                severity: d.severity.label().to_string(),
                code: d.code.to_string(),
                message,
                line,
                col,
                end_line,
                end_col,
            }
        })
        .collect();

    let formatted_diagnostics = if diags.is_empty() {
        String::new()
    } else {
        DiagnosticFormatter::new(false).format_all(diags, db)
    };

    CompileResponse {
        ok,
        format: format.to_string(),
        output,
        diagnostics,
        formatted_diagnostics,
    }
}

fn single_error_response(format: &str, code: &str, message: String) -> CompileResponse {
    let formatted_diagnostics = format!("error[{code}]: {message}\n");
    CompileResponse {
        ok: false,
        format: format.to_string(),
        output: String::new(),
        diagnostics: vec![CompileDiagnostic {
            severity: "error".to_string(),
            code: code.to_string(),
            message,
            line: 1,
            col: 1,
            end_line: 1,
            end_col: 1,
        }],
        formatted_diagnostics,
    }
}

fn compile_error_json(format: &str, code: &str, message: String) -> String {
    serde_json::to_string(&single_error_response(format, code, message)).unwrap_or_else(|_| {
        r#"{"ok":false,"format":"","output":"","diagnostics":[],"formattedDiagnostics":"internal error"}"#
            .to_string()
    })
}

fn into_c_string(s: String) -> *mut c_char {
    let sanitized = if s.as_bytes().contains(&0) {
        s.replace('\0', "\\u0000")
    } else {
        s
    };
    CString::new(sanitized)
        .expect("sanitized string contains no interior NUL bytes")
        .into_raw()
}

unsafe fn read_c_str<'a>(ptr: *const c_char) -> Result<&'a str, &'static str> {
    if ptr.is_null() {
        return Err("null string pointer");
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| "invalid UTF-8 string")
}

fn extract_panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown internal panic".to_string()
    }
}

/// Allocates a new [`Playground`] instance on the heap and returns its opaque handle.
#[unsafe(no_mangle)]
pub extern "C" fn neo_playground_create() -> *mut Playground {
    match std::panic::catch_unwind(Playground::new) {
        Ok(pg) => Box::into_raw(Box::new(pg)),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Destroys a [`Playground`] handle previously created by [`neo_playground_create`].
#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn neo_playground_destroy(ptr: *mut Playground) {
    if !ptr.is_null() {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| unsafe {
            drop(Box::from_raw(ptr));
        }));
    }
}

/// Dispatches a JSON-RPC 2.0 LSP message to `ptr` and returns a newly allocated UTF-8 C string
/// containing a JSON array of outgoing LSP messages. Caller must free the returned pointer with
/// [`neo_playground_free_string`].
#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn neo_playground_lsp_message(
    ptr: *mut Playground,
    json_ptr: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        if ptr.is_null() {
            return json!([{
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32603, "message": "null playground handle" }
            }])
            .to_string();
        }
        let msg_json = match unsafe { read_c_str(json_ptr) } {
            Ok(s) => s,
            Err(err) => {
                return json!([{
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": err }
                }])
                .to_string();
            }
        };
        let pg = unsafe { &mut *ptr };
        pg.lsp_message(msg_json)
    }));

    let output = match result {
        Ok(s) => s,
        Err(payload) => {
            let msg = extract_panic_message(payload);
            json!([{
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32603, "message": format!("internal panic: {msg}") }
            }])
            .to_string()
        }
    };
    into_c_string(output)
}

/// Compiles `source_ptr` (at `uri_ptr`) to `format_ptr` (`sv`, `firrtl`, `dyno`, `rohd-stub`, `ir`) and
/// returns a newly allocated UTF-8 C string containing the JSON [`CompileResponse`]. Caller must
/// free the returned pointer with [`neo_playground_free_string`].
#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn neo_playground_compile(
    ptr: *mut Playground,
    uri_ptr: *const c_char,
    source_ptr: *const c_char,
    format_ptr: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        if ptr.is_null() {
            return compile_error_json("", "internal_error", "null playground handle".to_string());
        }
        let uri = match unsafe { read_c_str(uri_ptr) } {
            Ok(s) => s,
            Err(err) => {
                return compile_error_json("", "invalid_argument", format!("invalid uri: {err}"));
            }
        };
        let source = match unsafe { read_c_str(source_ptr) } {
            Ok(s) => s,
            Err(err) => {
                return compile_error_json(
                    "",
                    "invalid_argument",
                    format!("invalid source: {err}"),
                );
            }
        };
        let format = match unsafe { read_c_str(format_ptr) } {
            Ok(s) => s,
            Err(err) => {
                return compile_error_json(
                    "",
                    "invalid_argument",
                    format!("invalid format: {err}"),
                );
            }
        };
        let pg = unsafe { &mut *ptr };
        pg.compile(uri, source, format)
    }));

    let output = match result {
        Ok(s) => s,
        Err(payload) => {
            let msg = extract_panic_message(payload);
            compile_error_json("", "internal_panic", format!("internal panic: {msg}"))
        }
    };
    into_c_string(output)
}

/// Returns a newly allocated UTF-8 C string containing the canonical JSON hover documentation
/// catalog keyed by construct key. Caller must free with [`neo_playground_free_string`].
#[unsafe(no_mangle)]
pub extern "C" fn neo_playground_doc_catalog() -> *mut c_char {
    let output = std::panic::catch_unwind(neo_lsp::doc_catalog_json)
        .unwrap_or_else(|_| "{}".to_string());
    into_c_string(output)
}

/// Annotates a JSON `{ "source": ..., "preamble": ... }` snippet request with compiler semantic
/// and syntax hover spans, returning a newly allocated UTF-8 C string JSON array. Caller must
/// free with [`neo_playground_free_string`].
#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn neo_playground_annotate_hovers(req_json_ptr: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let Ok(req_json) = (unsafe { read_c_str(req_json_ptr) }) else {
            return "[]".to_string();
        };
        neo_lsp::annotate_snippet_hovers_request_json(req_json)
    }));
    let output = result.unwrap_or_else(|_| "[]".to_string());
    into_c_string(output)
}

/// Frees a C string previously returned by [`neo_playground_lsp_message`],
/// [`neo_playground_compile`], [`neo_playground_doc_catalog`], or
/// [`neo_playground_annotate_hovers`].
#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn neo_playground_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| unsafe {
            drop(CString::from_raw(ptr));
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALU_PIPELINE_SRC: &str =
        include_str!("../../../examples/advanced/alu_pipeline/alu_pipeline.neo");
    const PARAM_INVARIANTS_SRC: &str =
        include_str!("../../../examples/simple/parameter_invariants/parameter_invariants.neo");

    fn send_lsp(pg: &mut Playground, msg: Value) -> Vec<Value> {
        let raw = pg.lsp_message(&msg.to_string());
        serde_json::from_str::<Vec<Value>>(&raw)
            .unwrap_or_else(|e| panic!("expected JSON array from lsp_message, got `{raw}`: {e}"))
    }

    fn init_lsp(pg: &mut Playground) {
        let init_msgs = send_lsp(
            pg,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "processId": null,
                    "rootUri": "file:///",
                    "capabilities": {
                        "textDocument": {
                            "publishDiagnostics": { "relatedInformation": true },
                            "documentSymbol": { "hierarchicalDocumentSymbolSupport": true }
                        }
                    }
                }
            }),
        );
        assert_eq!(init_msgs.len(), 1);
        assert_eq!(init_msgs[0]["id"], 1);
        assert_eq!(init_msgs[0]["result"]["capabilities"]["hoverProvider"], true);

        let initialized_msgs = send_lsp(
            pg,
            json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }),
        );
        assert!(initialized_msgs.is_empty());
    }

    fn find_line_col(src: &str, needle: &str) -> (u32, u32) {
        let offset = src
            .find(needle)
            .unwrap_or_else(|| panic!("needle `{needle}` not found"));
        let prefix = &src[..offset];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
        let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
        let col = prefix[line_start..].encode_utf16().count() as u32;
        (line, col)
    }

    #[test]
    fn lsp_lifecycle_diagnostics_and_ide_features() {
        let mut pg = Playground::new();
        init_lsp(&mut pg);

        let uri = "file:///alu_pipeline.neo";
        let open_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": "neo",
                        "version": 1,
                        "text": ALU_PIPELINE_SRC
                    }
                }
            }),
        );
        let pub_diag = open_msgs
            .iter()
            .find(|m| m["method"] == "textDocument/publishDiagnostics")
            .expect("expected publishDiagnostics on didOpen");
        assert_eq!(pub_diag["params"]["uri"], uri);
        assert_eq!(
            pub_diag["params"]["diagnostics"].as_array().unwrap().len(),
            0,
            "valid alu_pipeline.neo should have 0 diagnostics"
        );

        // Hover over `PipelinedAlu` instantiation on `mod alu = PipelinedAlu(16, t);`
        let (line, col) = find_line_col(ALU_PIPELINE_SRC, "PipelinedAlu(16, t)");
        let hover_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "textDocument/hover",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": col + 2 }
                }
            }),
        );
        assert_eq!(hover_msgs.len(), 1);
        let hover_text = hover_msgs[0]["result"]["contents"]["value"]
            .as_str()
            .expect("expected markdown hover value");
        assert!(
            hover_text.contains("PipelinedAlu"),
            "unexpected hover text: {hover_text}"
        );

        // Definition from `PipelinedAlu(16, t)` jumps to `pub module PipelinedAlu`
        let def_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "textDocument/definition",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": col + 2 }
                }
            }),
        );
        assert_eq!(def_msgs.len(), 1);
        let (decl_line, _) = find_line_col(ALU_PIPELINE_SRC, "pub module PipelinedAlu");
        assert_eq!(def_msgs[0]["result"]["uri"], uri);
        assert_eq!(
            def_msgs[0]["result"]["range"]["start"]["line"],
            decl_line
        );

        // Completion after `alu.` inside Top
        let (alu_line, alu_col) = find_line_col(ALU_PIPELINE_SRC, "alu.req = req;");
        let comp_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "textDocument/completion",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": { "line": alu_line, "character": alu_col + 4 }
                }
            }),
        );
        assert_eq!(comp_msgs.len(), 1);
        let comp_labels: Vec<&str> = comp_msgs[0]["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect();
        assert!(
            comp_labels.contains(&"req") && comp_labels.contains(&"resp"),
            "expected alu port completions, got: {comp_labels:?}"
        );

        // Inlay hints (e.g. `mod alu` or untyped `logic`)
        let hint_src = concat!(
            "@top\n",
            "module Top(t: Timing) {\n",
            "  input a(t): Int(8);\n",
            "  input b(t): Int(8);\n",
            "  output sum(t): Int(8);\n",
            "} {\n",
            "  logic s = a + b;\n",
            "  assign sum = s;\n",
            "}\n",
        );
        let hint_uri = "file:///hints.neo";
        send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": hint_uri,
                        "languageId": "neo",
                        "version": 1,
                        "text": hint_src
                    }
                }
            }),
        );
        let hint_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "textDocument/inlayHint",
                "params": {
                    "textDocument": { "uri": hint_uri }
                }
            }),
        );
        assert_eq!(hint_msgs.len(), 1);
        let hints = hint_msgs[0]["result"].as_array().unwrap();
        assert!(
            !hints.is_empty(),
            "expected at least one inlay hint for inferred `logic s`"
        );

        // Document symbols on `alu_pipeline.neo`
        let sym_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "textDocument/documentSymbol",
                "params": {
                    "textDocument": { "uri": uri }
                }
            }),
        );
        assert_eq!(sym_msgs.len(), 1);
        let sym_names: Vec<&str> = sym_msgs[0]["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert!(sym_names.contains(&"AluOp"));
        assert!(sym_names.contains(&"AluReq"));
        assert!(sym_names.contains(&"PipelinedAlu"));
        assert!(sym_names.contains(&"Top"));

        // Broken Neo code publishes error diagnostics
        let broken_uri = "file:///broken.neo";
        let broken_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": broken_uri,
                        "languageId": "neo",
                        "version": 1,
                        "text": "@top\nmodule Broken(t: Timing) {\n  input a(t): Bits(8);\n  output b(t): Bits(4);\n} {\n  assign b = a;\n}\n"
                    }
                }
            }),
        );
        let broken_diag = broken_msgs
            .iter()
            .find(|m| m["method"] == "textDocument/publishDiagnostics")
            .expect("expected publishDiagnostics for broken code");
        let diags = broken_diag["params"]["diagnostics"].as_array().unwrap();
        assert!(
            !diags.is_empty(),
            "expected width mismatch diagnostic on broken.neo"
        );
    }

    #[test]
    fn compile_examples_to_all_four_formats() {
        let mut pg = Playground::new();

        for (uri, src) in [
            ("file:///alu_pipeline.neo", ALU_PIPELINE_SRC),
            ("file:///parameter_invariants.neo", PARAM_INVARIANTS_SRC),
        ] {
            let formats = [
                "sv",
                "firrtl",
                #[cfg(feature = "dyno")]
                "dyno",
                "rohd-stub",
                "ir",
            ];
            for format in formats {
                let raw = pg.compile(uri, src, format);
                let resp: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(
                    resp["ok"], true,
                    "compile({uri}, {format}) failed: {}",
                    resp["formattedDiagnostics"]
                );
                assert_eq!(resp["format"], format);
                let output = resp["output"].as_str().unwrap();
                assert!(!output.is_empty(), "empty output for {uri} ({format})");
                match format {
                    "sv" => assert!(output.contains("module Top")),
                    "firrtl" => assert!(output.contains("circuit Top")),
                    #[cfg(feature = "dyno")]
                    "dyno" => assert!(output.contains("MODULE_DEF %Top:module(\"Top\")")),
                    "rohd-stub" => assert!(output.contains("class Top")),
                    "ir" => {
                        let ir: Value = serde_json::from_str(output).unwrap();
                        assert!(ir["modules"].is_array());
                    }
                    _ => unreachable!(),
                }
            }

            #[cfg(not(feature = "dyno"))]
            {
                let raw = pg.compile(uri, src, "dyno");
                let resp: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(resp["ok"], false);
                assert_eq!(resp["format"], "dyno");
                assert_eq!(resp["diagnostics"][0]["code"], "unsupported_feature");
                assert!(
                    resp["formattedDiagnostics"]
                        .as_str()
                        .unwrap()
                        .contains("--features dyno")
                );
            }
        }
    }

    #[test]
    fn z3_parameter_invariant_violation_reported_in_lsp_and_compile() {
        let broken_inv = PARAM_INVARIANTS_SRC.replace("Inv(4, 4, 8, t)", "Inv(4, 4, 7, t)");
        assert_ne!(broken_inv, PARAM_INVARIANTS_SRC);

        let mut pg = Playground::new();
        init_lsp(&mut pg);

        let uri = "file:///parameter_invariants.neo";

        // 1. Check via LSP `didOpen` -> `publishDiagnostics`
        let open_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": "neo",
                        "version": 1,
                        "text": broken_inv
                    }
                }
            }),
        );
        let pub_diag = open_msgs
            .iter()
            .find(|m| m["method"] == "textDocument/publishDiagnostics")
            .expect("expected publishDiagnostics");
        let lsp_diags = pub_diag["params"]["diagnostics"].as_array().unwrap();
        assert!(
            lsp_diags.iter().any(|d| {
                d["code"] == "invariant_violation"
                    || d["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("invariant") || m.contains("total_width"))
            }),
            "expected Z3 invariant diagnostic in LSP, got: {lsp_diags:?}"
        );

        // 2. Check via `compile`
        let raw = pg.compile(uri, &broken_inv, "sv");
        let resp: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["output"], "");
        let compile_diags = resp["diagnostics"].as_array().unwrap();
        assert!(
            compile_diags.iter().any(|d| {
                d["code"] == "invariant_violation"
                    || d["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("invariant") || m.contains("total_width"))
            }),
            "expected Z3 invariant diagnostic in compile, got: {compile_diags:?}"
        );
        assert!(
            !resp["formattedDiagnostics"].as_str().unwrap().is_empty(),
            "expected non-empty formattedDiagnostics"
        );
    }

    #[test]
    fn c_abi_roundtrip_and_safety() {
        let handle = neo_playground_create();
        assert!(!handle.is_null());

        // 1. C-ABI compile
        let uri_c = CString::new("file:///parameter_invariants.neo").unwrap();
        let src_c = CString::new(PARAM_INVARIANTS_SRC).unwrap();
        let fmt_c = CString::new("sv").unwrap();

        let compile_ptr =
            neo_playground_compile(handle, uri_c.as_ptr(), src_c.as_ptr(), fmt_c.as_ptr());
        assert!(!compile_ptr.is_null());
        let compile_str = unsafe { CStr::from_ptr(compile_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        neo_playground_free_string(compile_ptr);

        let compile_val: Value = serde_json::from_str(&compile_str).unwrap();
        assert_eq!(compile_val["ok"], true);
        assert!(compile_val["output"].as_str().unwrap().contains("module Top"));

        // 2. C-ABI LSP initialize
        let init_c = CString::new(
            json!({
                "jsonrpc": "2.0",
                "id": 42,
                "method": "initialize",
                "params": { "capabilities": {} }
            })
            .to_string(),
        )
        .unwrap();
        let lsp_ptr = neo_playground_lsp_message(handle, init_c.as_ptr());
        assert!(!lsp_ptr.is_null());
        let lsp_str = unsafe { CStr::from_ptr(lsp_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        neo_playground_free_string(lsp_ptr);

        let lsp_msgs: Vec<Value> = serde_json::from_str(&lsp_str).unwrap();
        assert_eq!(lsp_msgs.len(), 1);
        assert_eq!(lsp_msgs[0]["id"], 42);

        // 3. Null pointer safety
        let null_lsp = neo_playground_lsp_message(std::ptr::null_mut(), init_c.as_ptr());
        let null_lsp_str = unsafe { CStr::from_ptr(null_lsp) }.to_str().unwrap();
        assert!(null_lsp_str.contains("null playground handle"));
        neo_playground_free_string(null_lsp);

        let null_compile = neo_playground_compile(
            std::ptr::null_mut(),
            uri_c.as_ptr(),
            src_c.as_ptr(),
            fmt_c.as_ptr(),
        );
        let null_compile_str = unsafe { CStr::from_ptr(null_compile) }.to_str().unwrap();
        let null_compile_val: Value = serde_json::from_str(null_compile_str).unwrap();
        assert_eq!(null_compile_val["ok"], false);
        neo_playground_free_string(null_compile);

        neo_playground_free_string(std::ptr::null_mut());
        neo_playground_destroy(handle);
        neo_playground_destroy(std::ptr::null_mut());
    }

    #[test]
    fn virtual_files_work_across_lsp_and_compile() {
        let mut pg = Playground::new();
        init_lsp(&mut pg);

        pg.set_file(
            "/helper.neo",
            "pub module Pass(w: UInt, t: Timing) {\n  input x(t): Bits(w);\n  output y(t): Bits(w);\n} {\n  assign y = x;\n}\n",
        );

        let main_src = concat!(
            "import helper::{Pass};\n",
            "@top\n",
            "module Top(t: Timing) {\n",
            "  input a(t): Bits(8);\n",
            "  output b(t): Bits(8);\n",
            "} {\n",
            "  mod p = Pass(8, t);\n",
            "  assign { p.x = a; b = p.y; }\n",
            "}\n",
        );

        // Compile resolves virtual `/helper.neo`
        let compiled: Value =
            serde_json::from_str(&pg.compile("file:///main.neo", main_src, "sv")).unwrap();
        assert_eq!(compiled["ok"], true, "{}", compiled["formattedDiagnostics"]);
        assert!(compiled["output"].as_str().unwrap().contains("module Top"));

        // LSP resolves virtual `/helper.neo` and jumps to definition across virtual files
        let open_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": "file:///main.neo",
                        "languageId": "neo",
                        "version": 1,
                        "text": main_src
                    }
                }
            }),
        );
        let pub_diag = open_msgs
            .iter()
            .find(|m| m["method"] == "textDocument/publishDiagnostics")
            .unwrap();
        assert_eq!(pub_diag["params"]["diagnostics"].as_array().unwrap().len(), 0);

        let (line, col) = find_line_col(main_src, "Pass(8, t)");
        let def_msgs = send_lsp(
            &mut pg,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "textDocument/definition",
                "params": {
                    "textDocument": { "uri": "file:///main.neo" },
                    "position": { "line": line, "character": col + 1 }
                }
            }),
        );
        assert_eq!(def_msgs[0]["result"]["uri"], "file:///helper.neo");

        // Removing `/helper.neo` causes compile to fail with import error
        pg.remove_file("/helper.neo");
        let after_remove: Value =
            serde_json::from_str(&pg.compile("file:///main.neo", main_src, "sv")).unwrap();
        assert_eq!(after_remove["ok"], false);
    }

    #[test]
    fn sample_parameter_values_appear_in_lsp_and_formatted_compile_diagnostics() {
        let mut pg = Playground::new();
        init_lsp(&mut pg);

        let src = concat!(
            "module Last(T: LogicType, len: UInt, t: Timing) {\n",
            "  input data(t): Array(T, len);\n",
            "  output last(t): T;\n",
            "} {\n",
            "  assign last = data[len - 1];\n",
            "}\n",
        );
        let uri = "file:///last.neo";

        let open_msgs = send_lsp(
            &mut pg,
            json!({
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
            }),
        );
        let pub_diag = open_msgs
            .iter()
            .find(|m| m["method"] == "textDocument/publishDiagnostics")
            .expect("expected publishDiagnostics");
        let lsp_diags = pub_diag["params"]["diagnostics"].as_array().unwrap();
        assert!(
            lsp_diags.iter().any(|d| {
                d["code"] == "uint_underflow"
                    && d["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("note: for example, when `len = 0`"))
            }),
            "expected sample parameter note in LSP diagnostic, got: {lsp_diags:?}"
        );

        let compiled: Value = serde_json::from_str(&pg.compile(uri, src, "sv")).unwrap();
        assert_eq!(compiled["ok"], false);
        assert!(
            compiled["formattedDiagnostics"]
                .as_str()
                .unwrap()
                .contains("= note: for example, when `len = 0`"),
            "expected sample parameter note in formattedDiagnostics, got:\n{}",
            compiled["formattedDiagnostics"]
        );
    }

    #[test]
    fn c_abi_doc_catalog_and_annotate_hovers_roundtrip() {
        let cat_ptr = neo_playground_doc_catalog();
        assert!(!cat_ptr.is_null());
        let cat_json = unsafe { CStr::from_ptr(cat_ptr) }.to_str().unwrap().to_string();
        neo_playground_free_string(cat_ptr);
        let cat: Value = serde_json::from_str(&cat_json).expect("valid catalog JSON");
        assert!(cat.get("module").is_some());
        assert!(cat.get("Reg").is_some());

        let req = CString::new(
            json!({
                "source": "module M(t: Timing) { input x(t): Bits(4); output y(t + 1): Bits(4); } { assign y = Reg(x); }"
            })
            .to_string(),
        )
        .unwrap();
        let spans_ptr = neo_playground_annotate_hovers(req.as_ptr());
        assert!(!spans_ptr.is_null());
        let spans_json = unsafe { CStr::from_ptr(spans_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        neo_playground_free_string(spans_ptr);
        let spans: Vec<Value> = serde_json::from_str(&spans_json).expect("valid spans JSON");
        assert!(
            spans.iter().any(|s| s["docKey"] == "module"),
            "missing module docKey: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s["symbol"]["signature"].as_str().is_some_and(|sig| sig.contains("module M"))),
            "missing M symbol hover: {spans:?}"
        );
    }
}
