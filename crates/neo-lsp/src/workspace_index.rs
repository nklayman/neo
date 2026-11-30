use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use lsp_types::{Range, SymbolInformation, SymbolKind};
use neo_diag::{FileId, SourceFile};
use neo_syntax::parse_file;

use crate::convert::{location, range_from_span};
use crate::symbols::top_level_symbol_kind;
use crate::uri::path_to_uri;

const MAX_WORKSPACE_SCAN_FILES: usize = 2000;

/// Returns whether a directory name should be skipped when scanning workspaces or module dirs.
pub(crate) fn is_ignored_dir_name(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "target" | "node_modules" | "dist" | "out" | "build")
}

/// A single cached workspace-level symbol entry for fast `workspace/symbol` queries.
#[derive(Debug, Clone)]
pub(crate) struct IndexedSymbol {
    pub(crate) name: String,
    pub(crate) name_lower: String,
    pub(crate) kind: SymbolKind,
    pub(crate) uri: String,
    pub(crate) range: Range,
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

    /// Ensures all `.neo` files under `roots` are indexed (skips disk walk if already scanned
    /// or when physical filesystem access is disabled).
    pub(crate) fn ensure_scanned(
        &mut self,
        roots: &[PathBuf],
        open_docs: &HashMap<PathBuf, String>,
        overlay_texts: &HashMap<PathBuf, String>,
        use_physical_fs: bool,
        canonicalize: impl Fn(&Path) -> PathBuf,
    ) {
        for (key, uri) in open_docs {
            if let Some(text) = overlay_texts.get(key) {
                self.upsert_file(key.clone(), uri.clone(), text);
            }
        }

        if !use_physical_fs || cfg!(target_arch = "wasm32") || self.roots_scanned || roots.is_empty() {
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
                self.upsert_file(key, path_to_uri(&p), &text);
            }
        }
        self.files.retain(|k, _| live_keys.contains(k));
        self.roots_scanned = true;
    }

    /// Returns an iterator over all indexed file paths.
    pub(crate) fn file_paths(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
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
        let symbols = parsed
            .ast
            .items
            .iter()
            .map(|item| {
                let name = item.name().name.clone();
                IndexedSymbol {
                    name_lower: name.to_ascii_lowercase(),
                    name,
                    kind: top_level_symbol_kind(item),
                    uri: uri.clone(),
                    range: range_from_span(&sf, item.name().span),
                }
            })
            .collect();

        self.files.insert(
            key,
            IndexedFile {
                content_hash,
                text: text.to_string(),
                has_imports: !parsed.ast.imports.is_empty(),
                symbols,
            },
        );
    }

    /// Removes a deleted file from the workspace index.
    pub(crate) fn remove_file(&mut self, key: &Path) {
        self.files.remove(key);
    }

    /// Queries all indexed files in deterministic path order without disk I/O or re-parsing.
    #[allow(deprecated)]
    pub(crate) fn query_symbols(&self, query_lower: &str) -> Vec<SymbolInformation> {
        let mut keys: Vec<&PathBuf> = self.files.keys().collect();
        keys.sort();
        let mut out = Vec::new();
        for key in keys {
            if let Some(entry) = self.files.get(key) {
                for sym in &entry.symbols {
                    if (query_lower.is_empty() || sym.name_lower.contains(query_lower))
                        && let Some(loc) = location(&sym.uri, sym.range)
                    {
                        out.push(SymbolInformation {
                            name: sym.name.clone(),
                            kind: sym.kind,
                            tags: None,
                            deprecated: None,
                            location: loc,
                            container_name: None,
                        });
                    }
                }
            }
        }
        out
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

fn discover_workspace_neo_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen_dirs = HashSet::new();
    for root in roots {
        scan_dir_for_neo(root, &mut seen_dirs, &mut found);
        if found.len() >= MAX_WORKSPACE_SCAN_FILES {
            break;
        }
    }
    found.sort();
    found.dedup();
    found
}

fn scan_dir_for_neo(dir: &Path, seen_dirs: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_WORKSPACE_SCAN_FILES {
        return;
    }
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !seen_dirs.insert(canon) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|de| de.path())).collect();
    paths.sort();
    for p in paths {
        if out.len() >= MAX_WORKSPACE_SCAN_FILES {
            return;
        }
        if p.is_dir() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| !is_ignored_dir_name(name))
            {
                scan_dir_for_neo(&p, seen_dirs, out);
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("neo") {
            out.push(p);
        }
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}
