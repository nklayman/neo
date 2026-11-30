use std::collections::HashMap;
use std::path::{Path, PathBuf};

use neo_diag::{FileId, Span};
use neo_syntax::{Ident, ModuleIo, SourceFileAst, Stmt, TopLevelItem};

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

            self.register_item_members(&path_buf, version, &parent_name, item);
        }
        version
    }

    fn register_item_members(
        &mut self,
        path: &Path,
        version: u64,
        parent: &str,
        item: &TopLevelItem,
    ) {
        match item {
            TopLevelItem::Enum(e) => {
                for v in &e.variants {
                    self.register_member_ident(path, version, parent, &v.name);
                }
            }
            TopLevelItem::Struct(s) => {
                for p in &s.params.params {
                    self.register_member_ident(path, version, parent, &p.name);
                }
                for f in &s.fields {
                    self.register_member_ident(path, version, parent, &f.name);
                }
                for g in &s.getters {
                    self.register_member_ident(path, version, parent, &g.name);
                }
            }
            TopLevelItem::Union(u) => {
                for p in &u.params.params {
                    self.register_member_ident(path, version, parent, &p.name);
                }
                for v in &u.variants {
                    self.register_member_ident(path, version, parent, &v.name);
                }
            }
            TopLevelItem::Interface(i) => {
                for p in &i.params.params {
                    self.register_member_ident(path, version, parent, &p.name);
                }
                for f in &i.fields {
                    self.register_member_ident(path, version, parent, &f.name);
                }
            }
            TopLevelItem::Module(m) => {
                for p in &m.params.params {
                    self.register_member_ident(path, version, parent, &p.name);
                }
                for io in &m.io {
                    let ident = match io {
                        ModuleIo::Port { name, .. } | ModuleIo::Interface { name, .. } => name,
                    };
                    self.register_member_ident(path, version, parent, ident);
                }
                for stmt in &m.body.stmts {
                    if let Stmt::LogicDecl { name, .. }
                    | Stmt::ModInst { name, .. }
                    | Stmt::Let { name, .. } = stmt
                    {
                        self.register_member_ident(path, version, parent, name);
                    }
                }
            }
        }
    }

    fn register_member_ident(&mut self, path: &Path, version: u64, parent: &str, ident: &Ident) {
        let key = SymbolKey::Member {
            path: path.to_path_buf(),
            parent: parent.to_string(),
            member: ident.name.clone(),
        };
        let span = ident.span;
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

    /// Returns `true` if `file_id` in `dep_versions` is still at the current live version.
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
