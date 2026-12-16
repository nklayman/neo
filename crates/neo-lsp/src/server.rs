use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use lsp_server::{ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    Cancel, DidChangeTextDocument, DidChangeWatchedFiles, DidCloseTextDocument,
    DidOpenTextDocument, DidSaveTextDocument, Exit, Initialized, Notification as LspNotification,
};
use lsp_types::request::{
    Completion, DocumentHighlightRequest, DocumentSymbolRequest, GotoDefinition, HoverRequest,
    Initialize, InlayHintRequest, PrepareRenameRequest, References, RegisterCapability, Rename,
    Request as LspRequest, Shutdown, SignatureHelpRequest, WorkspaceSymbolRequest,
};
use lsp_types::{
    CompletionOptions, DidChangeWatchedFilesRegistrationOptions, FileSystemWatcher, GlobPattern,
    HoverProviderCapability, InitializeParams, InitializeResult, OneOf, Registration,
    RegistrationParams, RenameOptions, ServerCapabilities, ServerInfo, SignatureHelpOptions,
    TextDocumentSyncCapability, TextDocumentSyncKind,
};
use neo_check::{CheckOptions, CheckedProgram, DotTargetInfo};
use neo_diag::{FileId, SourceFile};
use neo_syntax::SourceFileAst;
use neo_workspace::{
    LoadedProgram, OverlaySourceProvider, PhysicalSourceProvider, ProjectConfig, SourceProvider,
    Workspace, normalize_lexical_path,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::live_spans::LiveSpanRegistry;
use crate::signature_help::{CallableSignature, collect_ast_callable_signatures};
use crate::transport::{IncomingMessage, consume_pending_cancel};
use crate::uri::{lsp_uri_to_path, path_to_uri, uri_to_path};
use crate::worker::CheckWorker;
use crate::workspace_index::WorkspaceIndex;

const SERVER_NAME: &str = "neo";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct CachedFileCheck {
    pub(crate) file_id: FileId,
    pub(crate) ast: SourceFileAst,
    pub(crate) decl_sigs: HashMap<String, CallableSignature>,
    pub(crate) root_dir: PathBuf,
    pub(crate) dep_versions: HashMap<FileId, u64>,
    pub(crate) checked: CheckedProgram,
}

pub(crate) struct LastGoodDotCache {
    pub(crate) file_id: FileId,
    pub(crate) text: String,
    pub(crate) dot_targets: Vec<DotTargetInfo>,
}

pub(crate) struct LspServer<W: Write, P: SourceProvider = PhysicalSourceProvider> {
    pub(crate) writer: W,
    pub(crate) provider: OverlaySourceProvider<P>,
    pub(crate) use_physical_fs: bool,
    pub(crate) workspace: Workspace,
    pub(crate) workspace_roots: Vec<PathBuf>,
    pub(crate) open_docs: HashMap<PathBuf, String>,
    pub(crate) overlay_texts: HashMap<PathBuf, String>,
    pub(crate) published_dep_uris: HashMap<PathBuf, HashSet<PathBuf>>,
    pub(crate) cached_checks: HashMap<PathBuf, CachedFileCheck>,
    pub(crate) last_good_dots: HashMap<PathBuf, LastGoodDotCache>,
    pub(crate) live_spans: LiveSpanRegistry,
    pub(crate) workspace_index: WorkspaceIndex,
    pub(crate) worker: CheckWorker,
    pub(crate) pending_jobs: HashMap<PathBuf, u64>,
    pub(crate) check_options: CheckOptions,
    pub(crate) inlay_hints_enabled: bool,
    pub(crate) docs_base_url: Option<String>,
    pub(crate) supports_related_info: bool,
    pub(crate) supports_dynamic_file_watchers: bool,
    pub(crate) supports_hierarchical_document_symbols: bool,
    pub(crate) initialized: bool,
    pub(crate) shutdown_requested: bool,
    pub(crate) should_exit: bool,
}

impl<W: Write> LspServer<W, PhysicalSourceProvider> {
    pub(crate) fn new(writer: W) -> Self {
        Self::with_provider(
            writer,
            PhysicalSourceProvider::new(),
            CheckWorker::spawn(),
            true,
        )
    }
}

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn with_provider(
        writer: W,
        base_provider: P,
        worker: CheckWorker,
        use_physical_fs: bool,
    ) -> Self {
        Self {
            writer,
            provider: OverlaySourceProvider::new(base_provider),
            use_physical_fs,
            workspace: Workspace::new(),
            workspace_roots: Vec::new(),
            open_docs: HashMap::new(),
            overlay_texts: HashMap::new(),
            published_dep_uris: HashMap::new(),
            cached_checks: HashMap::new(),
            last_good_dots: HashMap::new(),
            live_spans: LiveSpanRegistry::default(),
            workspace_index: WorkspaceIndex::default(),
            worker,
            pending_jobs: HashMap::new(),
            check_options: CheckOptions::default(),
            inlay_hints_enabled: true,
            docs_base_url: None,
            supports_related_info: false,
            supports_dynamic_file_watchers: false,
            supports_hierarchical_document_symbols: true,
            initialized: false,
            shutdown_requested: false,
            should_exit: false,
        }
    }

    pub(crate) fn has_pending_checks(&self) -> bool {
        !self.pending_jobs.is_empty()
    }

    pub(crate) fn drain_completed_checks(&mut self) -> io::Result<()> {
        while let Ok(output) = self.worker.try_recv() {
            self.apply_check_output(output)?;
        }
        Ok(())
    }

    pub(crate) fn drain_all_pending_checks(&mut self) -> io::Result<()> {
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

    pub(crate) fn prepare_for_message(
        &mut self,
        msg: &Message,
        rx: &mpsc::Receiver<IncomingMessage>,
        queue: &mut VecDeque<IncomingMessage>,
    ) -> io::Result<bool> {
        self.drain_completed_checks()?;
        if self.pending_jobs.is_empty() {
            return Ok(true);
        }

        match msg {
            Message::Response(_) => Ok(true),
            Message::Notification(notif) => match notif.method.as_str() {
                Cancel::METHOD | Exit::METHOD => Ok(true),
                DidChangeTextDocument::METHOD => {
                    let target = notif
                        .params
                        .pointer("/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(lsp_uri_to_path)
                        .map(|p| self.canonical_key(&p));
                    let only_same_file_pending = target.as_ref().is_some_and(|k| {
                        self.pending_jobs.len() == 1 && self.pending_jobs.contains_key(k)
                    });
                    if !only_same_file_pending {
                        self.drain_all_pending_checks()?;
                    }
                    Ok(true)
                }
                DidOpenTextDocument::METHOD
                | DidCloseTextDocument::METHOD
                | DidSaveTextDocument::METHOD
                | DidChangeWatchedFiles::METHOD => {
                    self.drain_all_pending_checks()?;
                    Ok(true)
                }
                _ => Ok(true),
            },
            Message::Request(req) => match req.method.as_str() {
                WorkspaceSymbolRequest::METHOD => Ok(true),
                Shutdown::METHOD => {
                    self.drain_all_pending_checks()?;
                    Ok(true)
                }
                DocumentSymbolRequest::METHOD
                | GotoDefinition::METHOD
                | HoverRequest::METHOD
                | Completion::METHOD
                | DocumentHighlightRequest::METHOD
                | PrepareRenameRequest::METHOD
                | InlayHintRequest::METHOD
                | SignatureHelpRequest::METHOD
                | References::METHOD
                | Rename::METHOD => {
                    let target_key =
                        if matches!(req.method.as_str(), References::METHOD | Rename::METHOD) {
                            None
                        } else {
                            req.params
                                .pointer("/textDocument/uri")
                                .and_then(Value::as_str)
                                .and_then(lsp_uri_to_path)
                                .map(|p| self.canonical_key(&p))
                        };
                    self.wait_for_pending_check(target_key.as_deref(), &req.id, rx, queue)
                }
                _ => Ok(true),
            },
        }
    }

    fn wait_for_pending_check(
        &mut self,
        target_key: Option<&Path>,
        req_id: &RequestId,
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
            if consume_pending_cancel(queue, req_id) {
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

    pub(crate) fn register_program_live_spans(
        &mut self,
        program: &LoadedProgram,
    ) -> HashMap<FileId, u64> {
        program
            .files
            .values()
            .map(|unit| {
                let canon = self.canonical_key(&unit.path);
                let ver = self.live_spans.register_file_ast(
                    &canon,
                    unit.file_id,
                    unit.content_hash,
                    &unit.ast,
                );
                (unit.file_id, ver)
            })
            .collect()
    }

    pub(crate) fn canonical_key(&self, path: &Path) -> PathBuf {
        canonical_key_with_provider(&self.provider, path)
    }

    pub(crate) fn ensure_checked_uri(&mut self, uri: &str) -> Option<PathBuf> {
        let path = lsp_uri_to_path(uri)?;
        self.ensure_checked(&path)
    }

    pub(crate) fn checked_doc(&self, key: &Path) -> Option<(&CachedFileCheck, &SourceFile)> {
        let cached = self.cached_checks.get(key)?;
        let file = self.workspace.source_db().get(cached.file_id)?;
        Some((cached, file))
    }

    pub(crate) fn uri_for_source_file(&self, file: &SourceFile) -> String {
        file.path
            .as_deref()
            .map(|p| self.uri_for_path(p))
            .unwrap_or_else(|| path_to_uri(Path::new(&file.name)))
    }

    pub(crate) fn prune_live_span_versions(&mut self) {
        if !self.pending_jobs.is_empty() {
            return;
        }
        let active: HashSet<(FileId, u64)> = self
            .cached_checks
            .values()
            .flat_map(|c| c.dep_versions.iter().map(|(&f, &v)| (f, v)))
            .collect();
        self.live_spans.retain_versions(&active);
    }

    pub(crate) fn uri_for_path(&self, path: &Path) -> String {
        if let Some(uri) = self.open_docs.get(path) {
            return uri.clone();
        }
        let key = self.canonical_key(path);
        self.open_docs
            .get(&key)
            .cloned()
            .unwrap_or_else(|| path_to_uri(path))
    }

    pub(crate) fn file_id_to_canonical_path(
        &self,
        file_id: FileId,
        program: &LoadedProgram,
    ) -> Option<PathBuf> {
        if let Some(unit) = program.files.get(&file_id) {
            return Some(self.canonical_key(&unit.path));
        }
        self.workspace
            .source_db()
            .get(file_id)
            .and_then(|f| f.path.as_deref())
            .map(|p| self.canonical_key(p))
    }

    pub(crate) fn send_request<T: Serialize>(
        &mut self,
        id: RequestId,
        method: &str,
        params: T,
    ) -> io::Result<()> {
        Message::from(Request::new(id, method.to_string(), params)).write(&mut self.writer)
    }

    pub(crate) fn send_response<T: Serialize>(&mut self, id: RequestId, result: T) -> io::Result<()> {
        Message::from(Response::new_ok(id, result)).write(&mut self.writer)
    }

    pub(crate) fn send_error(
        &mut self,
        id: RequestId,
        code: ErrorCode,
        message: impl Into<String>,
    ) -> io::Result<()> {
        Message::from(Response::new_err(id, code as i32, message.into())).write(&mut self.writer)
    }

    pub(crate) fn send_notification<T: Serialize>(
        &mut self,
        method: &str,
        params: T,
    ) -> io::Result<()> {
        Message::from(Notification::new(method.to_string(), params)).write(&mut self.writer)
    }

    pub(crate) fn handle_message(&mut self, msg: Message) -> io::Result<()> {
        match msg {
            Message::Response(_) => Ok(()),
            Message::Notification(notif) => self.handle_notification(notif),
            Message::Request(req) => self.handle_request(req),
        }
    }

    fn handle_notification(&mut self, notif: Notification) -> io::Result<()> {
        if notif.method == Exit::METHOD {
            self.should_exit = true;
            return Ok(());
        }
        if !self.initialized || self.shutdown_requested {
            return Ok(());
        }

        match notif.method.as_str() {
            Initialized::METHOD => {
                if self.supports_dynamic_file_watchers {
                    let opts = DidChangeWatchedFilesRegistrationOptions {
                        watchers: vec![
                            FileSystemWatcher {
                                glob_pattern: GlobPattern::String("**/*.neo".to_string()),
                                kind: None,
                            },
                            FileSystemWatcher {
                                glob_pattern: GlobPattern::String("**/neo.toml".to_string()),
                                kind: None,
                            },
                        ],
                    };
                    self.send_request(
                        RequestId::from("neo-register-watchers".to_string()),
                        RegisterCapability::METHOD,
                        RegistrationParams {
                            registrations: vec![Registration {
                                id: "neo-file-watchers".to_string(),
                                method: DidChangeWatchedFiles::METHOD.to_string(),
                                register_options: Some(serde_json::to_value(opts).unwrap()),
                            }],
                        },
                    )?;
                }
            }
            Cancel::METHOD => {}
            DidOpenTextDocument::METHOD => {
                // Accept both RFC 3986 URIs and raw unencoded UTF-8 URIs from clients.
                if let (Some(uri), Some(text)) = (
                    notif.params.pointer("/textDocument/uri").and_then(Value::as_str),
                    notif.params.pointer("/textDocument/text").and_then(Value::as_str),
                ) {
                    self.handle_did_open_raw(uri.to_string(), text.to_string())?;
                }
            }
            DidChangeTextDocument::METHOD => {
                if let Ok(p) = serde_json::from_value(notif.params) {
                    self.handle_did_change(p)?;
                }
            }
            DidCloseTextDocument::METHOD => {
                if let Ok(p) = serde_json::from_value(notif.params) {
                    self.handle_did_close(p)?;
                }
            }
            DidSaveTextDocument::METHOD => {
                if let Ok(p) = serde_json::from_value(notif.params) {
                    self.handle_did_save(p)?;
                }
            }
            DidChangeWatchedFiles::METHOD => {
                if let Ok(p) = serde_json::from_value(notif.params) {
                    self.handle_did_change_watched_files(p)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_request(&mut self, req: Request) -> io::Result<()> {
        if !self.initialized && req.method != Initialize::METHOD {
            return self.send_error(
                req.id,
                ErrorCode::ServerNotInitialized,
                "server not initialized",
            );
        }
        if self.shutdown_requested {
            return self.send_error(req.id, ErrorCode::InvalidRequest, "server is shutting down");
        }

        let Request { id, method, params } = req;
        match method.as_str() {
            Initialize::METHOD => {
                let init_params = serde_json::from_value::<InitializeParams>(params)
                    .unwrap_or_default();
                let res = self.handle_initialize(init_params);
                self.send_response(id, res)
            }
            Shutdown::METHOD => {
                self.shutdown_requested = true;
                self.send_response(id, Value::Null)
            }
            DocumentSymbolRequest::METHOD => match serde_json::from_value(params) {
                Ok(p) => {
                    let res = self.handle_document_symbol(p);
                    self.send_response(id, res)
                }
                Err(_) => self.send_response(id, Vec::<Value>::new()),
            },
            GotoDefinition::METHOD => {
                let res = serde_json::from_value(params)
                    .ok()
                    .and_then(|p| self.handle_definition(p));
                self.send_response(id, res)
            }
            HoverRequest::METHOD => {
                let res = serde_json::from_value(params)
                    .ok()
                    .and_then(|p| self.handle_hover(p));
                self.send_response(id, res)
            }
            References::METHOD => {
                let res = serde_json::from_value(params)
                    .map(|p| self.handle_references(p))
                    .unwrap_or_default();
                self.send_response(id, res)
            }
            Completion::METHOD => {
                let res = serde_json::from_value(params)
                    .map(|p| self.handle_completion(p))
                    .unwrap_or_default();
                self.send_response(id, res)
            }
            DocumentHighlightRequest::METHOD => {
                let res = serde_json::from_value(params)
                    .map(|p| self.handle_document_highlight(p))
                    .unwrap_or_default();
                self.send_response(id, res)
            }
            PrepareRenameRequest::METHOD => {
                let res = serde_json::from_value(params)
                    .ok()
                    .and_then(|p| self.handle_prepare_rename(p));
                self.send_response(id, res)
            }
            Rename::METHOD => {
                if params.get("newName").and_then(Value::as_str).is_none() {
                    return self.send_error(
                        id,
                        ErrorCode::InvalidParams,
                        "missing `newName` parameter",
                    );
                }
                match serde_json::from_value(params) {
                    Ok(p) => match self.handle_rename(p) {
                        Ok(res) => self.send_response(id, res),
                        Err(msg) => self.send_error(id, ErrorCode::InvalidParams, msg),
                    },
                    Err(_) => self.send_response(id, Value::Null),
                }
            }
            WorkspaceSymbolRequest::METHOD => {
                let p = serde_json::from_value(params).unwrap_or_else(|_| {
                    serde_json::from_value(json!({ "query": "" })).unwrap()
                });
                let res = self.handle_workspace_symbol(p);
                self.send_response(id, res)
            }
            InlayHintRequest::METHOD => {
                let res = serde_json::from_value(params)
                    .map(|p| self.handle_inlay_hint(p))
                    .unwrap_or_default();
                self.send_response(id, res)
            }
            SignatureHelpRequest::METHOD => {
                let res = serde_json::from_value(params)
                    .ok()
                    .and_then(|p| self.handle_signature_help(p));
                self.send_response(id, res)
            }
            _ => self.send_error(id, ErrorCode::MethodNotFound, format!("method not found: {method}")),
        }
    }

    #[allow(deprecated)]
    fn handle_initialize(&mut self, params: InitializeParams) -> InitializeResult {
        self.initialized = true;

        let td = params.capabilities.text_document.as_ref();
        self.supports_related_info = td
            .and_then(|t| t.publish_diagnostics.as_ref())
            .and_then(|pd| pd.related_information)
            .unwrap_or(false);
        self.supports_dynamic_file_watchers = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files)
            .and_then(|wf| wf.dynamic_registration)
            .unwrap_or(false);
        self.supports_hierarchical_document_symbols = td
            .and_then(|t| t.document_symbol.as_ref())
            .and_then(|ds| ds.hierarchical_document_symbol_support)
            .unwrap_or(true);

        self.workspace_roots.clear();
        self.workspace_index.mark_roots_dirty();
        if let Some(folders) = params.workspace_folders {
            for folder in folders {
                if let Some(p) = uri_to_path(folder.uri.as_str()) {
                    self.workspace_roots.push(p);
                }
            }
        }
        if self.workspace_roots.is_empty() {
            if let Some(uri) = params.root_uri.as_ref()
                && let Some(p) = uri_to_path(uri.as_str())
            {
                self.workspace_roots.push(p);
            } else if let Some(rp) = params.root_path
                && !rp.is_empty()
            {
                self.workspace_roots.push(PathBuf::from(rp));
            }
        }

        if let Some(init_opts) = params.initialization_options.as_ref().and_then(Value::as_object) {
            if let Some(ms) = init_opts.get("z3TimeoutMs").and_then(Value::as_u64) {
                self.check_options.z3_timeout_ms = u32::try_from(ms).unwrap_or(u32::MAX).max(50);
            }
            if let Some(rlimit) = init_opts.get("z3Rlimit").and_then(Value::as_u64) {
                self.check_options.z3_rlimit =
                    Some(u32::try_from(rlimit).unwrap_or(u32::MAX).max(1));
            }
            if let Some(hints) = init_opts.get("inlayHints").and_then(Value::as_bool) {
                self.inlay_hints_enabled = hints;
            }
            if let Some(base) = init_opts.get("docsBaseUrl").and_then(Value::as_str) {
                let trimmed = base.trim().trim_end_matches('/');
                if !trimmed.is_empty() {
                    self.docs_base_url = Some(trimmed.to_string());
                }
            }
        }

        InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                definition_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                references_provider: Some(OneOf::Left(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                inlay_hint_provider: Some(OneOf::Left(true)),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".into(), ",".into()]),
                    ..Default::default()
                }),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".into(), ":".into()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: SERVER_NAME.to_string(),
                version: Some(SERVER_VERSION.to_string()),
            }),
        }
    }
}

pub(crate) fn canonical_key_with_provider<P: SourceProvider>(
    provider: &OverlaySourceProvider<P>,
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

pub(crate) fn build_cached_check(
    config: &ProjectConfig,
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
