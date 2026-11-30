use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{self, BufRead, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use neo_check::{
    CheckOptions, CheckedProgram, CompletionItemInfo, CompletionKind, DotTargetInfo, SymbolKind,
    check_program_with_options,
};
use neo_diag::{Diagnostic, FileId, SourceFile, Span};
use neo_syntax::SourceFileAst;
use neo_workspace::{
    LoadedProgram, MANIFEST_FILE_NAME, OverlaySourceProvider, PhysicalSourceProvider,
    SourceProvider, Workspace, normalize_lexical_path, resolve_import_dir, resolve_import_path,
};
use serde_json::{Value, json};

use crate::lsp_features::{
    ImportCompletionContext, build_document_symbols, build_signature_help,
    collect_ast_callable_signatures, detect_import_completion_context, enclosing_top_level_span,
    find_call_context, is_type_annotation_context, is_valid_neo_ident,
    list_module_dir_completions,
};
use crate::lsp_index::{CheckOutput, CheckWorker, LiveSpanRegistry, WorkspaceIndex};

const SERVER_NAME: &str = "neo";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum permitted LSP JSON-RPC payload size (64 MiB).
pub const MAX_LSP_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

enum IncomingMessage {
    Message(Value),
    ParseError(String),
    IoError(io::Error),
}

/// Runs the JSON-RPC 2.0 Neo LSP server over `reader` and `writer`.
pub fn run_lsp_io<R: BufRead + Send, W: Write>(reader: R, writer: W) -> io::Result<()> {
    run_lsp_io_with_exit_code(reader, writer).map(|_| ())
}

/// Runs the JSON-RPC 2.0 Neo LSP server over `reader` and `writer`, returning the LSP exit code
/// (`0` if `shutdown` preceded `exit`, `1` otherwise).
pub fn run_lsp_io_with_exit_code<R: BufRead + Send, W: Write>(
    mut reader: R,
    writer: W,
) -> io::Result<i32> {
    let mut server = LspServer::new(writer);

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<IncomingMessage>();

        scope.spawn(move || {
            loop {
                match read_lsp_message(&mut reader) {
                    Ok(Some(body)) => match serde_json::from_slice::<Value>(&body) {
                        Ok(msg) => {
                            let is_exit =
                                msg.get("method").and_then(Value::as_str) == Some("exit");
                            if tx.send(IncomingMessage::Message(msg)).is_err() || is_exit {
                                break;
                            }
                        }
                        Err(err) => {
                            if tx.send(IncomingMessage::ParseError(err.to_string())).is_err() {
                                break;
                            }
                        }
                    },
                    Ok(None) => break,
                    Err(err) => {
                        let _ = tx.send(IncomingMessage::IoError(err));
                        break;
                    }
                }
            }
        });

        let mut queue: VecDeque<IncomingMessage> = VecDeque::new();

        while !server.should_exit {
            server.drain_completed_checks()?;

            if queue.is_empty() {
                if server.has_pending_checks() {
                    match rx.recv_timeout(Duration::from_millis(2)) {
                        Ok(first) => queue.push_back(first),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            server.drain_all_pending_checks()?;
                            break;
                        }
                    }
                } else {
                    match rx.recv() {
                        Ok(first) => queue.push_back(first),
                        Err(_) => break,
                    }
                }
            }
            // Non-blockingly drain any additional messages already queued by the reader thread.
            while let Ok(next) = rx.try_recv() {
                queue.push_back(next);
            }

            let Some(item) = queue.pop_front() else {
                continue;
            };

            match item {
                IncomingMessage::IoError(err) => return Err(err),
                IncomingMessage::ParseError(err) => {
                    server.send_error(Value::Null, -32700, format!("parse error: {err}"))?;
                }
                IncomingMessage::Message(msg) => {
                    if let Some(req_id) = msg.get("id")
                        && msg.get("method").is_some()
                        && consume_pending_cancel(&mut queue, req_id)
                    {
                        server.send_error(req_id.clone(), -32800, "request cancelled")?;
                        continue;
                    }

                    if is_superseded_did_change(&msg, &queue) {
                        continue;
                    }

                    if !server.prepare_for_message(&msg, &rx, &mut queue)? {
                        if let Some(req_id) = msg.get("id") {
                            server.send_error(req_id.clone(), -32800, "request cancelled")?;
                        }
                        continue;
                    }

                    let req_id_for_err = if msg.get("method").is_some() {
                        msg.get("id").cloned()
                    } else {
                        None
                    };
                    let method_for_log = msg
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("<response>")
                        .to_string();

                    match std::panic::catch_unwind(AssertUnwindSafe(|| server.handle_message(msg)))
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => return Err(err),
                        Err(payload) => {
                            let panic_msg = extract_panic_message(payload);
                            eprintln!(
                                "neo lsp: internal panic while handling `{method_for_log}`: {panic_msg}"
                            );
                            if let Some(req_id) = req_id_for_err {
                                server.send_error(
                                    req_id,
                                    -32603,
                                    format!("internal error: {panic_msg}"),
                                )?;
                            }
                        }
                    }
                }
            }
        }

        let exit_code = if server.shutdown_requested { 0 } else { 1 };
        Ok(exit_code)
    })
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

fn consume_pending_cancel(queue: &mut VecDeque<IncomingMessage>, req_id: &Value) -> bool {
    let cancel_idx = queue.iter().position(|item| {
        if let IncomingMessage::Message(later) = item {
            later.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
                && later.pointer("/params/id") == Some(req_id)
        } else {
            false
        }
    });
    if let Some(idx) = cancel_idx {
        queue.remove(idx);
        true
    } else {
        false
    }
}

fn is_superseded_did_change(msg: &Value, queue: &VecDeque<IncomingMessage>) -> bool {
    if msg.get("method").and_then(Value::as_str) != Some("textDocument/didChange") {
        return false;
    }
    let Some(uri) = msg.pointer("/params/textDocument/uri").and_then(Value::as_str) else {
        return false;
    };

    for item in queue {
        let IncomingMessage::Message(later) = item else {
            break;
        };
        let later_method = later.get("method").and_then(Value::as_str);
        if later_method == Some("textDocument/didChange") {
            if later
                .pointer("/params/textDocument/uri")
                .and_then(Value::as_str)
                == Some(uri)
            {
                return true;
            }
            continue;
        }
        // Do not coalesce across requests or lifecycle/document-boundary notifications.
        if (later.get("id").is_some() && later_method.is_some())
            || matches!(
                later_method,
                Some(
                    "textDocument/didClose"
                        | "textDocument/didOpen"
                        | "textDocument/didSave"
                        | "shutdown"
                        | "exit"
                )
            )
        {
            break;
        }
    }

    false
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
            if saw_header {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading LSP headers",
                ));
            }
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
    if len > MAX_LSP_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Content-Length {len} exceeds maximum allowed size ({MAX_LSP_MESSAGE_BYTES} bytes)"
            ),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

fn write_lsp_message<W: Write>(writer: &mut W, payload: &Value) -> io::Result<()> {
    let body = serde_json::to_string(payload).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

/// Converts a `file://` URI into a local [`PathBuf`], safely percent-decoding UTF-8 bytes
/// and handling POSIX, Windows drive (`file:///C:/...`), and UNC (`file://server/share/...`) forms.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let bytes = uri.as_bytes();
    if bytes.len() < 7 || !bytes[..7].eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let rest = &bytes[7..];

    // Strip optional query/fragment per RFC 8089.
    let path_end = rest
        .iter()
        .position(|&b| b == b'?' || b == b'#')
        .unwrap_or(rest.len());
    let path_bytes = &rest[..path_end];
    if path_bytes.is_empty() {
        return None;
    }

    // Handle `file:///path`, `file://localhost/path`, and UNC `file://server/share/path`.
    let (is_unc, raw_path_bytes) = if path_bytes.starts_with(b"/") {
        (false, path_bytes)
    } else if path_bytes.len() >= 10
        && path_bytes[..9].eq_ignore_ascii_case(b"localhost")
        && path_bytes[9] == b'/'
    {
        (false, &path_bytes[9..])
    } else {
        (true, path_bytes)
    };

    let decoded_bytes = percent_decode_bytes(raw_path_bytes);
    let mut decoded = String::from_utf8(decoded_bytes).ok()?;

    if is_unc {
        decoded.insert_str(0, "//");
        return Some(PathBuf::from(decoded));
    }

    // Strip leading `/` before a Windows drive letter (`/C:/foo` or `/c:/foo` -> `C:/foo`).
    if has_leading_slash_windows_drive(decoded.as_bytes()) {
        decoded.remove(0);
    }

    Some(PathBuf::from(decoded))
}

/// Maps an LSP document URI (`file://...` or `untitled:...`) to a workspace path.
/// Virtual `untitled:` URIs map deterministically under `/__neo_untitled__/` so overlays
/// and checking work seamlessly for unsaved editor buffers.
fn lsp_uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Some(p) = uri_to_path(uri) {
        return Some(p);
    }
    let bytes = uri.as_bytes();
    if bytes.len() >= 9 && bytes[..9].eq_ignore_ascii_case(b"untitled:") {
        let rest = &uri[9..];
        let name = rest.trim_start_matches('/');
        let safe = if name.is_empty() { "Untitled" } else { name };
        return Some(PathBuf::from(format!("/__neo_untitled__/{safe}")));
    }
    None
}

fn has_leading_slash_windows_drive(bytes: &[u8]) -> bool {
    bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
}

fn is_windows_drive_path(bytes: &[u8]) -> bool {
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Converts a filesystem [`Path`] into a percent-encoded `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized_raw = raw.replace('\\', "/");

    if is_windows_drive_path(normalized_raw.as_bytes()) {
        let bytes = normalized_raw.as_bytes();
        let mut out = String::from("file:///");
        out.push(bytes[0] as char);
        out.push(':');
        append_percent_encoded_path(&mut out, &bytes[2..]);
        return out;
    }

    if let Some(unc_rest) = normalized_raw.strip_prefix("//") {
        let mut out = String::from("file://");
        append_percent_encoded_path(&mut out, unc_rest.as_bytes());
        return out;
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_lexical_path(&cwd.join(path))
    } else {
        normalize_lexical_path(path)
    };

    let abs_str = abs.to_string_lossy().replace('\\', "/");
    let bytes = abs_str.as_bytes();

    if is_windows_drive_path(bytes) {
        let mut out = String::from("file:///");
        out.push(bytes[0] as char);
        out.push(':');
        append_percent_encoded_path(&mut out, &bytes[2..]);
        return out;
    }

    let mut out = String::from("file://");
    if !bytes.starts_with(b"/") {
        out.push('/');
    }
    append_percent_encoded_path(&mut out, bytes);
    out
}

fn append_percent_encoded_path(out: &mut String, bytes: &[u8]) {
    for &b in bytes {
        if is_uri_path_unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0f));
        }
    }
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

fn percent_decode_bytes(bytes: &[u8]) -> Vec<u8> {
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
    ast: SourceFileAst,
    decl_sigs: HashMap<String, (String, Vec<String>, String)>,
    root_dir: PathBuf,
    /// Snapshot of `LiveSpanRegistry` version numbers for every file in the checked program.
    dep_versions: HashMap<FileId, u64>,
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
    workspace_roots: Vec<PathBuf>,
    open_docs: HashMap<PathBuf, String>,
    overlay_texts: HashMap<PathBuf, String>,
    published_dep_uris: HashMap<PathBuf, HashSet<PathBuf>>,
    cached_checks: HashMap<PathBuf, CachedFileCheck>,
    last_good_dots: HashMap<PathBuf, LastGoodDotCache>,
    live_spans: LiveSpanRegistry,
    workspace_index: WorkspaceIndex,
    worker: CheckWorker,
    pending_jobs: HashMap<PathBuf, u64>,
    check_options: CheckOptions,
    inlay_hints_enabled: bool,
    supports_related_info: bool,
    supports_dynamic_file_watchers: bool,
    supports_hierarchical_document_symbols: bool,
    initialized: bool,
    shutdown_requested: bool,
    should_exit: bool,
}

impl<W: Write> LspServer<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            provider: OverlaySourceProvider::new(PhysicalSourceProvider::new()),
            workspace: Workspace::new(),
            workspace_roots: Vec::new(),
            open_docs: HashMap::new(),
            overlay_texts: HashMap::new(),
            published_dep_uris: HashMap::new(),
            cached_checks: HashMap::new(),
            last_good_dots: HashMap::new(),
            live_spans: LiveSpanRegistry::default(),
            workspace_index: WorkspaceIndex::default(),
            worker: CheckWorker::spawn(),
            pending_jobs: HashMap::new(),
            check_options: CheckOptions::default(),
            inlay_hints_enabled: true,
            supports_related_info: false,
            supports_dynamic_file_watchers: false,
            supports_hierarchical_document_symbols: true,
            initialized: false,
            shutdown_requested: false,
            should_exit: false,
        }
    }

    fn has_pending_checks(&self) -> bool {
        !self.pending_jobs.is_empty()
    }

    fn drain_completed_checks(&mut self) -> io::Result<()> {
        while let Ok(output) = self.worker.try_recv() {
            self.apply_check_output(output)?;
        }
        Ok(())
    }

    fn drain_all_pending_checks(&mut self) -> io::Result<()> {
        while !self.pending_jobs.is_empty() {
            match self.worker.recv() {
                Ok(output) => self.apply_check_output(output)?,
                Err(_) => {
                    self.pending_jobs.clear();
                    break;
                }
            }
        }
        Ok(())
    }

    /// Synchronizes pending worker checks before handling `msg`, while honoring in-flight
    /// `$/cancelRequest` notifications and keeping `workspace/symbol` and same-file `didChange`
    /// non-blocking. Returns `Ok(false)` if `msg` was cancelled while waiting.
    fn prepare_for_message(
        &mut self,
        msg: &Value,
        rx: &mpsc::Receiver<IncomingMessage>,
        queue: &mut VecDeque<IncomingMessage>,
    ) -> io::Result<bool> {
        self.drain_completed_checks()?;
        if self.pending_jobs.is_empty() {
            return Ok(true);
        }

        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            // Fast index query & cancellation notifications never block on Z3.
            "workspace/symbol" | "$/cancelRequest" | "exit" => Ok(true),

            // Consecutive edits to the same pending file supersede the in-flight check
            // without blocking; edits to a DIFFERENT file drain pending checks first to
            // preserve cross-file chronological diagnostic ordering.
            "textDocument/didChange" => {
                let target = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(lsp_uri_to_path)
                    .map(|p| self.canonical_key(&p));
                let only_same_file_pending = target
                    .as_ref()
                    .is_some_and(|k| self.pending_jobs.len() == 1 && self.pending_jobs.contains_key(k));
                if !only_same_file_pending {
                    self.drain_all_pending_checks()?;
                }
                Ok(true)
            }

            // Lifecycle and cross-file boundary notifications flush pending diagnostics first.
            "textDocument/didOpen"
            | "textDocument/didClose"
            | "textDocument/didSave"
            | "workspace/didChangeWatchedFiles"
            | "shutdown" => {
                self.drain_all_pending_checks()?;
                Ok(true)
            }

            // Document semantic requests wait for their target file's in-flight check while
            // polling for `$/cancelRequest` on `req_id`.
            "textDocument/documentSymbol"
            | "textDocument/definition"
            | "textDocument/hover"
            | "textDocument/completion"
            | "textDocument/documentHighlight"
            | "textDocument/prepareRename"
            | "textDocument/inlayHint"
            | "textDocument/signatureHelp"
            | "textDocument/references"
            | "textDocument/rename" => {
                let req_id = msg.get("id");
                let target_key = if matches!(method, "textDocument/references" | "textDocument/rename") {
                    None // wait for all pending checks so cross-file refs are fresh
                } else {
                    msg.pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(lsp_uri_to_path)
                        .map(|p| self.canonical_key(&p))
                };
                self.wait_for_pending_check(target_key.as_deref(), req_id, rx, queue)
            }

            _ => Ok(true),
        }
    }

    fn wait_for_pending_check(
        &mut self,
        target_key: Option<&Path>,
        req_id: Option<&Value>,
        rx: &mpsc::Receiver<IncomingMessage>,
        queue: &mut VecDeque<IncomingMessage>,
    ) -> io::Result<bool> {
        while match target_key {
            Some(k) => self.pending_jobs.contains_key(k),
            None => !self.pending_jobs.is_empty(),
        } {
            while let Ok(next) = rx.try_recv() {
                queue.push_back(next);
            }
            if let Some(id) = req_id
                && consume_pending_cancel(queue, id)
            {
                return Ok(false);
            }
            match self.worker.recv_timeout(Duration::from_millis(2)) {
                Ok(output) => self.apply_check_output(output)?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.pending_jobs.clear();
                    break;
                }
            }
        }
        Ok(true)
    }

    fn register_program_live_spans(&mut self, program: &LoadedProgram) -> HashMap<FileId, u64> {
        let mut versions = HashMap::with_capacity(program.files.len());
        for unit in program.files.values() {
            let canon = self.canonical_key(&unit.path);
            let ver = self.live_spans.register_file_ast(
                &canon,
                unit.file_id,
                unit.content_hash,
                &unit.ast,
            );
            versions.insert(unit.file_id, ver);
        }
        versions
    }

    fn canonical_key(&self, path: &Path) -> PathBuf {
        canonical_key_with_provider(&self.provider, path)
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

    fn send_request(&mut self, id: Value, method: &str, params: Value) -> io::Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.writer, &msg)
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
        // Gracefully ignore incoming JSON-RPC responses (e.g., reply to `client/registerCapability`).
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

        if !self.initialized && method != "initialize" {
            if let Some(req_id) = id {
                self.send_error(req_id, -32002, "server not initialized")?;
            }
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
                self.initialized = true;
                self.supports_related_info = params
                    .pointer("/capabilities/textDocument/publishDiagnostics/relatedInformation")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.supports_dynamic_file_watchers = params
                    .pointer("/capabilities/workspace/didChangeWatchedFiles/dynamicRegistration")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.supports_hierarchical_document_symbols = params
                    .pointer("/capabilities/textDocument/documentSymbol/hierarchicalDocumentSymbolSupport")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);

                // Collect workspace roots from `workspaceFolders`, `rootUri`, or `rootPath`.
                self.workspace_roots.clear();
                self.workspace_index.mark_roots_dirty();
                if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array) {
                    for folder in folders {
                        if let Some(uri) = folder.get("uri").and_then(Value::as_str)
                            && let Some(p) = uri_to_path(uri)
                        {
                            self.workspace_roots.push(p);
                        }
                    }
                }
                if self.workspace_roots.is_empty() {
                    if let Some(uri) = params.get("rootUri").and_then(Value::as_str)
                        && let Some(p) = uri_to_path(uri)
                    {
                        self.workspace_roots.push(p);
                    } else if let Some(rp) = params.get("rootPath").and_then(Value::as_str)
                        && !rp.is_empty()
                    {
                        self.workspace_roots.push(PathBuf::from(rp));
                    }
                }

                // Apply optional `initializationOptions` (`z3TimeoutMs`, `z3Rlimit`, `inlayHints`).
                if let Some(init_opts) = params.get("initializationOptions").and_then(Value::as_object)
                {
                    if let Some(ms) = init_opts.get("z3TimeoutMs").and_then(Value::as_u64) {
                        self.check_options.z3_timeout_ms =
                            u32::try_from(ms).unwrap_or(u32::MAX).max(50);
                    }
                    if let Some(rlimit) = init_opts.get("z3Rlimit").and_then(Value::as_u64) {
                        self.check_options.z3_rlimit =
                            Some(u32::try_from(rlimit).unwrap_or(u32::MAX).max(1));
                    }
                    if let Some(hints) = init_opts.get("inlayHints").and_then(Value::as_bool) {
                        self.inlay_hints_enabled = hints;
                    }
                }

                if let Some(req_id) = id {
                    self.send_response(
                        req_id,
                        json!({
                            "capabilities": {
                                "textDocumentSync": 1,
                                "definitionProvider": true,
                                "documentSymbolProvider": true,
                                "workspaceSymbolProvider": true,
                                "hoverProvider": true,
                                "referencesProvider": true,
                                "documentHighlightProvider": true,
                                "renameProvider": {
                                    "prepareProvider": true,
                                },
                                "inlayHintProvider": true,
                                "signatureHelpProvider": {
                                    "triggerCharacters": ["(", ","],
                                },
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
            "initialized" => {
                if self.supports_dynamic_file_watchers {
                    self.send_request(
                        json!("neo-register-watchers"),
                        "client/registerCapability",
                        json!({
                            "registrations": [{
                                "id": "neo-file-watchers",
                                "method": "workspace/didChangeWatchedFiles",
                                "registerOptions": {
                                    "watchers": [
                                        { "globPattern": "**/*.neo" },
                                        { "globPattern": "**/neo.toml" }
                                    ]
                                }
                            }]
                        }),
                    )?;
                }
            }
            "$/cancelRequest" => {}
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
            "textDocument/documentHighlight" => {
                if let Some(req_id) = id {
                    let result = self.handle_document_highlight(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/prepareRename" => {
                if let Some(req_id) = id {
                    let result = self.handle_prepare_rename(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/rename" => {
                if let Some(req_id) = id {
                    match self.handle_rename(&params) {
                        Ok(result) => self.send_response(req_id, result)?,
                        Err(msg) => self.send_error(req_id, -32602, msg)?,
                    }
                }
            }
            "workspace/symbol" => {
                if let Some(req_id) = id {
                    let result = self.handle_workspace_symbol(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/inlayHint" => {
                if let Some(req_id) = id {
                    let result = self.handle_inlay_hint(&params);
                    self.send_response(req_id, result)?;
                }
            }
            "textDocument/signatureHelp" => {
                if let Some(req_id) = id {
                    let result = self.handle_signature_help(&params);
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
        let Some(path) = lsp_uri_to_path(&uri) else {
            return Ok(());
        };

        self.provider.set_overlay(&path, text.clone());
        let key = self.canonical_key(&path);
        self.workspace_index
            .upsert_file(key.clone(), uri.clone(), &text);
        self.open_docs.insert(key.clone(), uri);
        self.overlay_texts.insert(key.clone(), text);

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
        let Some(path) = lsp_uri_to_path(&uri) else {
            return Ok(());
        };

        let key = self.canonical_key(&path);
        if self
            .overlay_texts
            .get(&key)
            .is_some_and(|existing| existing == &text)
        {
            return Ok(());
        }

        self.provider.set_overlay(&path, text.clone());
        let key = self.canonical_key(&path);
        self.workspace_index
            .upsert_file(key.clone(), uri.clone(), &text);
        self.open_docs.entry(key.clone()).or_insert(uri);
        self.overlay_texts.insert(key.clone(), text);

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
        let Some(path) = lsp_uri_to_path(&uri) else {
            return Ok(());
        };

        let key = self.canonical_key(&path);
        let affected = self.workspace.affected_files(&key);

        self.worker.cancel_file(&key);
        self.pending_jobs.remove(&key);
        self.provider.remove_overlay(&path);
        self.open_docs.remove(&key);
        self.overlay_texts.remove(&key);
        self.cached_checks.remove(&key);
        self.last_good_dots.remove(&key);
        self.workspace.invalidate(&key);
        if let Ok(disk_text) = std::fs::read_to_string(&key) {
            let disk_uri = path_to_uri(&key);
            self.workspace_index
                .upsert_file(key.clone(), disk_uri, &disk_text);
        } else {
            self.workspace_index.remove_file(&key);
        }

        // Clear diagnostics for the closed document and any closed deps it published.
        self.publish_diagnostics_raw(&uri, Vec::new())?;
        self.update_published_dep_uris(&key, HashSet::new())?;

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
        let Some(path) = lsp_uri_to_path(uri) else {
            return Ok(());
        };

        if path.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME)) {
            return self.recheck_all_open_docs();
        }

        if let Some(text) = params.get("text").and_then(Value::as_str) {
            let key = self.canonical_key(&path);
            if self.open_docs.contains_key(&key) {
                self.provider.set_overlay(&path, text);
                self.overlay_texts.insert(key, text.to_string());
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
        // Track each changed key along with `(is_created_or_deleted, is_deleted)`.
        let mut changed_order: Vec<PathBuf> = Vec::new();
        let mut changed_flags: HashMap<PathBuf, (bool, bool)> = HashMap::new();

        for change in changes {
            let Some(uri) = change.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let change_type = change.get("type").and_then(Value::as_u64).unwrap_or(2);
            let is_create_or_delete = matches!(change_type, 1 | 3);
            let is_delete = change_type == 3;

            if path.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME)) {
                manifest_changed = true;
            } else {
                let key = self.canonical_key(&path);
                let entry = changed_flags.entry(key.clone()).or_insert_with(|| {
                    changed_order.push(key);
                    (false, false)
                });
                entry.0 |= is_create_or_delete;
                entry.1 = is_delete;
            }
        }

        if manifest_changed {
            return self.recheck_all_open_docs();
        }

        let mut dep_targets: Vec<PathBuf> = Vec::new();
        let mut dep_seen: HashSet<PathBuf> = HashSet::new();
        let mut already_checked: HashSet<PathBuf> = HashSet::new();

        for key in changed_order {
            let (force_recheck_deps, is_deleted) =
                changed_flags.get(&key).copied().unwrap_or((false, false));
            let old_iface_hash = self.workspace.cached_interface_hash(&key);
            let had_published_dep_diags = self
                .published_dep_uris
                .values()
                .any(|deps| deps.contains(&key));
            let dependents = self.collect_reverse_dependent_open_docs(&key);
            self.workspace.invalidate(&key);

            let is_open = self.open_docs.contains_key(&key);
            if force_recheck_deps {
                self.workspace_index.mark_roots_dirty();
            }
            if is_deleted {
                self.workspace_index.remove_file(&key);
                self.cached_checks.remove(&key);
            } else if !is_open && let Ok(disk_text) = std::fs::read_to_string(&key) {
                let disk_uri = path_to_uri(&key);
                self.workspace_index
                    .upsert_file(key.clone(), disk_uri, &disk_text);
                self.cached_checks.remove(&key);
            }
            if is_open {
                self.check_and_publish(&key)?;
                already_checked.insert(key.clone());
            } else if !is_deleted
                && let Ok((_, prog)) = self.workspace.load_project(&key, &self.provider, None)
            {
                self.register_program_live_spans(&prog);
            }

            let new_iface_hash = self.workspace.cached_interface_hash(&key);
            if is_open
                && !force_recheck_deps
                && !had_published_dep_diags
                && old_iface_hash.is_some()
                && old_iface_hash == new_iface_hash
            {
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
        } else if let Ok((_, prog)) = self.workspace.load_project(key, &self.provider, None) {
            self.register_program_live_spans(&prog);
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
        let (config, program) = self.workspace.load_project(&key, &self.provider, None).ok()?;
        let dep_versions = self.register_program_live_spans(&program);
        let entry_file = program.entry_file;
        let checked = check_program_with_options(&program, &self.check_options);
        self.record_last_good_dots(&key, entry_file, &checked);
        let cached = build_cached_check(&config, &program, dep_versions, checked);
        self.cached_checks.insert(key.clone(), cached);
        Some(key)
    }

    /// Scans the persistent workspace index and ensures closed workspace files that import
    /// modules and mention the target symbol are checked so cross-file `references` and `rename`
    /// include closed files.
    fn ensure_workspace_dependents_checked(&mut self, target_key: &Path, def_span: Span) {
        let provider = &self.provider;
        self.workspace_index.ensure_scanned(
            &self.workspace_roots,
            &self.open_docs,
            &self.overlay_texts,
            |p| canonical_key_with_provider(provider, p),
        );

        let sym_name = self
            .live_spans
            .symbol_name_for_live_span(def_span)
            .map(str::to_string)
            .or_else(|| {
                let f = self.workspace.source_db().get(def_span.file)?;
                f.text.get(def_span.start..def_span.end).map(str::to_string)
            });

        let candidates = self.workspace_index.candidate_closed_files_for_references(
            target_key,
            sym_name.as_deref(),
            &self.open_docs,
        );
        for cand in candidates {
            let _ = self.ensure_checked(&cand);
        }
    }

    fn file_id_to_canonical_path(&self, file_id: FileId, program: &LoadedProgram) -> Option<PathBuf> {
        if let Some(unit) = program.files.get(&file_id) {
            return Some(self.canonical_key(&unit.path));
        }
        self.workspace
            .source_db()
            .get(file_id)
            .and_then(|f| f.path.as_deref())
            .map(|p| self.canonical_key(p))
    }

    fn check_and_publish(&mut self, path: &Path) -> io::Result<()> {
        let uri = self.uri_for_path(path);
        match self.workspace.load_project(path, &self.provider, None) {
            Ok((config, program)) => {
                self.register_program_live_spans(&program);
                let epoch = self.worker.submit(
                    path.to_path_buf(),
                    config,
                    program,
                    self.check_options,
                );
                self.pending_jobs.insert(path.to_path_buf(), epoch);
                Ok(())
            }
            Err(err) => {
                self.worker.cancel_file(path);
                self.pending_jobs.remove(path);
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
                self.publish_diagnostics_raw(&uri, vec![diag])?;
                self.update_published_dep_uris(path, HashSet::new())
            }
        }
    }

    fn apply_check_output(&mut self, output: CheckOutput) -> io::Result<()> {
        let CheckOutput {
            epoch,
            key,
            config,
            program,
            checked,
        } = output;
        // Ignore superseded or cancelled jobs.
        if self.pending_jobs.get(&key).copied() != Some(epoch) {
            return Ok(());
        }
        self.pending_jobs.remove(&key);
        let Some(checked) = checked else {
            return Ok(());
        };
        if !self.open_docs.contains_key(&key) {
            return Ok(());
        }

        let path = key.as_path();
        let uri = self.uri_for_path(path);
        let entry_file = program.entry_file;

        // Group all diagnostics by FileId.
        let mut diags_by_file: HashMap<FileId, Vec<&Diagnostic>> = HashMap::new();
        for diag in &checked.diagnostics {
            diags_by_file.entry(diag.span.file).or_default().push(diag);
        }

        // 1. Direct diagnostics on the open entry file.
        let mut entry_diags: Vec<Value> = diags_by_file
            .get(&entry_file)
            .map(|list| self.convert_diagnostics_slice(list, entry_file))
            .unwrap_or_default();
        let mut entry_has_errors = diags_by_file
            .get(&entry_file)
            .is_some_and(|list| list.iter().any(|d| d.severity.is_error()));

        // 2. Project `circular_import` diagnostics whose primary span is in another file
        //    onto `entry_file` whenever `related` contains a span in `entry_file`.
        for diag in &checked.diagnostics {
            if diag.code == "circular_import" && diag.span.file != entry_file {
                for rel in &diag.related {
                    if rel.span.file == entry_file {
                        let mut projected = Diagnostic::error(
                            "circular_import",
                            rel.span,
                            diag.message.clone(),
                        )
                        .with_related(diag.span, "cycle closes here");
                        for other_rel in &diag.related {
                            if other_rel.span != rel.span {
                                projected = projected.with_related(
                                    other_rel.span,
                                    other_rel.message.clone(),
                                );
                            }
                        }
                        if let Some(val) = self.convert_single_diagnostic(&projected, entry_file) {
                            entry_diags.push(val);
                            entry_has_errors = true;
                        }
                    }
                }
            }
        }

        // 3. Collect diagnostics for closed imported files.
        let mut new_dep_paths: HashSet<PathBuf> = HashSet::new();
        let mut closed_dep_publishes: Vec<(String, Vec<Value>)> = Vec::new();
        let mut closed_error_deps: Vec<(FileId, Vec<&Diagnostic>)> = Vec::new();

        let mut other_file_ids: Vec<FileId> = diags_by_file
            .keys()
            .copied()
            .filter(|&fid| fid != entry_file)
            .collect();
        other_file_ids.sort();

        for dep_fid in other_file_ids {
            let Some(dep_path) = self.file_id_to_canonical_path(dep_fid, &program) else {
                continue;
            };
            if dep_path == path || self.open_docs.contains_key(&dep_path) {
                continue;
            }
            let Some(dep_list) = diags_by_file.get(&dep_fid) else {
                continue;
            };
            let dep_lsp_diags = self.convert_diagnostics_slice(dep_list, dep_fid);
            if dep_lsp_diags.is_empty() {
                continue;
            }
            let dep_errors: Vec<&Diagnostic> = dep_list
                .iter()
                .copied()
                .filter(|d| d.severity.is_error())
                .collect();
            if !dep_errors.is_empty() {
                closed_error_deps.push((dep_fid, dep_errors));
            }
            let dep_uri = self.uri_for_path(&dep_path);
            new_dep_paths.insert(dep_path);
            closed_dep_publishes.push((dep_uri, dep_lsp_diags));
        }

        // 4. If `entry_file` itself has 0 direct errors, emit a summary diagnostic on its
        //    `import` statement for each closed imported file that has errors.
        if !entry_has_errors && !closed_error_deps.is_empty() {
            let db = self.workspace.source_db();
            for (dep_fid, dep_errors) in closed_error_deps {
                let import_span = find_import_span_for_dep(&program, entry_file, dep_fid)
                    .unwrap_or_else(|| Span::point(entry_file, 0));
                let dep_name = db
                    .get(dep_fid)
                    .map(|f| f.name.as_str())
                    .unwrap_or("imported module");
                let first_msg = &dep_errors[0].message;
                let mut summary = Diagnostic::error(
                    "imported_module_error",
                    import_span,
                    format!("imported module has errors (`{dep_name}`): {first_msg}"),
                );
                for err in &dep_errors {
                    summary = summary.with_related(err.span, err.message.clone());
                }
                if let Some(val) = self.convert_single_diagnostic(&summary, entry_file) {
                    entry_diags.push(val);
                }
            }
        }

        self.record_last_good_dots(path, entry_file, &checked);
        let dep_versions = self.register_program_live_spans(&program);
        let cached = build_cached_check(&config, &program, dep_versions, checked);
        self.cached_checks.insert(path.to_path_buf(), cached);

        // Publish diagnostics for the entry file.
        self.publish_diagnostics_raw(&uri, entry_diags)?;

        // Publish diagnostics for any closed imported files that have errors/warnings.
        for (dep_uri, dep_diags) in closed_dep_publishes {
            self.publish_diagnostics_raw(&dep_uri, dep_diags)?;
        }

        // Clear stale diagnostics on previously published closed deps.
        self.update_published_dep_uris(path, new_dep_paths)
    }

    fn update_published_dep_uris(
        &mut self,
        entry_path: &Path,
        new_deps: HashSet<PathBuf>,
    ) -> io::Result<()> {
        let prev_deps = if new_deps.is_empty() {
            self.published_dep_uris.remove(entry_path).unwrap_or_default()
        } else {
            self.published_dep_uris
                .insert(entry_path.to_path_buf(), new_deps.clone())
                .unwrap_or_default()
        };

        let mut to_clear: Vec<PathBuf> = prev_deps
            .into_iter()
            .filter(|old_dep| {
                !new_deps.contains(old_dep)
                    && !self.open_docs.contains_key(old_dep)
                    && !self
                        .published_dep_uris
                        .values()
                        .any(|set| set.contains(old_dep))
            })
            .collect();
        to_clear.sort();

        for dep_path in to_clear {
            let dep_uri = self.uri_for_path(&dep_path);
            self.publish_diagnostics_raw(&dep_uri, Vec::new())?;
        }
        Ok(())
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

    fn convert_diagnostics_slice(&self, diagnostics: &[&Diagnostic], target_file: FileId) -> Vec<Value> {
        let mut out = Vec::with_capacity(diagnostics.len());
        for diag in diagnostics {
            if diag.span.file != target_file {
                continue;
            }
            if let Some(val) = self.convert_single_diagnostic(diag, target_file) {
                out.push(val);
            }
        }
        out
    }

    fn convert_single_diagnostic(&self, diag: &Diagnostic, target_file: FileId) -> Option<Value> {
        let db = self.workspace.source_db();
        let file = db.get(target_file)?;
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

        Some(Value::Object(obj))
    }

    fn handle_document_symbol(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(path) = lsp_uri_to_path(uri) else {
            return Value::Array(Vec::new());
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Array(Vec::new());
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Array(Vec::new());
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Value::Array(Vec::new());
        };

        let symbols = build_document_symbols(
            file,
            &cached.ast,
            uri,
            self.supports_hierarchical_document_symbols,
        );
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
        let Some(path) = lsp_uri_to_path(uri) else {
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
        // Remap cross-file def_span to the live FileId/byte offset in case Tier-2 interface-hash
        // caching skipped re-checking this file after the dependency's body/comments shifted.
        let live_def_span = self
            .live_spans
            .resolve_live_span(sym_ref.def_span, &cached.dep_versions);
        let Some(def_file) = db.get(live_def_span.file) else {
            return Value::Null;
        };

        let def_uri = def_file
            .path
            .as_deref()
            .map(|p| self.uri_for_path(p))
            .unwrap_or_else(|| path_to_uri(Path::new(&def_file.name)));

        json!({
            "uri": def_uri,
            "range": span_to_lsp_range(def_file, live_def_span),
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

        let Some(raw_def_span) = target_def_span else {
            return Value::Array(Vec::new());
        };
        let def_span = self
            .live_spans
            .resolve_live_span(raw_def_span, &cached.dep_versions);

        // Ensure closed workspace files that import and reference this symbol are also checked.
        self.ensure_workspace_dependents_checked(&key, def_span);
        let db = self.workspace.source_db();

        let mut seen: HashSet<(FileId, usize, usize)> = HashSet::new();
        let mut spans: Vec<Span> = Vec::new();

        for entry in self.cached_checks.values() {
            for sym_ref in &entry.checked.references {
                let resolved_def = self
                    .live_spans
                    .resolve_live_span(sym_ref.def_span, &entry.dep_versions);
                let resolved_use = self
                    .live_spans
                    .resolve_live_span(sym_ref.use_span, &entry.dep_versions);
                if resolved_def == def_span
                    && self
                        .live_spans
                        .is_version_live(resolved_use.file, &entry.dep_versions)
                    && seen.insert((resolved_use.file, resolved_use.start, resolved_use.end))
                {
                    spans.push(resolved_use);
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

        // Skip any partial identifier after a `.` trigger (UTF-8 char-boundary safe).
        let partial_start = prefix
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |(idx, c)| idx + c.len_utf8());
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

        // 1b. Import path / item completion (`import `, `import seg0::seg1::`, `import seg0::{ ...`).
        if let Some(import_ctx) = detect_import_completion_context(prefix) {
            let import_items =
                self.complete_import_context(&key, &cached.root_dir, &import_ctx);
            return Value::Array(import_items.iter().map(completion_item_to_json).collect());
        }

        // 1c. Type-annotation completion after `:`.
        if is_type_annotation_context(trimmed_before) {
            let mut type_items: Vec<CompletionItemInfo> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            if let Some(table) = cached.checked.file_symbols.get(&cached.file_id) {
                for name in &table.order {
                    if let Some(info) = table.declarations.get(name)
                        && matches!(
                            info.kind,
                            SymbolKind::Struct
                                | SymbolKind::Enum
                                | SymbolKind::Union
                                | SymbolKind::Interface
                        )
                        && seen.insert(info.name.clone())
                    {
                        type_items.push(CompletionItemInfo {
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
                        && matches!(
                            info.kind,
                            SymbolKind::Struct
                                | SymbolKind::Enum
                                | SymbolKind::Union
                                | SymbolKind::Interface
                        )
                        && seen.insert(info.name.clone())
                    {
                        type_items.push(CompletionItemInfo {
                            label: info.name.clone(),
                            kind: symbol_kind_to_completion_kind(info.kind),
                            detail: Some("imported".to_string()),
                        });
                    }
                }
            }
            for (label, kind, detail) in BUILTIN_COMPLETIONS {
                if matches!(kind, CompletionKind::Type | CompletionKind::Interface)
                    && seen.insert((*label).to_string())
                {
                    type_items.push(CompletionItemInfo {
                        label: (*label).to_string(),
                        kind: *kind,
                        detail: Some((*detail).to_string()),
                    });
                }
            }
            return Value::Array(type_items.iter().map(completion_item_to_json).collect());
        }

        // 2. Scoped local, file-level, built-in, and keyword completions.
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

        // Include local ports, interfaces, submodules, logic signals, `let` bindings,
        // generic parameters, and `match` bindings scoped to the enclosing top-level declaration.
        let enclosing_span = enclosing_top_level_span(&cached.ast, offset);
        for hover in &cached.checked.hovers {
            if hover.span.file != cached.file_id {
                continue;
            }
            if let Some(enc) = enclosing_span {
                if hover.span.start < enc.start || hover.span.end > enc.end {
                    continue;
                }
            } else {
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
            } else if hover.title.starts_with("logic ")
                || (hover.title.starts_with(&format!("{ident}: ")) && hover.span.start <= offset)
            {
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

    fn complete_import_context(
        &self,
        current_file_path: &Path,
        root_dir: &Path,
        ctx: &ImportCompletionContext,
    ) -> Vec<CompletionItemInfo> {
        let canon = |p: &Path| {
            self.provider
                .canonicalize(p)
                .unwrap_or_else(|| normalize_lexical_path(p))
        };
        let kw_item = |label: &str, detail: &str| CompletionItemInfo {
            label: label.to_string(),
            kind: CompletionKind::Keyword,
            detail: Some(detail.to_string()),
        };

        match ctx {
            ImportCompletionContext::Suppress => Vec::new(),
            ImportCompletionContext::AfterItem => vec![kw_item("as", "alias imported symbol")],
            ImportCompletionContext::GroupItem {
                segments,
                already_imported,
            } => {
                let mut seen: HashSet<String> = already_imported.iter().cloned().collect();
                let mut items = Vec::new();
                self.collect_exported_file_items(
                    current_file_path,
                    &canon(current_file_path),
                    root_dir,
                    segments,
                    &mut seen,
                    &mut items,
                );
                items
            }
            ImportCompletionContext::Path { segments } => {
                let canon_current = canon(current_file_path);
                let (mut items, mut seen) = (Vec::new(), HashSet::new());

                if !segments.is_empty() {
                    self.collect_exported_file_items(
                        current_file_path,
                        &canon_current,
                        root_dir,
                        segments,
                        &mut seen,
                        &mut items,
                    );
                }
                if let Some((dir_path, allow_self, allow_super)) =
                    resolve_import_dir(current_file_path, root_dir, segments, &self.provider)
                {
                    for item in list_module_dir_completions(
                        &dir_path,
                        Some(&canon_current),
                        self.overlay_texts.keys().map(PathBuf::as_path),
                    ) {
                        if seen.insert(item.label.clone()) {
                            items.push(item);
                        }
                    }
                    if allow_self && seen.insert("self".to_string()) {
                        items.push(kw_item("self", "current directory"));
                    }
                    if allow_super && seen.insert("super".to_string()) {
                        items.push(kw_item("super", "parent directory"));
                    }
                }
                items
            }
        }
    }

    fn collect_exported_file_items(
        &self,
        current_file_path: &Path,
        canon_current: &Path,
        root_dir: &Path,
        segments: &[String],
        seen: &mut HashSet<String>,
        items: &mut Vec<CompletionItemInfo>,
    ) {
        let Ok(target_path) =
            resolve_import_path(current_file_path, root_dir, segments, &self.provider)
        else {
            return;
        };
        if target_path == canon_current {
            return;
        }
        let Some(text) = self.provider.read_to_string(&target_path) else {
            return;
        };
        let parsed = neo_syntax::parse_file(FileId(0), &text);
        for item in parsed.ast.items.iter().filter(|i| i.is_public()) {
            let name = item.name().name.clone();
            if seen.insert(name.clone()) {
                let kind = match item {
                    neo_syntax::TopLevelItem::Module(_) => CompletionKind::Module,
                    neo_syntax::TopLevelItem::Struct(_) => CompletionKind::Struct,
                    neo_syntax::TopLevelItem::Union(_) => CompletionKind::Union,
                    neo_syntax::TopLevelItem::Enum(_) => CompletionKind::Enum,
                    neo_syntax::TopLevelItem::Interface(_) => CompletionKind::Interface,
                };
                items.push(CompletionItemInfo {
                    label: name,
                    kind,
                    detail: Some("pub".to_string()),
                });
            }
        }
        for imp in parsed.ast.imports.iter().filter(|imp| imp.is_public) {
            for it in &imp.items {
                let name = it.local_name().name.clone();
                if seen.insert(name.clone()) {
                    items.push(CompletionItemInfo {
                        label: name,
                        kind: CompletionKind::Variable,
                        detail: Some("pub re-export".to_string()),
                    });
                }
            }
        }
    }

    /// Resolves the definition span and cursor token span for the symbol under `(line, character)`.
    fn resolve_symbol_at_position(
        &self,
        cached: &CachedFileCheck,
        offset: usize,
    ) -> Option<(Span, Span)> {
        let file_id = cached.file_id;

        // 1. Cursor on a usage (`use_span` -> `def_span`).
        if let Some(sym_ref) = cached
            .checked
            .references
            .iter()
            .filter(|r| {
                r.use_span.file == file_id && r.use_span.start <= offset && offset <= r.use_span.end
            })
            .min_by_key(|r| (usize::from(offset == r.use_span.end), r.use_span.len()))
        {
            return Some((
                self.live_spans
                    .resolve_live_span(sym_ref.def_span, &cached.dep_versions),
                sym_ref.use_span,
            ));
        }

        // 2. Cursor on a top-level declaration name in `file_symbols`.
        if let Some(table) = cached.checked.file_symbols.get(&file_id)
            && let Some(info) = table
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
        {
            let live = self
                .live_spans
                .resolve_live_span(info.name_span, &cached.dep_versions);
            return Some((live, live));
        }

        // 3. Cursor on any declaration referenced anywhere across cached programs.
        if let Some(live_def) = self
            .cached_checks
            .values()
            .flat_map(|entry| {
                entry.checked.references.iter().map(|r| {
                    self.live_spans
                        .resolve_live_span(r.def_span, &entry.dep_versions)
                })
            })
            .filter(|d| d.file == file_id && d.start <= offset && offset <= d.end)
            .min_by_key(|d| (usize::from(offset == d.end), d.len()))
        {
            return Some((live_def, live_def));
        }

        None
    }

    fn handle_document_highlight(&mut self, params: &Value) -> Value {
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
        let offset = file.offset_from_utf16(line, character);
        let Some((def_span, _)) = self.resolve_symbol_at_position(cached, offset) else {
            return Value::Array(Vec::new());
        };

        let file_id = cached.file_id;
        let mut seen: HashSet<(usize, usize)> = HashSet::new();
        let mut highlights: Vec<(usize, usize, u32)> = Vec::new();

        if def_span.file == file_id && seen.insert((def_span.start, def_span.end)) {
            highlights.push((def_span.start, def_span.end, 3)); // DocumentHighlightKind.Write
        }
        for sym_ref in &cached.checked.references {
            let resolved_def = self
                .live_spans
                .resolve_live_span(sym_ref.def_span, &cached.dep_versions);
            if resolved_def == def_span
                && sym_ref.use_span.file == file_id
                && seen.insert((sym_ref.use_span.start, sym_ref.use_span.end))
            {
                highlights.push((sym_ref.use_span.start, sym_ref.use_span.end, 2)); // Read
            }
        }
        highlights.sort_by_key(|&(s, e, _)| (s, e));

        Value::Array(
            highlights
                .into_iter()
                .map(|(start, end, kind)| {
                    json!({
                        "range": span_to_lsp_range(file, Span::new(file_id, start, end)),
                        "kind": kind,
                    })
                })
                .collect(),
        )
    }

    fn handle_prepare_rename(&mut self, params: &Value) -> Value {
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
        let Some((_, cursor_span)) = self.resolve_symbol_at_position(cached, offset) else {
            return Value::Null;
        };
        let Some(placeholder) = file.text.get(cursor_span.start..cursor_span.end) else {
            return Value::Null;
        };
        if !is_valid_neo_ident(placeholder) {
            return Value::Null;
        }
        json!({
            "range": span_to_lsp_range(file, cursor_span),
            "placeholder": placeholder,
        })
    }

    fn handle_rename(&mut self, params: &Value) -> Result<Value, String> {
        let Some((path, line, character)) = extract_text_doc_position(params) else {
            return Ok(Value::Null);
        };
        let Some(new_name) = params.get("newName").and_then(Value::as_str) else {
            return Err("missing `newName` parameter".to_string());
        };
        if !is_valid_neo_ident(new_name) {
            return Err(format!("`{new_name}` is not a valid Neo identifier"));
        }
        let Some(key) = self.ensure_checked(&path) else {
            return Ok(Value::Null);
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Ok(Value::Null);
        };
        let db = self.workspace.source_db();
        let Some(file) = db.get(cached.file_id) else {
            return Ok(Value::Null);
        };
        let offset = file.offset_from_utf16(line, character);
        let Some((def_span, _)) = self.resolve_symbol_at_position(cached, offset) else {
            return Ok(Value::Null);
        };

        // Ensure closed workspace dependents are checked so rename updates closed files too.
        self.ensure_workspace_dependents_checked(&key, def_span);
        let db = self.workspace.source_db();

        let mut seen: HashSet<(FileId, usize, usize)> = HashSet::new();
        let mut by_file: HashMap<FileId, Vec<Span>> = HashMap::new();

        if seen.insert((def_span.file, def_span.start, def_span.end)) {
            by_file.entry(def_span.file).or_default().push(def_span);
        }
        for entry in self.cached_checks.values() {
            for sym_ref in &entry.checked.references {
                let resolved_def = self
                    .live_spans
                    .resolve_live_span(sym_ref.def_span, &entry.dep_versions);
                let resolved_use = self
                    .live_spans
                    .resolve_live_span(sym_ref.use_span, &entry.dep_versions);
                if resolved_def == def_span
                    && self
                        .live_spans
                        .is_version_live(resolved_use.file, &entry.dep_versions)
                    && seen.insert((resolved_use.file, resolved_use.start, resolved_use.end))
                {
                    by_file
                        .entry(resolved_use.file)
                        .or_default()
                        .push(resolved_use);
                }
            }
        }

        let mut changes = serde_json::Map::new();
        let mut fids: Vec<FileId> = by_file.keys().copied().collect();
        fids.sort();
        for fid in fids {
            let Some(target_file) = db.get(fid) else {
                continue;
            };
            let mut spans = by_file.remove(&fid).unwrap_or_default();
            spans.sort_by_key(|s| (s.start, s.end));
            let target_uri = target_file
                .path
                .as_deref()
                .map(|p| self.uri_for_path(p))
                .unwrap_or_else(|| path_to_uri(Path::new(&target_file.name)));
            let edits: Vec<Value> = spans
                .into_iter()
                .map(|sp| {
                    json!({
                        "range": span_to_lsp_range(target_file, sp),
                        "newText": new_name,
                    })
                })
                .collect();
            changes.insert(target_uri, Value::Array(edits));
        }

        Ok(json!({ "changes": Value::Object(changes) }))
    }

    fn handle_workspace_symbol(&mut self, params: &Value) -> Value {
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        let provider = &self.provider;
        self.workspace_index.ensure_scanned(
            &self.workspace_roots,
            &self.open_docs,
            &self.overlay_texts,
            |p| canonical_key_with_provider(provider, p),
        );

        let mut results: Vec<Value> = Vec::new();
        self.workspace_index.query_symbols(&query, &mut results);
        Value::Array(results)
    }

    fn handle_inlay_hint(&mut self, params: &Value) -> Value {
        if !self.inlay_hints_enabled {
            return Value::Array(Vec::new());
        }
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(path) = lsp_uri_to_path(uri) else {
            return Value::Array(Vec::new());
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Array(Vec::new());
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Array(Vec::new());
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Value::Array(Vec::new());
        };

        let range_bounds = params.get("range").and_then(|r| {
            let sl = usize::try_from(r.pointer("/start/line")?.as_u64()?).ok()?;
            let sc = usize::try_from(r.pointer("/start/character")?.as_u64()?).ok()?;
            let el = usize::try_from(r.pointer("/end/line")?.as_u64()?).ok()?;
            let ec = usize::try_from(r.pointer("/end/character")?.as_u64()?).ok()?;
            Some((file.offset_from_utf16(sl, sc), file.offset_from_utf16(el, ec)))
        });

        let mut seen_ends: HashSet<usize> = HashSet::new();
        let mut hints = Vec::new();
        for hint in &cached.checked.inlay_hints {
            if hint.span.file != cached.file_id {
                continue;
            }
            if let Some((start_off, end_off)) = range_bounds
                && (hint.span.end < start_off || hint.span.start > end_off)
            {
                continue;
            }
            if !seen_ends.insert(hint.span.end) {
                continue;
            }
            let pos = file.line_col(hint.span.end);
            let mut obj = serde_json::Map::new();
            obj.insert(
                "position".to_string(),
                json!({
                    "line": pos.line,
                    "character": pos.utf16_col,
                }),
            );
            obj.insert("label".to_string(), json!(hint.label));
            obj.insert("kind".to_string(), json!(1)); // InlayHintKind.Type
            obj.insert("paddingLeft".to_string(), json!(false));
            obj.insert("paddingRight".to_string(), json!(false));
            if let Some(ref tip) = hint.tooltip {
                obj.insert("tooltip".to_string(), json!(tip));
            }
            hints.push(Value::Object(obj));
        }

        Value::Array(hints)
    }

    fn handle_signature_help(&mut self, params: &Value) -> Value {
        let Some((path, line, character)) = extract_text_doc_position(params) else {
            return Value::Null;
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Value::Null;
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Value::Null;
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Value::Null;
        };
        let offset = file.offset_from_utf16(line, character).min(file.text.len());
        let prefix = &file.text[..offset];
        let Some(ctx) = find_call_context(prefix) else {
            return Value::Null;
        };
        build_signature_help(&ctx, &cached.decl_sigs).unwrap_or(Value::Null)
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
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |(idx, c)| idx + c.len_utf8());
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

fn canonical_key_with_provider(
    provider: &OverlaySourceProvider<PhysicalSourceProvider>,
    path: &Path,
) -> PathBuf {
    if let Some(canon) = provider.canonicalize(path) {
        return canon;
    }
    let norm = normalize_lexical_path(path);
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = norm.as_path();
    while let Some(parent) = cursor.parent() {
        let Some(name) = cursor.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        if let Some(mut canon_parent) = provider.canonicalize(parent) {
            for seg in suffix.into_iter().rev() {
                canon_parent.push(seg);
            }
            return canon_parent;
        }
        cursor = parent;
    }
    norm
}

fn build_cached_check(
    config: &neo_workspace::ProjectConfig,
    program: &LoadedProgram,
    dep_versions: HashMap<FileId, u64>,
    checked: CheckedProgram,
) -> CachedFileCheck {
    let entry_file = program.entry_file;
    let ast = program
        .files
        .get(&entry_file)
        .map(|u| u.ast.clone())
        .unwrap_or_else(|| SourceFileAst {
            file: entry_file,
            imports: Vec::new(),
            items: Vec::new(),
        });
    let mut decl_sigs = HashMap::new();
    collect_ast_callable_signatures(&ast, &mut decl_sigs);
    for (import_idx, import_decl) in ast.imports.iter().enumerate() {
        if let Some(Ok(dep_fid)) = program.resolved_imports.get(&(entry_file, import_idx))
            && let Some(dep_unit) = program.files.get(dep_fid)
        {
            let mut dep_sigs = HashMap::new();
            collect_ast_callable_signatures(&dep_unit.ast, &mut dep_sigs);
            for item in &import_decl.items {
                if let Some(sig) = dep_sigs.get(&item.symbol.name) {
                    let local_name = item.local_name().name.clone();
                    decl_sigs.entry(local_name).or_insert_with(|| sig.clone());
                }
            }
        }
    }
    CachedFileCheck {
        file_id: entry_file,
        ast,
        decl_sigs,
        root_dir: config.root_dir.clone(),
        dep_versions,
        checked,
    }
}

fn find_import_span_for_dep(
    program: &LoadedProgram,
    entry_file: FileId,
    target_fid: FileId,
) -> Option<Span> {
    let entry_unit = program.files.get(&entry_file)?;
    for (import_idx, import_decl) in entry_unit.ast.imports.iter().enumerate() {
        if let Some(Ok(direct_target)) = program.resolved_imports.get(&(entry_file, import_idx))
            && is_file_reachable(program, *direct_target, target_fid)
        {
            return Some(import_decl.span);
        }
    }
    entry_unit.ast.imports.first().map(|imp| imp.span)
}

fn is_file_reachable(program: &LoadedProgram, start: FileId, target: FileId) -> bool {
    if start == target {
        return true;
    }
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start);
    queue.push_back(start);
    while let Some(curr) = queue.pop_front() {
        let Some(unit) = program.files.get(&curr) else {
            continue;
        };
        for import_idx in 0..unit.ast.imports.len() {
            if let Some(Ok(next)) = program.resolved_imports.get(&(curr, import_idx)) {
                if *next == target {
                    return true;
                }
                if visited.insert(*next) {
                    queue.push_back(*next);
                }
            }
        }
    }
    false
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
    let path = lsp_uri_to_path(uri)?;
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

pub(crate) const NEO_KEYWORDS: &[&str] = &[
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

pub(crate) fn span_to_lsp_range(file: &SourceFile, span: Span) -> Value {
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
