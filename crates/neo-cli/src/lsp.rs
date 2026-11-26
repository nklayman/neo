use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use neo_check::{
    CheckedProgram, CompletionItemInfo, CompletionKind, DotTargetInfo, SymbolKind, check_program,
};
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

struct LastGoodDotCache {
    file_id: FileId,
    text: String,
    dot_targets: Vec<DotTargetInfo>,
}

struct LspServer<W: Write> {
    writer: W,
    provider: OverlaySourceProvider<PhysicalSourceProvider>,
    workspace: Workspace,
    open_docs: HashMap<PathBuf, String>,
    cached_checks: HashMap<PathBuf, CachedFileCheck>,
    last_good_dots: HashMap<PathBuf, LastGoodDotCache>,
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
            last_good_dots: HashMap::new(),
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
                                "hoverProvider": true,
                                "referencesProvider": true,
                                "completionProvider": {
                                    "triggerCharacters": [".", ":"],
                                },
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
            "textDocument/hover" => {
                if let Some(req_id) = id {
                    let result = self.handle_hover(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/references" => {
                if let Some(req_id) = id {
                    let result = self.handle_references(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/completion" => {
                if let Some(req_id) = id {
                    let result = self.handle_completion(&params);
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

        self.reload_and_recheck_file(&key)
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
        self.last_good_dots.remove(&key);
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
        self.reload_and_recheck_file(&key)
    }

    fn handle_did_change_watched_files(&mut self, params: &Value) -> io::Result<()> {
        let Some(changes) = params.get("changes").and_then(Value::as_array) else {
            return Ok(());
        };

        let mut manifest_changed = false;
        let mut changed_keys: Vec<PathBuf> = Vec::new();
        let mut seen_changed: HashSet<PathBuf> = HashSet::new();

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
                let key = self.canonical_key(&path);
                if seen_changed.insert(key.clone()) {
                    changed_keys.push(key);
                }
            }
        }

        if manifest_changed {
            return self.recheck_all_open_docs();
        }

        let mut dep_targets: Vec<PathBuf> = Vec::new();
        let mut dep_seen: HashSet<PathBuf> = HashSet::new();
        let mut already_checked: HashSet<PathBuf> = HashSet::new();

        for key in changed_keys {
            let old_iface_hash = self.workspace.cached_interface_hash(&key);
            let dependents = self.collect_reverse_dependent_open_docs(&key);
            self.workspace.invalidate(&key);

            if self.open_docs.contains_key(&key) {
                self.check_and_publish(&key)?;
                already_checked.insert(key.clone());
            } else {
                let _ = self.workspace.load_project(&key, &self.provider, None);
            }

            let new_iface_hash = self.workspace.cached_interface_hash(&key);
            if old_iface_hash.is_some() && old_iface_hash == new_iface_hash {
                continue;
            }

            for dep in dependents {
                if !already_checked.contains(&dep) && dep_seen.insert(dep.clone()) {
                    dep_targets.push(dep);
                }
            }
        }

        dep_targets.retain(|p| !already_checked.contains(p));
        self.recheck_targets(&dep_targets)
    }

    /// Invalidates and re-checks `key`, skipping reverse-dependent open documents when
    /// `key`'s `interface_hash` is unchanged (Tier-2 interface-fingerprinted caching).
    fn reload_and_recheck_file(&mut self, key: &Path) -> io::Result<()> {
        let old_iface_hash = self.workspace.cached_interface_hash(key);
        let dependents = self.collect_reverse_dependent_open_docs(key);
        self.workspace.invalidate(key);

        if self.open_docs.contains_key(key) {
            self.check_and_publish(key)?;
        } else {
            let _ = self.workspace.load_project(key, &self.provider, None);
        }

        let new_iface_hash = self.workspace.cached_interface_hash(key);
        if old_iface_hash.is_some() && old_iface_hash == new_iface_hash {
            return Ok(());
        }

        self.recheck_targets(&dependents)
    }

    fn collect_reverse_dependent_open_docs(&self, key: &Path) -> Vec<PathBuf> {
        let mut targets = Vec::new();
        let mut seen = HashSet::new();

        for affected in self.workspace.affected_files(key) {
            if affected != key
                && self.open_docs.contains_key(&affected)
                && seen.insert(affected.clone())
            {
                targets.push(affected);
            }
        }

        targets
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

    fn record_last_good_dots(&mut self, key: &Path, entry_file: FileId, checked: &CheckedProgram) {
        if checked.dot_targets.is_empty() {
            return;
        }
        let has_entry_errors = checked
            .diagnostics
            .iter()
            .any(|d| d.severity.is_error() && d.span.file == entry_file);
        if has_entry_errors && self.last_good_dots.contains_key(key) {
            return;
        }
        if let Some(file) = self.workspace.source_db().get(entry_file) {
            self.last_good_dots.insert(
                key.to_path_buf(),
                LastGoodDotCache {
                    file_id: entry_file,
                    text: file.text.clone(),
                    dot_targets: checked.dot_targets.clone(),
                },
            );
        }
    }

    fn ensure_checked(&mut self, path: &Path) -> Option<PathBuf> {
        let key = self.canonical_key(path);
        if self.cached_checks.contains_key(&key) {
            return Some(key);
        }
        let (_config, program) = self.workspace.load_project(&key, &self.provider, None).ok()?;
        let entry_file = program.entry_file;
        let checked = check_program(&program);
        self.record_last_good_dots(&key, entry_file, &checked);
        self.cached_checks.insert(
            key.clone(),
            CachedFileCheck {
                file_id: entry_file,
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
                self.record_last_good_dots(path, entry_file, &checked);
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

    fn handle_hover(&mut self, params: &Value) -> Value {
        let Some((path, line, character)) = extract_text_doc_position(params) else {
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
        let best = cached
            .checked
            .hovers
            .iter()
            .filter(|h| {
                h.span.file == cached.file_id && h.span.start <= offset && offset <= h.span.end
            })
            .min_by_key(|h| {
                let boundary_penalty = usize::from(offset == h.span.end);
                (boundary_penalty, h.span.len())
            });

        let Some(hover) = best else {
            return Value::Null;
        };

        let markdown = if hover.detail.is_empty() {
            format!("```neo\n{}\n```", hover.title)
        } else {
            format!("```neo\n{}\n```\n\n{}", hover.title, hover.detail)
        };

        json!({
            "contents": {
                "kind": "markdown",
                "value": markdown,
            },
            "range": span_to_lsp_range(file, hover.span),
        })
    }

    fn handle_references(&mut self, params: &Value) -> Value {
        let Some((path, line, character)) = extract_text_doc_position(params) else {
            return Value::Array(Vec::new());
        };
        let include_declaration = params
            .pointer("/context/includeDeclaration")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Array(Vec::new());
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Array(Vec::new());
        };
        let db = self.workspace.source_db();
        let Some(file) = db.get(cached.file_id) else {
            return Value::Array(Vec::new());
        };

        let offset = file.offset_from_utf16(line, character);
        let file_id = cached.file_id;

        // 1. Cursor on a usage (`use_span` -> `def_span`).
        let mut target_def_span = cached
            .checked
            .references
            .iter()
            .filter(|r| {
                r.use_span.file == file_id && r.use_span.start <= offset && offset <= r.use_span.end
            })
            .min_by_key(|r| (usize::from(offset == r.use_span.end), r.use_span.len()))
            .map(|r| r.def_span);

        // 2. Cursor on a top-level declaration name in `file_symbols`.
        if target_def_span.is_none()
            && let Some(table) = cached.checked.file_symbols.get(&file_id)
        {
            target_def_span = table
                .declarations
                .values()
                .filter(|info| {
                    info.name_span.file == file_id
                        && info.name_span.start <= offset
                        && offset <= info.name_span.end
                })
                .min_by_key(|info| {
                    (
                        usize::from(offset == info.name_span.end),
                        info.name_span.len(),
                    )
                })
                .map(|info| info.name_span);
        }

        // 3. Cursor on any declaration referenced anywhere across cached programs (ports, logics, fields, etc.).
        if target_def_span.is_none() {
            target_def_span = self
                .cached_checks
                .values()
                .flat_map(|entry| entry.checked.references.iter())
                .filter(|r| {
                    r.def_span.file == file_id
                        && r.def_span.start <= offset
                        && offset <= r.def_span.end
                })
                .min_by_key(|r| (usize::from(offset == r.def_span.end), r.def_span.len()))
                .map(|r| r.def_span);
        }

        let Some(def_span) = target_def_span else {
            return Value::Array(Vec::new());
        };

        let mut seen: HashSet<(FileId, usize, usize)> = HashSet::new();
        let mut spans: Vec<Span> = Vec::new();

        for entry in self.cached_checks.values() {
            for sym_ref in &entry.checked.references {
                if sym_ref.def_span == def_span
                    && seen.insert((
                        sym_ref.use_span.file,
                        sym_ref.use_span.start,
                        sym_ref.use_span.end,
                    ))
                {
                    spans.push(sym_ref.use_span);
                }
            }
        }

        if include_declaration && seen.insert((def_span.file, def_span.start, def_span.end)) {
            spans.push(def_span);
        }

        spans.sort_by_key(|s| (s.file, s.start, s.end));

        let mut locations = Vec::with_capacity(spans.len());
        for span in spans {
            if let Some(target_file) = db.get(span.file) {
                let target_uri = target_file
                    .path
                    .as_deref()
                    .map(|p| self.uri_for_path(p))
                    .unwrap_or_else(|| path_to_uri(Path::new(&target_file.name)));
                locations.push(json!({
                    "uri": target_uri,
                    "range": span_to_lsp_range(target_file, span),
                }));
            }
        }

        Value::Array(locations)
    }

    fn handle_completion(&mut self, params: &Value) -> Value {
        let Some((path, line, character)) = extract_text_doc_position(params) else {
            return Value::Array(Vec::new());
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Array(Vec::new());
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Array(Vec::new());
        };
        let db = self.workspace.source_db();
        let Some(file) = db.get(cached.file_id) else {
            return Value::Array(Vec::new());
        };

        let offset = file.offset_from_utf16(line, character).min(file.text.len());
        let prefix = &file.text[..offset];

        // Skip any partial identifier after a `.` trigger.
        let partial_start = prefix
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |idx| idx + 1);
        let before_partial = &prefix[..partial_start];
        let trimmed_before = before_partial.trim_end_matches([' ', '\t']);

        // 1. Dot-member completion (`<expr>.` or `<expr>.partial`).
        if trimmed_before.ends_with('.') && !trimmed_before.ends_with("..") {
            let dot_idx = trimmed_before.len() - 1;
            let receiver_end = trimmed_before[..dot_idx]
                .trim_end_matches([' ', '\t'])
                .len();

            if let Some(members) = self.find_dot_completion_members(
                &key,
                cached.file_id,
                &file.text,
                &cached.checked.dot_targets,
                receiver_end,
            ) {
                return Value::Array(members.iter().map(completion_item_to_json).collect());
            }
            return Value::Array(Vec::new());
        }

        // 2. Scope, built-in, and keyword completions.
        let mut items: Vec<CompletionItemInfo> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some(table) = cached.checked.file_symbols.get(&cached.file_id) {
            for name in &table.order {
                if let Some(info) = table.declarations.get(name)
                    && seen.insert(info.name.clone())
                {
                    items.push(CompletionItemInfo {
                        label: info.name.clone(),
                        kind: symbol_kind_to_completion_kind(info.kind),
                        detail: None,
                    });
                }
            }
            let mut import_names: Vec<&String> = table.imports.keys().collect();
            import_names.sort();
            for name in import_names {
                if let Some(info) = table.imports.get(name)
                    && seen.insert(info.name.clone())
                {
                    items.push(CompletionItemInfo {
                        label: info.name.clone(),
                        kind: symbol_kind_to_completion_kind(info.kind),
                        detail: Some("imported".to_string()),
                    });
                }
            }
        }

        // Include local ports, logic signals, submodules, and bindings from current file hovers.
        for hover in &cached.checked.hovers {
            if hover.span.file != cached.file_id {
                continue;
            }
            let Some(ident) = file.text.get(hover.span.start..hover.span.end) else {
                continue;
            };
            if ident.is_empty()
                || !ident
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let kind = if hover.title.starts_with("input ") || hover.title.starts_with("output ") {
                CompletionKind::Port
            } else if hover.title.starts_with("provides ") || hover.title.starts_with("consumes ") {
                CompletionKind::Interface
            } else if hover.title.starts_with("mod ") {
                CompletionKind::Module
            } else if hover.title.starts_with("logic ") {
                CompletionKind::Variable
            } else {
                continue;
            };
            if seen.insert(ident.to_string()) {
                items.push(CompletionItemInfo {
                    label: ident.to_string(),
                    kind,
                    detail: Some(hover.title.clone()),
                });
            }
        }

        for (label, kind, detail) in BUILTIN_COMPLETIONS {
            if seen.insert((*label).to_string()) {
                items.push(CompletionItemInfo {
                    label: (*label).to_string(),
                    kind: *kind,
                    detail: Some((*detail).to_string()),
                });
            }
        }

        for kw in NEO_KEYWORDS {
            if seen.insert((*kw).to_string()) {
                items.push(CompletionItemInfo {
                    label: (*kw).to_string(),
                    kind: CompletionKind::Keyword,
                    detail: Some("keyword".to_string()),
                });
            }
        }

        Value::Array(items.iter().map(completion_item_to_json).collect())
    }

    fn find_dot_completion_members(
        &self,
        key: &Path,
        file_id: FileId,
        text: &str,
        current_dots: &[DotTargetInfo],
        receiver_end: usize,
    ) -> Option<Vec<CompletionItemInfo>> {
        // 1. Exact expression span ending right before `.` (tightest span wins).
        if let Some(dt) = current_dots
            .iter()
            .filter(|dt| dt.expr_span.file == file_id && dt.expr_span.end == receiver_end)
            .min_by_key(|dt| dt.expr_span.len())
        {
            return Some(dt.members.clone());
        }

        // 2. Fallback for mid-keystroke parse errors (e.g., `pair.` -> `Expr::Error`):
        //    match the receiver identifier right before `.` against checked declarations/uses.
        let recv_prefix = &text[..receiver_end];
        let ident_start = recv_prefix
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |idx| idx + 1);
        let recv_ident = &recv_prefix[ident_start..receiver_end];

        if !recv_ident.is_empty() {
            if let Some(members) =
                find_dot_members_by_ident(current_dots, file_id, text, recv_ident, receiver_end)
            {
                return Some(members);
            }
            if let Some(prev) = self.last_good_dots.get(key)
                && let Some(members) = find_dot_members_by_ident(
                    &prev.dot_targets,
                    prev.file_id,
                    &prev.text,
                    recv_ident,
                    receiver_end,
                )
            {
                return Some(members);
            }
        }

        // 3. Final fallback: exact span end in last-good dot targets.
        if let Some(prev) = self.last_good_dots.get(key)
            && let Some(dt) = prev
                .dot_targets
                .iter()
                .filter(|dt| dt.expr_span.file == prev.file_id && dt.expr_span.end == receiver_end)
                .min_by_key(|dt| dt.expr_span.len())
        {
            return Some(dt.members.clone());
        }

        None
    }
}

fn find_dot_members_by_ident(
    dots: &[DotTargetInfo],
    file_id: FileId,
    text: &str,
    recv_ident: &str,
    receiver_end: usize,
) -> Option<Vec<CompletionItemInfo>> {
    // Prefer closest declaration/occurrence at or before `receiver_end`.
    let before = dots
        .iter()
        .filter(|dt| {
            dt.expr_span.file == file_id
                && dt.expr_span.end <= receiver_end
                && text.get(dt.expr_span.start..dt.expr_span.end) == Some(recv_ident)
        })
        .max_by_key(|dt| dt.expr_span.end);
    if let Some(dt) = before {
        return Some(dt.members.clone());
    }
    dots.iter()
        .find(|dt| {
            dt.expr_span.file == file_id
                && text.get(dt.expr_span.start..dt.expr_span.end) == Some(recv_ident)
        })
        .map(|dt| dt.members.clone())
}

fn extract_text_doc_position(params: &Value) -> Option<(PathBuf, usize, usize)> {
    let uri = params.pointer("/textDocument/uri").and_then(Value::as_str)?;
    let line = params
        .pointer("/position/line")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())?;
    let character = params
        .pointer("/position/character")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())?;
    let path = uri_to_path(uri)?;
    Some((path, line, character))
}

fn completion_item_to_json(item: &CompletionItemInfo) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("label".to_string(), json!(item.label));
    obj.insert(
        "kind".to_string(),
        json!(lsp_completion_item_kind(item.kind)),
    );
    if let Some(ref detail) = item.detail {
        obj.insert("detail".to_string(), json!(detail));
    }
    Value::Object(obj)
}

const fn symbol_kind_to_completion_kind(kind: SymbolKind) -> CompletionKind {
    match kind {
        SymbolKind::Module => CompletionKind::Module,
        SymbolKind::Enum => CompletionKind::Enum,
        SymbolKind::Interface => CompletionKind::Interface,
        SymbolKind::Struct => CompletionKind::Struct,
        SymbolKind::Union => CompletionKind::Union,
        SymbolKind::ImportAlias => CompletionKind::Variable,
    }
}

/// Maps [`CompletionKind`] to LSP 3.17 `CompletionItemKind` integer values.
const fn lsp_completion_item_kind(kind: CompletionKind) -> u32 {
    match kind {
        CompletionKind::Module => 9,     // Module
        CompletionKind::Struct => 22,    // Struct
        CompletionKind::Union => 22,     // Struct
        CompletionKind::Enum => 13,      // Enum
        CompletionKind::Interface => 8,  // Interface
        CompletionKind::Field => 5,      // Field
        CompletionKind::Variant => 20,   // EnumMember
        CompletionKind::Port => 10,      // Property
        CompletionKind::Variable => 6,   // Variable
        CompletionKind::Function => 3,   // Function
        CompletionKind::Type => 7,       // Class / Type
        CompletionKind::Keyword => 14,   // Keyword
    }
}

const BUILTIN_COMPLETIONS: &[(&str, CompletionKind, &str)] = &[
    ("Bits", CompletionKind::Type, "Bits(w: UInt) -> LogicType"),
    ("Int", CompletionKind::Type, "Int(w: UInt) -> LogicType"),
    ("UInt", CompletionKind::Type, "compile-time unsigned integer (>= 0)"),
    ("Pos", CompletionKind::Type, "compile-time positive integer (>= 1)"),
    ("Bool", CompletionKind::Type, "compile-time boolean"),
    ("LogicType", CompletionKind::Type, "compile-time hardware type"),
    ("Array", CompletionKind::Type, "Array(T: LogicType, n: UInt)"),
    ("Tuple", CompletionKind::Type, "Tuple(T0, ...)"),
    ("Option", CompletionKind::Type, "Option(T: LogicType)"),
    ("Decoupled", CompletionKind::Interface, "Decoupled(T: LogicType)"),
    ("Clock", CompletionKind::Type, "1-bit hardware clock signal"),
    ("Timing", CompletionKind::Type, "Timing([clk: Clock])"),
    ("Dynamic", CompletionKind::Function, "Dynamic(clk: Clock) -> Timing"),
    ("clog2", CompletionKind::Function, "clog2(n: Pos) -> UInt"),
    ("Reg", CompletionKind::Function, "Reg(x) -> 1-cycle register"),
    ("connect", CompletionKind::Function, "connect(a, b)"),
    ("true", CompletionKind::Keyword, "Bool literal"),
    ("false", CompletionKind::Keyword, "Bool literal"),
];

const NEO_KEYWORDS: &[&str] = &[
    "if",
    "else",
    "module",
    "input",
    "output",
    "logic",
    "mod",
    "assign",
    "comb",
    "seq",
    "case",
    "as",
    "enum",
    "struct",
    "import",
    "pub",
    "interface",
    "provides",
    "consumes",
    "get",
    "union",
    "match",
    "let",
    "where",
];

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
