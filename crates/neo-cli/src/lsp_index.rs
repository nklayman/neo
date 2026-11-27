use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use neo_check::{CancelToken, CheckOptions, CheckedProgram, check_program_cancellable};
use neo_diag::{FileId, SourceFile, Span};
use neo_syntax::{ModuleIo, SourceFileAst, Stmt, TopLevelItem, parse_file};
use neo_workspace::{LoadedProgram, ProjectConfig};
use serde_json::{Value, json};

use crate::lsp::{path_to_uri, span_to_lsp_range};
use crate::lsp_features::discover_workspace_neo_files;

/// Canonical cross-edit identifier for a declaration or member inside a `.neo` file.
///
/// Used to remap stale `def_span`s cached inside dependents when Tier-2 `interface_hash`
/// caching skips re-checking a dependent after a body/comment edit shifts byte offsets in a
/// dependency file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SymbolKey {
    TopLevel {
        path: PathBuf,
        name: String,
    },
    Member {
        path: PathBuf,
        parent: String,
        member: String,
    },
}

/// Tracks versioned [`FileId`] snapshots and canonical [`SymbolKey`] spans for every parsed file
/// so cross-file references cached against older edits of a file (even when `SourceDb` reuses
/// the same [`FileId`]) always resolve to fresh byte offsets.
#[derive(Default)]
pub(crate) struct LiveSpanRegistry {
    file_versions: HashMap<FileId, (u64, u64)>, // file_id -> (version, content_hash)
    versioned_span_to_key: HashMap<(FileId, u64, usize, usize), SymbolKey>,
    live_key_to_span: HashMap<SymbolKey, Span>,
}

impl LiveSpanRegistry {
    /// Registers every top-level declaration and named member in `ast` as the current live
    /// spans for `path` (`file_id`), returning the monotonic version number for `file_id`.
    pub(crate) fn register_file_ast(
        &mut self,
        path: &Path,
        file_id: FileId,
        content_hash: u64,
        ast: &SourceFileAst,
    ) -> u64 {
        if let Some(&(ver, prev_hash)) = self.file_versions.get(&file_id)
            && prev_hash == content_hash
        {
            return ver;
        }
        let version = self
            .file_versions
            .get(&file_id)
            .map_or(1, |&(v, _)| v + 1);
        self.file_versions.insert(file_id, (version, content_hash));
        let path_buf = path.to_path_buf();

        for item in &ast.items {
            let parent_name = item.name().name.clone();
            let top_key = SymbolKey::TopLevel {
                path: path_buf.clone(),
                name: parent_name.clone(),
            };
            let top_span = item.name().span;
            self.versioned_span_to_key.insert(
                (top_span.file, version, top_span.start, top_span.end),
                top_key.clone(),
            );
            self.live_key_to_span.insert(top_key, top_span);

            match item {
                TopLevelItem::Enum(e) => {
                    for v in &e.variants {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &v.name.name,
                            v.name.span,
                        );
                    }
                }
                TopLevelItem::Struct(s) => {
                    for p in &s.params.params {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &p.name.name,
                            p.name.span,
                        );
                    }
                    for f in &s.fields {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &f.name.name,
                            f.name.span,
                        );
                    }
                    for g in &s.getters {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &g.name.name,
                            g.name.span,
                        );
                    }
                }
                TopLevelItem::Union(u) => {
                    for p in &u.params.params {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &p.name.name,
                            p.name.span,
                        );
                    }
                    for v in &u.variants {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &v.name.name,
                            v.name.span,
                        );
                    }
                }
                TopLevelItem::Interface(i) => {
                    for p in &i.params.params {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &p.name.name,
                            p.name.span,
                        );
                    }
                    for f in &i.fields {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &f.name.name,
                            f.name.span,
                        );
                    }
                }
                TopLevelItem::Module(m) => {
                    for p in &m.params.params {
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &p.name.name,
                            p.name.span,
                        );
                    }
                    for io in &m.io {
                        let ident = match io {
                            ModuleIo::Port { name, .. } | ModuleIo::Interface { name, .. } => name,
                        };
                        self.register_member(
                            &path_buf,
                            version,
                            &parent_name,
                            &ident.name,
                            ident.span,
                        );
                    }
                    for stmt in &m.body.stmts {
                        match stmt {
                            Stmt::LogicDecl { name, .. }
                            | Stmt::ModInst { name, .. }
                            | Stmt::Let { name, .. } => {
                                self.register_member(
                                    &path_buf,
                                    version,
                                    &parent_name,
                                    &name.name,
                                    name.span,
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        version
    }

    fn register_member(
        &mut self,
        path: &Path,
        version: u64,
        parent: &str,
        member: &str,
        span: Span,
    ) {
        let key = SymbolKey::Member {
            path: path.to_path_buf(),
            parent: parent.to_string(),
            member: member.to_string(),
        };
        self.versioned_span_to_key
            .insert((span.file, version, span.start, span.end), key.clone());
        self.live_key_to_span.insert(key, span);
    }

    /// Returns the current live version number for `file_id`.
    pub(crate) fn current_version(&self, file_id: FileId) -> Option<u64> {
        self.file_versions.get(&file_id).map(|&(v, _)| v)
    }

    /// Remaps `span` recorded at `dep_versions` to the latest live `Span` for the same canonical
    /// declaration/member. Returns `span` unchanged if it is already at the current version.
    pub(crate) fn resolve_live_span(
        &self,
        span: Span,
        dep_versions: &HashMap<FileId, u64>,
    ) -> Span {
        let Some(&recorded_ver) = dep_versions.get(&span.file) else {
            return span;
        };
        if self.current_version(span.file) == Some(recorded_ver) {
            return span;
        }
        if let Some(key) =
            self.versioned_span_to_key
                .get(&(span.file, recorded_ver, span.start, span.end))
            && let Some(&live_span) = self.live_key_to_span.get(key)
        {
            return live_span;
        }
        span
    }

    /// Returns `true` if `span`'s file in `dep_versions` is still at the current live version.
    pub(crate) fn is_version_live(
        &self,
        file_id: FileId,
        dep_versions: &HashMap<FileId, u64>,
    ) -> bool {
        match (dep_versions.get(&file_id), self.current_version(file_id)) {
            (Some(&rec), Some(cur)) => rec == cur,
            _ => true,
        }
    }

    /// Returns the canonical symbol name for a live `span`, if registered.
    pub(crate) fn symbol_name_for_live_span(&self, span: Span) -> Option<&str> {
        let cur = self.current_version(span.file)?;
        let key = self
            .versioned_span_to_key
            .get(&(span.file, cur, span.start, span.end))?;
        match key {
            SymbolKey::TopLevel { name, .. } => Some(name.as_str()),
            SymbolKey::Member { member, .. } => Some(member.as_str()),
        }
    }
}

/// A single cached workspace-level symbol entry for fast `workspace/symbol` queries.
#[derive(Debug, Clone)]
pub(crate) struct IndexedSymbol {
    pub(crate) name: String,
    pub(crate) name_lower: String,
    pub(crate) kind: u32,
    pub(crate) uri: String,
    pub(crate) range: Value,
}

#[derive(Debug, Clone)]
struct IndexedFile {
    content_hash: u64,
    text: String,
    has_imports: bool,
    symbols: Vec<IndexedSymbol>,
}

/// Persistent in-memory workspace symbol and file index covering both open and closed `.neo` files.
#[derive(Default)]
pub(crate) struct WorkspaceIndex {
    files: HashMap<PathBuf, IndexedFile>,
    roots_scanned: bool,
}

impl WorkspaceIndex {
    pub(crate) fn mark_roots_dirty(&mut self) {
        self.roots_scanned = false;
    }

    /// Ensures all `.neo` files under `roots` are indexed (skips disk walk if already scanned).
    pub(crate) fn ensure_scanned(
        &mut self,
        roots: &[PathBuf],
        open_docs: &HashMap<PathBuf, String>,
        overlay_texts: &HashMap<PathBuf, String>,
        canonicalize: impl Fn(&Path) -> PathBuf,
    ) {
        // Always keep open documents synchronized with their latest overlay text.
        for (key, uri) in open_docs {
            if let Some(text) = overlay_texts.get(key) {
                self.upsert_file(key.clone(), uri.clone(), text);
            }
        }

        if self.roots_scanned || roots.is_empty() {
            return;
        }

        let disk_files = discover_workspace_neo_files(roots);
        let mut live_keys: HashSet<PathBuf> = open_docs.keys().cloned().collect();
        for p in disk_files {
            let key = canonicalize(&p);
            live_keys.insert(key.clone());
            if open_docs.contains_key(&key) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&p) {
                let uri = path_to_uri(&p);
                self.upsert_file(key, uri, &text);
            }
        }
        self.files.retain(|k, _| live_keys.contains(k));
        self.roots_scanned = true;
    }

    /// Updates or inserts a single file into the index (no-op if content hash is unchanged).
    pub(crate) fn upsert_file(&mut self, key: PathBuf, uri: String, text: &str) {
        let content_hash = hash_str(text);
        if self
            .files
            .get(&key)
            .is_some_and(|existing| existing.content_hash == content_hash)
        {
            return;
        }

        let sf = SourceFile::new(
            FileId(0),
            key.to_string_lossy().into_owned(),
            Some(key.clone()),
            text.to_string(),
        );
        let parsed = parse_file(FileId(0), text);

        let has_imports = !parsed.ast.imports.is_empty();

        let mut symbols = Vec::with_capacity(parsed.ast.items.len());
        for item in &parsed.ast.items {
            let name = item.name().name.clone();
            let name_lower = name.to_ascii_lowercase();
            let kind = top_level_lsp_kind(item);
            let range = span_to_lsp_range(&sf, item.name().span);
            symbols.push(IndexedSymbol {
                name,
                name_lower,
                kind,
                uri: uri.clone(),
                range,
            });
        }

        self.files.insert(
            key,
            IndexedFile {
                content_hash,
                text: text.to_string(),
                has_imports,
                symbols,
            },
        );
    }

    /// Removes a deleted file from the workspace index.
    pub(crate) fn remove_file(&mut self, key: &Path) {
        self.files.remove(key);
    }

    /// Queries all indexed files in deterministic path order without disk I/O or re-parsing.
    pub(crate) fn query_symbols(&self, query_lower: &str, out: &mut Vec<Value>) {
        let mut keys: Vec<&PathBuf> = self.files.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(entry) = self.files.get(key) {
                for sym in &entry.symbols {
                    if query_lower.is_empty() || sym.name_lower.contains(query_lower) {
                        out.push(json!({
                            "name": sym.name,
                            "kind": sym.kind,
                            "location": {
                                "uri": sym.uri,
                                "range": sym.range,
                            },
                        }));
                    }
                }
            }
        }
    }

    /// Returns closed workspace `.neo` files that may reference a symbol declared in `target_path`.
    pub(crate) fn candidate_closed_files_for_references(
        &self,
        target_path: &Path,
        symbol_name: Option<&str>,
        open_docs: &HashMap<PathBuf, String>,
    ) -> Vec<PathBuf> {
        let mut candidates: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|(p, entry)| {
                *p != target_path
                    && !open_docs.contains_key(*p)
                    && entry.has_imports
                    && symbol_name.is_none_or(|name| entry.text.contains(name))
            })
            .map(|(p, _)| p.clone())
            .collect();
        candidates.sort();
        candidates
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn top_level_lsp_kind(item: &TopLevelItem) -> u32 {
    match item {
        TopLevelItem::Module(_) => 2,     // Module
        TopLevelItem::Struct(_) => 23,    // Struct
        TopLevelItem::Union(_) => 23,     // Struct
        TopLevelItem::Enum(_) => 10,      // Enum
        TopLevelItem::Interface(_) => 11, // Interface
    }
}

/// Background job submitted to [`CheckWorker`].
pub(crate) struct CheckJob {
    pub(crate) epoch: u64,
    pub(crate) key: PathBuf,
    pub(crate) config: ProjectConfig,
    pub(crate) program: LoadedProgram,
    pub(crate) check_options: CheckOptions,
    pub(crate) cancel: CancelToken,
}

/// Completed check result produced by [`CheckWorker`].
pub(crate) struct CheckOutput {
    pub(crate) epoch: u64,
    pub(crate) key: PathBuf,
    pub(crate) config: ProjectConfig,
    pub(crate) program: LoadedProgram,
    pub(crate) checked: Option<CheckedProgram>,
}

/// Dedicated background checker worker thread with per-file epoch superseding and mid-solve
/// `Z3_interrupt` cancellation.
///
/// Offloads Z3-backed checking off the LSP JSON-RPC dispatch thread so edits immediately interrupt
/// stale in-flight Z3 queries and requests can honor `$/cancelRequest`.
pub(crate) struct CheckWorker {
    job_tx: Option<mpsc::Sender<CheckJob>>,
    res_rx: mpsc::Receiver<CheckOutput>,
    latest_epochs: Arc<Mutex<HashMap<PathBuf, u64>>>,
    active_tokens: Arc<Mutex<HashMap<PathBuf, CancelToken>>>,
    next_epoch: AtomicU64,
    handle: Option<JoinHandle<()>>,
}

impl CheckWorker {
    pub(crate) fn spawn() -> Self {
        let (job_tx, job_rx) = mpsc::channel::<CheckJob>();
        let (res_tx, res_rx) = mpsc::channel::<CheckOutput>();
        let latest_epochs: Arc<Mutex<HashMap<PathBuf, u64>>> = Arc::new(Mutex::new(HashMap::new()));
        let active_tokens: Arc<Mutex<HashMap<PathBuf, CancelToken>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let worker_epochs = Arc::clone(&latest_epochs);

        let handle = thread::Builder::new()
            .name("neo-lsp-checker".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let is_current = !job.cancel.is_cancelled()
                        && worker_epochs
                            .lock()
                            .map(|m| m.get(&job.key).copied() == Some(job.epoch))
                            .unwrap_or(true);
                    let checked = if is_current {
                        check_program_cancellable(&job.program, &job.check_options, job.cancel)
                    } else {
                        None
                    };
                    if res_tx
                        .send(CheckOutput {
                            epoch: job.epoch,
                            key: job.key,
                            config: job.config,
                            program: job.program,
                            checked,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("spawn neo-lsp-checker worker thread");

        Self {
            job_tx: Some(job_tx),
            res_rx,
            latest_epochs,
            active_tokens,
            next_epoch: AtomicU64::new(1),
            handle: Some(handle),
        }
    }

    /// Submits a new check job for `key`, immediately cancelling any in-flight or queued check
    /// for the same file via its [`CancelToken`].
    pub(crate) fn submit(
        &self,
        key: PathBuf,
        config: ProjectConfig,
        program: LoadedProgram,
        check_options: CheckOptions,
    ) -> u64 {
        let epoch = self.next_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut map) = self.latest_epochs.lock() {
            map.insert(key.clone(), epoch);
        }
        let cancel = CancelToken::new();
        if let Ok(mut tokens) = self.active_tokens.lock()
            && let Some(prev) = tokens.insert(key.clone(), cancel.clone())
        {
            prev.cancel();
        }
        if let Some(ref tx) = self.job_tx {
            let _ = tx.send(CheckJob {
                epoch,
                key,
                config,
                program,
                check_options,
                cancel,
            });
        }
        epoch
    }

    /// Immediately cancels any queued or in-flight check for `key` (e.g. on `didClose`).
    pub(crate) fn cancel_file(&self, key: &Path) {
        let epoch = self.next_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut map) = self.latest_epochs.lock() {
            map.insert(key.to_path_buf(), epoch);
        }
        if let Ok(mut tokens) = self.active_tokens.lock()
            && let Some(prev) = tokens.remove(key)
        {
            prev.cancel();
        }
    }

    pub(crate) fn try_recv(&self) -> Result<CheckOutput, mpsc::TryRecvError> {
        self.res_rx.try_recv()
    }

    pub(crate) fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<CheckOutput, mpsc::RecvTimeoutError> {
        self.res_rx.recv_timeout(timeout)
    }

    pub(crate) fn recv(&self) -> Result<CheckOutput, mpsc::RecvError> {
        self.res_rx.recv()
    }
}

impl Drop for CheckWorker {
    fn drop(&mut self) {
        if let Ok(mut tokens) = self.active_tokens.lock() {
            for (_, tok) in tokens.drain() {
                tok.cancel();
            }
        }
        self.job_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
