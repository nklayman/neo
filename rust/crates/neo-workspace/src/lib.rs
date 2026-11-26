pub mod manifest;
pub mod resolve;
pub mod source;

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use neo_diag::{Diagnostic, FileId, SourceDb, Span};
use neo_syntax::{SourceFileAst, parse_file};

pub use manifest::{
    MANIFEST_FILE_NAME, ManifestError, ProjectConfig, ProjectManifest, discover_project,
};
pub use resolve::{ImportResolveError, resolve_import_path};
pub use source::{
    MemorySourceProvider, OverlaySourceProvider, PhysicalSourceProvider, SourceProvider,
    normalize_lexical_path,
};

/// A single parsed `.neo` file cached inside a [`Workspace`].
#[derive(Debug, Clone)]
pub struct ParsedUnit {
    pub file_id: FileId,
    pub path: PathBuf,
    pub content_hash: u64,
    pub ast: SourceFileAst,
    pub parse_diagnostics: Vec<Diagnostic>,
}

/// Complete module graph and pre-resolved imports for a loaded Neo program.
#[derive(Debug, Clone)]
pub struct LoadedProgram {
    pub entry_file: FileId,
    pub entry_path: PathBuf,
    pub root_dir: PathBuf,
    pub files: HashMap<FileId, Arc<ParsedUnit>>,
    pub file_paths: HashMap<PathBuf, FileId>,
    pub resolved_imports: HashMap<(FileId, usize), Result<FileId, Diagnostic>>,
    pub topo_order: Vec<FileId>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Top-level errors when initiating a workspace load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    EntryNotFound { path: PathBuf },
    EntryReadFailed { path: PathBuf },
    RootNotFound { path: PathBuf },
    NoEntryFile { project_dir: PathBuf },
    Manifest(ManifestError),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EntryNotFound { path } => {
                write!(f, "entry file `{}` does not exist", path.display())
            }
            Self::EntryReadFailed { path } => {
                write!(f, "failed to read entry file `{}`", path.display())
            }
            Self::RootNotFound { path } => {
                write!(
                    f,
                    "project root directory `{}` does not exist",
                    path.display()
                )
            }
            Self::NoEntryFile { project_dir } => {
                write!(
                    f,
                    "no entry file found in project `{}`",
                    project_dir.display()
                )
            }
            Self::Manifest(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}

impl From<ManifestError> for WorkspaceError {
    fn from(err: ManifestError) -> Self {
        Self::Manifest(err)
    }
}

/// Incremental workspace holding the [`SourceDb`], parsed file cache, and module dependency graph.
#[derive(Debug, Default)]
pub struct Workspace {
    source_db: SourceDb,
    parsed_cache: HashMap<PathBuf, Arc<ParsedUnit>>,
    forward_deps: HashMap<PathBuf, Vec<PathBuf>>,
    reverse_deps: HashMap<PathBuf, Vec<PathBuf>>,
}

struct ActiveFrame {
    path: PathBuf,
    outgoing_import_span: Option<Span>,
}

struct LoadState {
    canon_root: PathBuf,
    files: HashMap<FileId, Arc<ParsedUnit>>,
    file_paths: HashMap<PathBuf, FileId>,
    resolved_imports: HashMap<(FileId, usize), Result<FileId, Diagnostic>>,
    topo_order: Vec<FileId>,
    diagnostics: Vec<Diagnostic>,
    visited: HashSet<PathBuf>,
    active_stack: Vec<ActiveFrame>,
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a reference to the workspace [`SourceDb`] for diagnostic rendering.
    pub fn source_db(&self) -> &SourceDb {
        &self.source_db
    }

    /// Returns a mutable reference to the workspace [`SourceDb`].
    pub fn source_db_mut(&mut self) -> &mut SourceDb {
        &mut self.source_db
    }

    /// Returns the cached [`ParsedUnit`] for `path`, if currently cached.
    pub fn cached_unit(&self, path: &Path) -> Option<Arc<ParsedUnit>> {
        let key = self.resolve_known_path(path);
        self.parsed_cache.get(&key).cloned()
    }

    /// Returns the direct dependencies (imported files) of `path`.
    pub fn forward_deps(&self, path: &Path) -> &[PathBuf] {
        let key = self.resolve_known_path(path);
        self.forward_deps
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Returns the direct reverse dependents (files importing `path`).
    pub fn reverse_deps(&self, path: &Path) -> &[PathBuf] {
        let key = self.resolve_known_path(path);
        self.reverse_deps
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Invalidates the cached parse result for `path` so the next load reparses it.
    ///
    /// Dependency graph edges are preserved until the file is reloaded, allowing
    /// [`Workspace::affected_files`] to be queried before or after invalidation.
    pub fn invalidate(&mut self, path: &Path) {
        let key = self.resolve_known_path(path);
        self.parsed_cache.remove(&key);
    }

    /// Returns `changed` (if known in the workspace) followed by all transitive reverse
    /// dependents in deterministic breadth-first order, suitable for LSP live re-checking.
    pub fn affected_files(&self, changed: &Path) -> Vec<PathBuf> {
        let start = self.resolve_known_path(changed);
        if !self.is_known_exact(&start) {
            return Vec::new();
        }

        let mut result = Vec::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        visited.insert(start.clone());
        queue.push_back(start);

        while let Some(curr) = queue.pop_front() {
            result.push(curr.clone());
            if let Some(dependents) = self.reverse_deps.get(&curr) {
                for dep in dependents {
                    if visited.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }

        result
    }

    /// Discovers project configuration for `target` and loads the program.
    pub fn load_project(
        &mut self,
        target: &Path,
        provider: &dyn SourceProvider,
        root_override: Option<&Path>,
    ) -> Result<(ProjectConfig, LoadedProgram), WorkspaceError> {
        let config = discover_project(target, provider, root_override)?;
        let entry = config
            .entry_file
            .clone()
            .ok_or_else(|| WorkspaceError::NoEntryFile {
                project_dir: config.project_dir.clone(),
            })?;
        let program = self.load_program(&entry, &config.root_dir, provider)?;
        Ok((config, program))
    }

    /// Loads `entry_path` and recursively discovers, parses, and resolves all transitive imports.
    pub fn load_program(
        &mut self,
        entry_path: &Path,
        root_dir: &Path,
        provider: &dyn SourceProvider,
    ) -> Result<LoadedProgram, WorkspaceError> {
        let canon_root =
            provider
                .canonicalize(root_dir)
                .ok_or_else(|| WorkspaceError::RootNotFound {
                    path: root_dir.to_path_buf(),
                })?;

        let canon_entry =
            provider
                .canonicalize(entry_path)
                .ok_or_else(|| WorkspaceError::EntryNotFound {
                    path: entry_path.to_path_buf(),
                })?;
        if provider.is_dir(&canon_entry) {
            return Err(WorkspaceError::EntryNotFound {
                path: entry_path.to_path_buf(),
            });
        }

        let mut state = LoadState {
            canon_root: canon_root.clone(),
            files: HashMap::new(),
            file_paths: HashMap::new(),
            resolved_imports: HashMap::new(),
            topo_order: Vec::new(),
            diagnostics: Vec::new(),
            visited: HashSet::new(),
            active_stack: Vec::new(),
        };

        let entry_file = self.visit_file(&canon_entry, provider, &mut state, true)?;

        Ok(LoadedProgram {
            entry_file,
            entry_path: canon_entry,
            root_dir: canon_root,
            files: state.files,
            file_paths: state.file_paths,
            resolved_imports: state.resolved_imports,
            topo_order: state.topo_order,
            diagnostics: state.diagnostics,
        })
    }

    fn visit_file(
        &mut self,
        canon_path: &Path,
        provider: &dyn SourceProvider,
        state: &mut LoadState,
        is_entry: bool,
    ) -> Result<FileId, WorkspaceError> {
        let unit = match self.parse_or_cached(canon_path, &state.canon_root, provider) {
            Some(unit) => unit,
            None => {
                if is_entry {
                    return Err(WorkspaceError::EntryReadFailed {
                        path: canon_path.to_path_buf(),
                    });
                }
                return Err(WorkspaceError::EntryReadFailed {
                    path: canon_path.to_path_buf(),
                });
            }
        };

        let file_id = unit.file_id;
        state.files.insert(file_id, Arc::clone(&unit));
        state.file_paths.insert(canon_path.to_path_buf(), file_id);
        state.diagnostics.extend(unit.parse_diagnostics.clone());

        state.active_stack.push(ActiveFrame {
            path: canon_path.to_path_buf(),
            outgoing_import_span: None,
        });

        let mut direct_deps: Vec<PathBuf> = Vec::new();

        for (import_idx, import_decl) in unit.ast.imports.iter().enumerate() {
            let segments: Vec<String> = import_decl
                .module_path
                .iter()
                .map(|ident| ident.name.clone())
                .collect();
            let module_display = segments.join("::");

            match resolve_import_path(canon_path, &state.canon_root, &segments, provider) {
                Ok(target_path) => {
                    if !direct_deps.iter().any(|p| p == &target_path) {
                        direct_deps.push(target_path.clone());
                    }

                    if let Some(cycle_start) = state
                        .active_stack
                        .iter()
                        .position(|frame| frame.path == target_path)
                    {
                        let diag = build_circular_import_diagnostic(
                            &state.active_stack[cycle_start..],
                            &target_path,
                            import_decl.span,
                            &state.canon_root,
                        );
                        state
                            .resolved_imports
                            .insert((file_id, import_idx), Err(diag.clone()));
                        state.diagnostics.push(diag);
                        continue;
                    }

                    if state.visited.contains(&target_path) {
                        let target_id = state.file_paths[&target_path];
                        state
                            .resolved_imports
                            .insert((file_id, import_idx), Ok(target_id));
                        continue;
                    }

                    if let Some(top) = state.active_stack.last_mut() {
                        top.outgoing_import_span = Some(import_decl.span);
                    }

                    match self.visit_file(&target_path, provider, state, false) {
                        Ok(target_id) => {
                            state
                                .resolved_imports
                                .insert((file_id, import_idx), Ok(target_id));
                        }
                        Err(_) => {
                            let diag = Diagnostic::error(
                                "import_not_found",
                                import_decl.path_span,
                                format!(
                                    "failed to read module `{module_display}` at `{}`",
                                    format_relative_path(&target_path, &state.canon_root)
                                ),
                            );
                            state
                                .resolved_imports
                                .insert((file_id, import_idx), Err(diag.clone()));
                            state.diagnostics.push(diag);
                        }
                    }

                    if let Some(top) = state.active_stack.last_mut() {
                        top.outgoing_import_span = None;
                    }
                }
                Err(err) => {
                    let message =
                        format_import_resolve_error(&module_display, &err, &state.canon_root);
                    let diag =
                        Diagnostic::error("import_not_found", import_decl.path_span, message);
                    state
                        .resolved_imports
                        .insert((file_id, import_idx), Err(diag.clone()));
                    state.diagnostics.push(diag);
                }
            }
        }

        state.active_stack.pop();
        state.visited.insert(canon_path.to_path_buf());
        state.topo_order.push(file_id);
        self.update_deps(canon_path, direct_deps);

        Ok(file_id)
    }

    fn parse_or_cached(
        &mut self,
        canon_path: &Path,
        root_dir: &Path,
        provider: &dyn SourceProvider,
    ) -> Option<Arc<ParsedUnit>> {
        let text = provider.read_to_string(canon_path)?;
        let content_hash = hash_content(&text);

        if let Some(cached) = self.parsed_cache.get(canon_path)
            && cached.content_hash == content_hash
        {
            return Some(Arc::clone(cached));
        }

        let display_name = format_relative_path(canon_path, root_dir);
        let file_id =
            self.source_db
                .add_file(display_name, Some(canon_path.to_path_buf()), text.clone());
        let parsed = parse_file(file_id, &text);
        let unit = Arc::new(ParsedUnit {
            file_id,
            path: canon_path.to_path_buf(),
            content_hash,
            ast: parsed.ast,
            parse_diagnostics: parsed.diagnostics,
        });
        self.parsed_cache
            .insert(canon_path.to_path_buf(), Arc::clone(&unit));
        Some(unit)
    }

    fn update_deps(&mut self, importer: &Path, new_deps: Vec<PathBuf>) {
        if let Some(old_deps) = self
            .forward_deps
            .insert(importer.to_path_buf(), new_deps.clone())
        {
            for old_dep in old_deps {
                if let Some(rev) = self.reverse_deps.get_mut(&old_dep) {
                    rev.retain(|p| p != importer);
                }
            }
        }
        for dep in new_deps {
            let rev = self.reverse_deps.entry(dep).or_default();
            if !rev.iter().any(|p| p == importer) {
                rev.push(importer.to_path_buf());
            }
        }
    }

    fn is_known_exact(&self, path: &Path) -> bool {
        self.parsed_cache.contains_key(path)
            || self.forward_deps.contains_key(path)
            || self.reverse_deps.contains_key(path)
    }

    fn resolve_known_path(&self, path: &Path) -> PathBuf {
        if self.is_known_exact(path) {
            return path.to_path_buf();
        }
        let norm = normalize_lexical_path(path);
        if self.is_known_exact(&norm) {
            return norm;
        }
        if let Ok(canon) = std::fs::canonicalize(path)
            && self.is_known_exact(&canon)
        {
            return canon;
        }
        norm
    }
}

fn hash_content(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Formats `path` relative to `root_dir` using forward slashes, falling back to `path.display()`.
pub fn format_relative_path(path: &Path, root_dir: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(root_dir) {
        let parts: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("/");
        }
    }
    path.display().to_string()
}

fn build_circular_import_diagnostic(
    cycle_frames: &[ActiveFrame],
    closing_target: &Path,
    closing_span: Span,
    root_dir: &Path,
) -> Diagnostic {
    let mut chain: Vec<String> = cycle_frames
        .iter()
        .map(|f| format_relative_path(&f.path, root_dir))
        .collect();
    let target_rel = format_relative_path(closing_target, root_dir);
    chain.push(target_rel.clone());

    let mut diag = Diagnostic::error(
        "circular_import",
        closing_span,
        format!("circular import detected: {}", chain.join(" -> ")),
    );

    if cycle_frames.len() == 1 {
        // Self-import (`a.neo -> a.neo`).
        diag = diag.with_related(
            closing_span,
            format!("`{target_rel}` imports itself here"),
        );
    } else {
        for window in cycle_frames.windows(2) {
            let from = &window[0];
            let to = &window[1];
            if let Some(span) = from.outgoing_import_span {
                let from_rel = format_relative_path(&from.path, root_dir);
                let to_rel = format_relative_path(&to.path, root_dir);
                diag = diag.with_related(span, format!("`{from_rel}` imports `{to_rel}` here"));
            }
        }
    }

    diag
}

fn format_import_resolve_error(
    module_display: &str,
    err: &ImportResolveError,
    root_dir: &Path,
) -> String {
    match err {
        ImportResolveError::EmptyPath => {
            format!("invalid import path `{module_display}`: missing module name")
        }
        ImportResolveError::InvalidSegment { segment } => {
            format!("invalid segment `{segment}` in import path `{module_display}`")
        }
        ImportResolveError::EscapesRoot { .. } => {
            format!("import path `{module_display}` escapes project root")
        }
        ImportResolveError::InvalidBase { message } => {
            format!("cannot resolve import `{module_display}`: {message}")
        }
        ImportResolveError::NotFound { path } => {
            format!(
                "cannot find module `{module_display}` (expected `{}`)",
                format_relative_path(path, root_dir)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    // -------------------------------------------------------------------------
    // 1. neo.toml discovery & manifest validation
    // -------------------------------------------------------------------------

    #[test]
    fn manifest_discovery_default_src_and_main() {
        let provider = MemorySourceProvider::new()
            .with_file("/proj/neo.toml", "[project]\n")
            .with_file("/proj/src/main.neo", "pub enum E { A = 0 }\n")
            .with_file("/proj/src/sub/mod.neo", "pub enum M { X = 0 }\n");

        // Discovering from project directory
        let cfg = discover_project(Path::new("/proj"), &provider, None).unwrap();
        assert_eq!(cfg.project_dir, PathBuf::from("/proj"));
        assert_eq!(cfg.manifest_path, Some(PathBuf::from("/proj/neo.toml")));
        assert_eq!(cfg.root_dir, PathBuf::from("/proj/src"));
        assert_eq!(cfg.entry_file, Some(PathBuf::from("/proj/src/main.neo")));

        // Discovering from nested source file walks upward to neo.toml
        let cfg_nested =
            discover_project(Path::new("/proj/src/sub/mod.neo"), &provider, None).unwrap();
        assert_eq!(cfg_nested.project_dir, PathBuf::from("/proj"));
        assert_eq!(
            cfg_nested.manifest_path,
            Some(PathBuf::from("/proj/neo.toml"))
        );
        assert_eq!(cfg_nested.root_dir, PathBuf::from("/proj/src"));
        assert_eq!(
            cfg_nested.entry_file,
            Some(PathBuf::from("/proj/src/sub/mod.neo"))
        );
    }

    #[test]
    fn manifest_discovery_custom_root_entry_and_root_override() {
        let provider = MemorySourceProvider::new()
            .with_file(
                "/proj/neo.toml",
                "[project]\nroot = \"hdl\"\nentry = \"hdl/top.neo\"\n",
            )
            .with_file("/proj/hdl/top.neo", "pub enum T { A = 0 }\n")
            .with_file("/proj/alt/main.neo", "pub enum A { A = 0 }\n");

        let cfg = discover_project(Path::new("/proj"), &provider, None).unwrap();
        assert_eq!(cfg.root_dir, PathBuf::from("/proj/hdl"));
        assert_eq!(cfg.entry_file, Some(PathBuf::from("/proj/hdl/top.neo")));

        // `--root` override replaces root_dir
        let cfg_override =
            discover_project(Path::new("/proj"), &provider, Some(Path::new("/proj/alt"))).unwrap();
        assert_eq!(cfg_override.root_dir, PathBuf::from("/proj/alt"));
        assert_eq!(
            cfg_override.entry_file,
            Some(PathBuf::from("/proj/hdl/top.neo"))
        );
    }

    #[test]
    fn manifest_discovery_without_manifest_defaults_to_parent_or_dir() {
        let provider = MemorySourceProvider::new()
            .with_file("/standalone/foo.neo", "pub enum F { A = 0 }\n")
            .with_file("/dir_only/main.neo", "pub enum M { A = 0 }\n");

        let cfg_file =
            discover_project(Path::new("/standalone/foo.neo"), &provider, None).unwrap();
        assert_eq!(cfg_file.manifest_path, None);
        assert_eq!(cfg_file.root_dir, PathBuf::from("/standalone"));
        assert_eq!(
            cfg_file.entry_file,
            Some(PathBuf::from("/standalone/foo.neo"))
        );

        let cfg_dir = discover_project(Path::new("/dir_only"), &provider, None).unwrap();
        assert_eq!(cfg_dir.manifest_path, None);
        assert_eq!(cfg_dir.root_dir, PathBuf::from("/dir_only"));
        assert_eq!(
            cfg_dir.entry_file,
            Some(PathBuf::from("/dir_only/main.neo"))
        );
    }

    #[test]
    fn manifest_rejects_malformed_toml_and_top_level_keys() {
        let provider_malformed = MemorySourceProvider::new()
            .with_file("/bad1/neo.toml", "[project\nroot = \"src\"\n")
            .with_file("/bad1/src/main.neo", "");
        let err1 = discover_project(Path::new("/bad1"), &provider_malformed, None).unwrap_err();
        assert!(matches!(err1, ManifestError::ParseError { .. }));

        let provider_top_root = MemorySourceProvider::new()
            .with_file("/bad2/neo.toml", "root = \"src\"\n")
            .with_file("/bad2/src/main.neo", "");
        let err2 = discover_project(Path::new("/bad2"), &provider_top_root, None).unwrap_err();
        assert!(matches!(err2, ManifestError::InvalidSchema { .. }));
        assert!(err2.to_string().contains("root"));

        let provider_top_entry = MemorySourceProvider::new()
            .with_file("/bad3/neo.toml", "entry = \"src/main.neo\"\n")
            .with_file("/bad3/src/main.neo", "");
        let err3 = discover_project(Path::new("/bad3"), &provider_top_entry, None).unwrap_err();
        assert!(matches!(err3, ManifestError::InvalidSchema { .. }));
        assert!(err3.to_string().contains("entry"));
    }

    // -------------------------------------------------------------------------
    // 2. Module-path resolution (self::, super::, root-relative, escapes)
    // -------------------------------------------------------------------------

    #[test]
    fn resolve_self_super_and_root_relative_paths() {
        let provider = MemorySourceProvider::new()
            .with_file("/proj/src/types.neo", "")
            .with_file("/proj/src/a/b/cur.neo", "")
            .with_file("/proj/src/a/b/sibling.neo", "")
            .with_file("/proj/src/a/parent_mod.neo", "")
            .with_file("/proj/outside.neo", "")
            .with_file("/proj2/src/types.neo", "");

        let cur = Path::new("/proj/src/a/b/cur.neo");
        let root = Path::new("/proj/src");

        // self::sibling
        assert_eq!(
            resolve_import_path(cur, root, &segs(&["self", "sibling"]), &provider).unwrap(),
            PathBuf::from("/proj/src/a/b/sibling.neo")
        );

        // super::parent_mod
        assert_eq!(
            resolve_import_path(cur, root, &segs(&["super", "parent_mod"]), &provider).unwrap(),
            PathBuf::from("/proj/src/a/parent_mod.neo")
        );

        // super::super::types
        assert_eq!(
            resolve_import_path(cur, root, &segs(&["super", "super", "types"]), &provider).unwrap(),
            PathBuf::from("/proj/src/types.neo")
        );

        // root-relative: a::b::sibling
        assert_eq!(
            resolve_import_path(cur, root, &segs(&["a", "b", "sibling"]), &provider).unwrap(),
            PathBuf::from("/proj/src/a/b/sibling.neo")
        );

        // Escaping root via too many `super::`
        let esc = resolve_import_path(
            cur,
            root,
            &segs(&["super", "super", "super", "outside"]),
            &provider,
        )
        .unwrap_err();
        assert!(matches!(esc, ImportResolveError::EscapesRoot { .. }));

        // Prefix-collision trap: `/proj2` must NOT match `/proj`
        let prefix_esc = resolve_import_path(
            Path::new("/proj/src/types.neo"),
            Path::new("/proj"),
            &segs(&["super", "super", "proj2", "src", "types"]),
            &provider,
        )
        .unwrap_err();
        assert!(matches!(prefix_esc, ImportResolveError::EscapesRoot { .. }));

        // Invalid segments & empty remaining
        assert!(matches!(
            resolve_import_path(cur, root, &segs(&["self"]), &provider),
            Err(ImportResolveError::EmptyPath)
        ));
        assert!(matches!(
            resolve_import_path(cur, root, &segs(&["super"]), &provider),
            Err(ImportResolveError::EmptyPath)
        ));
        for bad in ["self", "super", ".", "..", "", "a/b", "a\\b"] {
            assert!(matches!(
                resolve_import_path(cur, root, &segs(&["self", bad]), &provider),
                Err(ImportResolveError::InvalidSegment { .. })
            ));
        }
    }

    // -------------------------------------------------------------------------
    // 3. Diamond imports, circular & self imports
    // -------------------------------------------------------------------------

    #[test]
    fn diamond_imports_loaded_once_in_topological_order() {
        let provider = MemorySourceProvider::new()
            .with_file(
                "/proj/src/main.neo",
                "import left::L;\nimport right::R;\npub enum Top { T = 0 }\n",
            )
            .with_file(
                "/proj/src/left.neo",
                "import base::B;\npub enum L { L = 0 }\n",
            )
            .with_file(
                "/proj/src/right.neo",
                "import base::B;\npub enum R { R = 0 }\n",
            )
            .with_file("/proj/src/base.neo", "pub enum B { B = 0 }\n");

        let mut ws = Workspace::new();
        let prog = ws
            .load_program(
                Path::new("/proj/src/main.neo"),
                Path::new("/proj/src"),
                &provider,
            )
            .unwrap();

        assert!(prog.diagnostics.is_empty(), "{:?}", prog.diagnostics);
        assert_eq!(prog.files.len(), 4);
        assert_eq!(prog.topo_order.len(), 4);

        let base_id = prog.file_paths[Path::new("/proj/src/base.neo")];
        let left_id = prog.file_paths[Path::new("/proj/src/left.neo")];
        let right_id = prog.file_paths[Path::new("/proj/src/right.neo")];
        let main_id = prog.file_paths[Path::new("/proj/src/main.neo")];

        let pos = |id| prog.topo_order.iter().position(|&x| x == id).unwrap();
        assert!(pos(base_id) < pos(left_id));
        assert!(pos(base_id) < pos(right_id));
        assert!(pos(left_id) < pos(main_id));
        assert!(pos(right_id) < pos(main_id));

        assert_eq!(prog.resolved_imports[&(main_id, 0)], Ok(left_id));
        assert_eq!(prog.resolved_imports[&(main_id, 1)], Ok(right_id));
        assert_eq!(prog.resolved_imports[&(left_id, 0)], Ok(base_id));
        assert_eq!(prog.resolved_imports[&(right_id, 0)], Ok(base_id));
    }

    #[test]
    fn circular_and_self_imports_emit_structured_diagnostics_with_relative_paths() {
        // Multi-file cycle: a.neo -> sub/b.neo -> a.neo
        let provider = MemorySourceProvider::new()
            .with_file("/proj/src/a.neo", "import sub::b::B;\npub enum A { A = 0 }\n")
            .with_file("/proj/src/sub/b.neo", "import a::A;\npub enum B { B = 0 }\n");

        let mut ws = Workspace::new();
        let prog = ws
            .load_program(
                Path::new("/proj/src/a.neo"),
                Path::new("/proj/src"),
                &provider,
            )
            .unwrap();

        let circ: Vec<&Diagnostic> = prog
            .diagnostics
            .iter()
            .filter(|d| d.code == "circular_import")
            .collect();
        assert_eq!(circ.len(), 1);
        assert!(
            circ[0].message.contains("a.neo -> sub/b.neo -> a.neo"),
            "unexpected message: {}",
            circ[0].message
        );
        assert_eq!(circ[0].related.len(), 1);
        assert!(circ[0].related[0].message.contains("a.neo"));
        assert!(circ[0].related[0].message.contains("sub/b.neo"));

        // Verify resolved_imports recorded the Err(diag) for the back-edge
        let b_id = prog.file_paths[Path::new("/proj/src/sub/b.neo")];
        assert!(prog.resolved_imports[&(b_id, 0)].is_err());

        // Self-import: solo.neo -> solo.neo
        let self_provider = MemorySourceProvider::new().with_file(
            "/proj/src/solo.neo",
            "import solo::S;\npub enum S { S = 0 }\n",
        );
        let mut ws2 = Workspace::new();
        let prog2 = ws2
            .load_program(
                Path::new("/proj/src/solo.neo"),
                Path::new("/proj/src"),
                &self_provider,
            )
            .unwrap();
        let self_circ: Vec<&Diagnostic> = prog2
            .diagnostics
            .iter()
            .filter(|d| d.code == "circular_import")
            .collect();
        assert_eq!(self_circ.len(), 1);
        assert!(
            self_circ[0].message.contains("solo.neo -> solo.neo"),
            "unexpected message: {}",
            self_circ[0].message
        );
        assert!(!self_circ[0].related.is_empty());
    }

    #[test]
    fn missing_import_emits_import_not_found_diagnostic() {
        let provider = MemorySourceProvider::new()
            .with_file("/proj/src/main.neo", "import missing::Foo;\n");
        let mut ws = Workspace::new();
        let prog = ws
            .load_program(
                Path::new("/proj/src/main.neo"),
                Path::new("/proj/src"),
                &provider,
            )
            .unwrap();

        assert_eq!(prog.diagnostics.len(), 1);
        assert_eq!(prog.diagnostics[0].code, "import_not_found");
        assert!(prog.resolved_imports[&(prog.entry_file, 0)].is_err());
    }

    // -------------------------------------------------------------------------
    // 4. OverlaySourceProvider, incremental cache, invalidate & affected_files
    // -------------------------------------------------------------------------

    #[test]
    fn overlay_live_override_cache_invalidation_and_affected_files() {
        let base = MemorySourceProvider::new()
            .with_file(
                "/proj/src/main.neo",
                "import mid::M;\npub enum Top { T = 0 }\n",
            )
            .with_file(
                "/proj/src/mid.neo",
                "import leaf::L;\npub enum M { M = 0 }\n",
            )
            .with_file("/proj/src/leaf.neo", "pub enum L { L = 0 }\n");

        let mut overlay = OverlaySourceProvider::new(base);
        let mut ws = Workspace::new();

        let prog1 = ws
            .load_program(
                Path::new("/proj/src/main.neo"),
                Path::new("/proj/src"),
                &overlay,
            )
            .unwrap();
        assert!(prog1.diagnostics.is_empty());

        let leaf_id = prog1.file_paths[Path::new("/proj/src/leaf.neo")];
        let mid_id = prog1.file_paths[Path::new("/proj/src/mid.neo")];
        let main_id = prog1.file_paths[Path::new("/proj/src/main.neo")];

        // Transitive reverse dependents of leaf.neo
        let affected = ws.affected_files(Path::new("/proj/src/leaf.neo"));
        assert_eq!(
            affected,
            vec![
                PathBuf::from("/proj/src/leaf.neo"),
                PathBuf::from("/proj/src/mid.neo"),
                PathBuf::from("/proj/src/main.neo"),
            ]
        );

        // Apply live overlay on leaf.neo without touching base
        overlay.set_overlay("/proj/src/leaf.neo", "pub enum L { L = 1, L2 = 2 }\n");
        assert!(overlay.has_overlay("/proj/src/leaf.neo"));

        ws.invalidate(Path::new("/proj/src/leaf.neo"));
        // affected_files still works after invalidate!
        assert_eq!(
            ws.affected_files(Path::new("/proj/src/leaf.neo")).len(),
            3
        );

        let prog2 = ws
            .load_program(
                Path::new("/proj/src/main.neo"),
                Path::new("/proj/src"),
                &overlay,
            )
            .unwrap();
        assert!(prog2.diagnostics.is_empty());

        // leaf.neo was reparsed, while mid.neo and main.neo reused cached Arc<ParsedUnit>
        assert!(!Arc::ptr_eq(&prog1.files[&leaf_id], &prog2.files[&leaf_id]));
        assert!(Arc::ptr_eq(&prog1.files[&mid_id], &prog2.files[&mid_id]));
        assert!(Arc::ptr_eq(&prog1.files[&main_id], &prog2.files[&main_id]));

        // SourceDb reflects updated overlay text
        let leaf_source = ws.source_db().get(leaf_id).unwrap();
        assert!(leaf_source.text.contains("L2 = 2"));

        // Removing overlay restores base content on next load
        overlay.remove_overlay("/proj/src/leaf.neo");
        assert!(!overlay.has_overlay("/proj/src/leaf.neo"));
        let prog3 = ws
            .load_program(
                Path::new("/proj/src/main.neo"),
                Path::new("/proj/src"),
                &overlay,
            )
            .unwrap();
        assert!(!Arc::ptr_eq(&prog2.files[&leaf_id], &prog3.files[&leaf_id]));
        assert!(!ws.source_db().get(leaf_id).unwrap().text.contains("L2 = 2"));
    }

    // -------------------------------------------------------------------------
    // 5. Real project test: examples/simple/imports/src/main.neo
    // -------------------------------------------------------------------------

    #[test]
    fn loads_real_examples_simple_imports_project_with_zero_diagnostics() {
        let example_main = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../examples/simple/imports/src/main.neo");
        let provider = PhysicalSourceProvider::new();
        let mut ws = Workspace::new();

        let (config, prog) = ws.load_project(&example_main, &provider, None).unwrap();

        assert!(
            prog.diagnostics.is_empty(),
            "expected 0 diagnostics, got: {:?}",
            prog.diagnostics
        );
        assert!(config.manifest_path.is_some());
        assert_eq!(prog.files.len(), 4);
        assert_eq!(prog.topo_order.len(), 4);

        let types_path = config.root_dir.join("types.neo");
        let reexport_path = config.root_dir.join("reexport.neo");
        let adder_path = config.root_dir.join("alu/adder.neo");
        let main_path = config.root_dir.join("main.neo");

        let types_id = prog.file_paths[&types_path];
        let reexport_id = prog.file_paths[&reexport_path];
        let adder_id = prog.file_paths[&adder_path];
        let main_id = prog.file_paths[&main_path];

        let pos = |id| prog.topo_order.iter().position(|&x| x == id).unwrap();
        assert!(pos(types_id) < pos(reexport_id));
        assert!(pos(types_id) < pos(adder_id));
        assert!(pos(reexport_id) < pos(main_id));
        assert!(pos(adder_id) < pos(main_id));
        assert_eq!(prog.entry_file, main_id);
        assert!(ws.source_db().get(main_id).is_some());
    }
}
