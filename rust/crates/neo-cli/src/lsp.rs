use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use neo_check::{CheckedProgram, SymbolKind, check_program};
use neo_diag::{Diagnostic, FileId, SourceFile, Span};
use neo_workspace::{
    MANIFEST_FILE_NAME, OverlaySourceProvider, PhysicalSourceProvider, SourceProvider, Workspace,
    normalize_lexical_path,
};
use serde_json::{Value, json};

const SERVER_NAME: &str = "neo";
const SERVER_VERSION: &str = "0.1.0";

/// Runs the synchronous JSON-RPC 2.0 Neo LSP server over `reader` and `writer`.
pub fn run_lsp_io<R: BufRead, W: Write>(mut reader: R, writer: W) -> io::Result<()> {
    let mut server = LspServer::new(writer);
    while !server.should_exit {
        let Some(body) = read_lsp_message(&mut reader)? else {
            break;
        };
        let msg: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                server.send_error(Value::Null, -32700, format!("parse error: {err}"))?;
                continue;
            }
        };
        server.handle_message(msg)?;
    }
    Ok(())
}

/// Reads a single `Content-Length`-framed JSON-RPC payload. Returns `Ok(None)` on clean EOF.
fn read_lsp_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let len = value.trim().parse::<usize>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length header: {err}"),
                )
            })?;
            content_length = Some(len);
        }
    }

    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

fn write_lsp_message<W: Write>(writer: &mut W, payload: &Value) -> io::Result<()> {
    let body = serde_json::to_string(payload).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

/// Converts a `file://` URI into a local [`PathBuf`], percent-decoding UTF-8/Unix bytes.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = if uri.len() >= 7 && uri[..7].eq_ignore_ascii_case("file://") {
        &uri[7..]
    } else {
        return None;
    };

    // Strip optional query/fragment per RFC 8089.
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);

    // Handle `file://localhost/path` -> `/path`.
    let path_part = if let Some(after_host) = path_part.strip_prefix("localhost/") {
        // Keep the leading slash.
        &path_part[path_part.len() - after_host.len() - 1..]
    } else {
        path_part
    };

    let decoded = percent_decode(path_part);

    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let s = String::from_utf8(decoded).ok()?;
        Some(PathBuf::from(s))
    }
}

/// Converts a filesystem [`Path`] into a percent-encoded `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_lexical_path(&cwd.join(path))
    } else {
        normalize_lexical_path(path)
    };

    #[cfg(unix)]
    let bytes: &[u8] = {
        use std::os::unix::ffi::OsStrExt;
        abs.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let owned = abs.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let bytes: &[u8] = owned.as_bytes();

    let mut out = String::from("file://");
    if !bytes.starts_with(b"/") {
        out.push('/');
    }
    for &b in bytes {
        if is_uri_path_unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0f));
        }
    }
    out
}

fn is_uri_path_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

struct CachedFileCheck {
    file_id: FileId,
    checked: CheckedProgram,
}

struct LspServer<W: Write> {
    writer: W,
    provider: OverlaySourceProvider<PhysicalSourceProvider>,
    workspace: Workspace,
    open_docs: HashMap<PathBuf, String>,
    cached_checks: HashMap<PathBuf, CachedFileCheck>,
    supports_related_info: bool,
    shutdown_requested: bool,
    should_exit: bool,
}

impl<W: Write> LspServer<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            provider: OverlaySourceProvider::new(PhysicalSourceProvider::new()),
            workspace: Workspace::new(),
            open_docs: HashMap::new(),
            cached_checks: HashMap::new(),
            supports_related_info: false,
            shutdown_requested: false,
            should_exit: false,
        }
    }

    fn canonical_key(&self, path: &Path) -> PathBuf {
        self.provider
            .canonicalize(path)
            .unwrap_or_else(|| normalize_lexical_path(path))
    }

    fn uri_for_path(&self, path: &Path) -> String {
        if let Some(uri) = self.open_docs.get(path) {
            return uri.clone();
        }
        let key = self.canonical_key(path);
        if let Some(uri) = self.open_docs.get(&key) {
            return uri.clone();
        }
        path_to_uri(path)
    }

    fn send_response(&mut self, id: Value, result: Value) -> io::Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        write_lsp_message(&mut self.writer, &msg)
    }

    fn send_error(&mut self, id: Value, code: i64, message: impl Into<String>) -> io::Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            },
        });
        write_lsp_message(&mut self.writer, &msg)
    }

    fn send_notification(&mut self, method: &str, params: Value) -> io::Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.writer, &msg)
    }

    fn handle_message(&mut self, msg: Value) -> io::Result<()> {
        let method = match msg.get("method").and_then(Value::as_str) {
            Some(m) => m.to_string(),
            None => return Ok(()),
        };
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        if method == "exit" {
            self.should_exit = true;
            return Ok(());
        }

        if self.shutdown_requested {
            if let Some(req_id) = id {
                self.send_error(req_id, -32600, "server is shutting down")?;
            }
            return Ok(());
        }

        match method.as_str() {
            "initialize" => {
                self.supports_related_info = params
                    .pointer("/capabilities/textDocument/publishDiagnostics/relatedInformation")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(req_id) = id {
                    self.send_response(
                        req_id,
                        json!({
                            "capabilities": {
                                "textDocumentSync": 1,
                                "definitionProvider": true,
                                "documentSymbolProvider": true,
                            },
                            "serverInfo": {
                                "name": SERVER_NAME,
                                "version": SERVER_VERSION,
                            },
                        }),
                    )?;
                }
            }
            "initialized" => {}
            "shutdown" => {
                self.shutdown_requested = true;
                if let Some(req_id) = id {
                    self.send_response(req_id, Value::Null)?;
                }
            }
            "textDocument/didOpen" => {
                self.handle_did_open(&params)?;
            }
            "textDocument/didChange" => {
                self.handle_did_change(&params)?;
            }
            "textDocument/didClose" => {
                self.handle_did_close(&params)?;
            }
            "textDocument/didSave" => {
                self.handle_did_save(&params)?;
            }
            "workspace/didChangeWatchedFiles" => {
                self.handle_did_change_watched_files(&params)?;
            }
            "textDocument/documentSymbol" => {
                if let Some(req_id) = id {
                    let result = self.handle_document_symbol(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/definition" => {
                if let Some(req_id) = id {
                    let result = self.handle_definition(&params);
                    self.send_response(req_id, result)?;
                }
            }
            _ => {
                if let Some(req_id) = id {
                    self.send_error(req_id, -32601, format!("method not found: {method}"))?;
                }
            }
        }

        Ok(())
    }

    fn handle_did_open(&mut self, params: &Value) -> io::Result<()> {
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(text) = params
            .pointer("/textDocument/text")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(path) = uri_to_path(&uri) else {
            return Ok(());
        };

        self.provider.set_overlay(&path, text);
        let key = self.canonical_key(&path);
        self.open_docs.insert(key.clone(), uri);

        let targets = self.collect_affected_open_docs(&key, true);
        self.workspace.invalidate(&key);
        self.recheck_targets(&targets)
    }

    fn handle_did_change(&mut self, params: &Value) -> io::Result<()> {
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(changes) = params.get("contentChanges").and_then(Value::as_array) else {
            return Ok(());
        };
        let Some(text) = changes
            .last()
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(path) = uri_to_path(&uri) else {
            return Ok(());
        };

        self.provider.set_overlay(&path, text);
        let key = self.canonical_key(&path);
        self.open_docs.entry(key.clone()).or_insert(uri);

        let targets = self.collect_affected_open_docs(&key, true);
        self.workspace.invalidate(&key);
        self.recheck_targets(&targets)
    }

    fn handle_did_close(&mut self, params: &Value) -> io::Result<()> {
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(path) = uri_to_path(&uri) else {
            return Ok(());
        };

        let key = self.canonical_key(&path);
        let affected = self.workspace.affected_files(&key);

        self.provider.remove_overlay(&path);
        self.open_docs.remove(&key);
        self.cached_checks.remove(&key);
        self.workspace.invalidate(&key);

        // Clear diagnostics for the closed document.
        self.publish_diagnostics_raw(&uri, Vec::new())?;

        // Re-check any remaining open dependents now that the overlay was removed.
        let targets: Vec<PathBuf> = affected
            .into_iter()
            .filter(|p| p != &key && self.open_docs.contains_key(p))
            .collect();
        self.recheck_targets(&targets)
    }

    fn handle_did_save(&mut self, params: &Value) -> io::Result<()> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(path) = uri_to_path(uri) else {
            return Ok(());
        };

        if path.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME)) {
            return self.recheck_all_open_docs();
        }

        if let Some(text) = params.get("text").and_then(Value::as_str) {
            let key = self.canonical_key(&path);
            if self.open_docs.contains_key(&key) {
                self.provider.set_overlay(&path, text);
            }
        }

        let key = self.canonical_key(&path);
        let targets = self.collect_affected_open_docs(&key, self.open_docs.contains_key(&key));
        self.workspace.invalidate(&key);
        self.recheck_targets(&targets)
    }

    fn handle_did_change_watched_files(&mut self, params: &Value) -> io::Result<()> {
        let Some(changes) = params.get("changes").and_then(Value::as_array) else {
            return Ok(());
        };

        let mut manifest_changed = false;
        let mut changed_keys: Vec<PathBuf> = Vec::new();

        for change in changes {
            let Some(uri) = change.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            if path.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME)) {
                manifest_changed = true;
            } else {
                changed_keys.push(self.canonical_key(&path));
            }
        }

        if manifest_changed {
            return self.recheck_all_open_docs();
        }

        let mut targets: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();

        for key in changed_keys {
            for p in self.collect_affected_open_docs(&key, self.open_docs.contains_key(&key)) {
                if seen.insert(p.clone()) {
                    targets.push(p);
                }
            }
            self.workspace.invalidate(&key);
        }

        self.recheck_targets(&targets)
    }

    fn collect_affected_open_docs(&self, key: &Path, include_self: bool) -> Vec<PathBuf> {
        let mut targets = Vec::new();
        let mut seen = HashSet::new();

        if include_self && self.open_docs.contains_key(key) && seen.insert(key.to_path_buf()) {
            targets.push(key.to_path_buf());
        }

        for affected in self.workspace.affected_files(key) {
            if self.open_docs.contains_key(&affected) && seen.insert(affected.clone()) {
                targets.push(affected);
            }
        }

        targets
    }

    fn recheck_all_open_docs(&mut self) -> io::Result<()> {
        let mut targets: Vec<PathBuf> = self.open_docs.keys().cloned().collect();
        targets.sort();
        for p in &targets {
            self.workspace.invalidate(p);
        }
        self.recheck_targets(&targets)
    }

    fn recheck_targets(&mut self, targets: &[PathBuf]) -> io::Result<()> {
        for path in targets {
            self.check_and_publish(path)?;
        }
        Ok(())
    }

    fn ensure_checked(&mut self, path: &Path) -> Option<PathBuf> {
        let key = self.canonical_key(path);
        if self.cached_checks.contains_key(&key) {
            return Some(key);
        }
        let (_config, program) = self.workspace.load_project(&key, &self.provider, None).ok()?;
        let checked = check_program(&program);
        self.cached_checks.insert(
            key.clone(),
            CachedFileCheck {
                file_id: program.entry_file,
                checked,
            },
        );
        Some(key)
    }

    fn check_and_publish(&mut self, path: &Path) -> io::Result<()> {
        let uri = self.uri_for_path(path);
        match self.workspace.load_project(path, &self.provider, None) {
            Ok((_config, program)) => {
                let entry_file = program.entry_file;
                let checked = check_program(&program);
                let lsp_diags = self.convert_diagnostics(&checked.diagnostics, entry_file);
                self.cached_checks.insert(
                    path.to_path_buf(),
                    CachedFileCheck {
                        file_id: entry_file,
                        checked,
                    },
                );
                self.publish_diagnostics_raw(&uri, lsp_diags)
            }
            Err(err) => {
                self.cached_checks.remove(path);
                let diag = json!({
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 0 },
                    },
                    "severity": 1,
                    "code": "workspace_error",
                    "source": "neo",
                    "message": err.to_string(),
                });
                self.publish_diagnostics_raw(&uri, vec![diag])
            }
        }
    }

    fn publish_diagnostics_raw(&mut self, uri: &str, diagnostics: Vec<Value>) -> io::Result<()> {
        self.send_notification(
            "textDocument/publishDiagnostics",
            json!({
                "uri": uri,
                "diagnostics": diagnostics,
            }),
        )
    }

    fn convert_diagnostics(&self, diagnostics: &[Diagnostic], target_file: FileId) -> Vec<Value> {
        let db = self.workspace.source_db();
        let Some(file) = db.get(target_file) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for diag in diagnostics {
            if diag.span.file != target_file {
                continue;
            }
            let mut obj = serde_json::Map::new();
            obj.insert("range".to_string(), span_to_lsp_range(file, diag.span));
            obj.insert("severity".to_string(), json!(diag.severity.lsp_code()));
            obj.insert("code".to_string(), json!(diag.code));
            obj.insert("source".to_string(), json!("neo"));
            obj.insert("message".to_string(), json!(diag.message));

            if self.supports_related_info && !diag.related.is_empty() {
                let mut related = Vec::new();
                for rel in &diag.related {
                    if let Some(rel_file) = db.get(rel.span.file) {
                        let rel_uri = rel_file
                            .path
                            .as_deref()
                            .map(|p| self.uri_for_path(p))
                            .unwrap_or_else(|| path_to_uri(Path::new(&rel_file.name)));
                        related.push(json!({
                            "location": {
                                "uri": rel_uri,
                                "range": span_to_lsp_range(rel_file, rel.span),
                            },
                            "message": rel.message,
                        }));
                    }
                }
                if !related.is_empty() {
                    obj.insert("relatedInformation".to_string(), Value::Array(related));
                }
            }

            out.push(Value::Object(obj));
        }
        out
    }

    fn handle_document_symbol(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(path) = uri_to_path(uri) else {
            return Value::Array(Vec::new());
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Array(Vec::new());
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Array(Vec::new());
        };
        let Some(table) = cached.checked.file_symbols.get(&cached.file_id) else {
            return Value::Array(Vec::new());
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Value::Array(Vec::new());
        };

        let mut symbols = Vec::new();
        for name in &table.order {
            let Some(info) = table.declarations.get(name) else {
                continue;
            };
            let full_span = if info.span.file == info.name_span.file {
                info.span.merge(info.name_span)
            } else {
                info.span
            };
            symbols.push(json!({
                "name": info.name,
                "kind": lsp_symbol_kind(info.kind),
                "range": span_to_lsp_range(file, full_span),
                "selectionRange": span_to_lsp_range(file, info.name_span),
            }));
        }
        Value::Array(symbols)
    }

    fn handle_definition(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let Some(line) = params
            .pointer("/position/line")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
        else {
            return Value::Null;
        };
        let Some(character) = params
            .pointer("/position/character")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
        else {
            return Value::Null;
        };
        let Some(path) = uri_to_path(uri) else {
            return Value::Null;
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Null;
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Null;
        };
        let db = self.workspace.source_db();
        let Some(file) = db.get(cached.file_id) else {
            return Value::Null;
        };

        let offset = file.offset_from_utf16(line, character);

        // Prefer strict interior match (`start <= offset < end`) and narrowest span,
        // while also matching the inclusive right boundary (`offset == end`).
        let best_ref = cached
            .checked
            .references
            .iter()
            .filter(|r| {
                r.use_span.file == cached.file_id
                    && r.use_span.start <= offset
                    && offset <= r.use_span.end
            })
            .min_by_key(|r| {
                let boundary_penalty = usize::from(offset == r.use_span.end);
                (boundary_penalty, r.use_span.len())
            })
            .copied();

        let Some(sym_ref) = best_ref else {
            return Value::Null;
        };
        let Some(def_file) = db.get(sym_ref.def_span.file) else {
            return Value::Null;
        };

        let def_uri = def_file
            .path
            .as_deref()
            .map(|p| self.uri_for_path(p))
            .unwrap_or_else(|| path_to_uri(Path::new(&def_file.name)));

        json!({
            "uri": def_uri,
            "range": span_to_lsp_range(def_file, sym_ref.def_span),
        })
    }
}

fn span_to_lsp_range(file: &SourceFile, span: Span) -> Value {
    let start = file.line_col(span.start);
    let end = file.line_col(span.end.max(span.start));
    json!({
        "start": {
            "line": start.line,
            "character": start.utf16_col,
        },
        "end": {
            "line": end.line,
            "character": end.utf16_col,
        },
    })
}

/// Maps Neo symbol kinds to LSP 3.17 `SymbolKind` integer values.
const fn lsp_symbol_kind(kind: SymbolKind) -> u32 {
    match kind {
        SymbolKind::Module => 2,       // SymbolKind.Module
        SymbolKind::Enum => 10,        // SymbolKind.Enum
        SymbolKind::Interface => 11,   // SymbolKind.Interface
        SymbolKind::Struct => 23,      // SymbolKind.Struct
        SymbolKind::Union => 23,       // SymbolKind.Struct (closest LSP kind for tagged union)
        SymbolKind::ImportAlias => 13, // SymbolKind.Variable
    }
}
