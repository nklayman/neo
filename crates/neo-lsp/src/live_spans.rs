use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use neo_diag::{FileId, Span};
use neo_syntax::{Ident, SourceFileAst, Stmt, TopLevelItem};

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
    file_versions: HashMap<FileId, (u64, Option<u64>)>, // file_id -> (version, content_hash)
    versioned_span_to_key: HashMap<(FileId, u64, usize, usize), SymbolKey>,
    live_key_to_span: HashMap<SymbolKey, Span>,
    live_keys_by_file: HashMap<FileId, Vec<SymbolKey>>,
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
        if let Some(&(ver, Some(prev_hash))) = self.file_versions.get(&file_id)
            && prev_hash == content_hash
        {
            return ver;
        }
        let version = self
            .file_versions
            .get(&file_id)
            .map_or(1, |&(v, _)| v + 1);
        self.file_versions
            .insert(file_id, (version, Some(content_hash)));
        if let Some(old_keys) = self.live_keys_by_file.remove(&file_id) {
            for old_key in old_keys {
                self.live_key_to_span.remove(&old_key);
            }
        }
        let path_buf = path.to_path_buf();
        let mut new_keys = Vec::new();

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
            self.live_key_to_span.insert(top_key.clone(), top_span);
            new_keys.push(top_key);

            self.register_item_members(&path_buf, version, &parent_name, item, &mut new_keys);
        }
        self.live_keys_by_file.insert(file_id, new_keys);
        version
    }

    fn register_item_members(
        &mut self,
        path: &Path,
        version: u64,
        parent: &str,
        item: &TopLevelItem,
        new_keys: &mut Vec<SymbolKey>,
    ) {
        match item {
            TopLevelItem::Binding(_) => {}
            TopLevelItem::Enum(e) => {
                for v in &e.variants {
                    self.register_member_ident(path, version, parent, &v.name, new_keys);
                }
            }
            TopLevelItem::Struct(s) => {
                for p in &s.params.params {
                    self.register_member_ident(path, version, parent, &p.name, new_keys);
                }
                for f in &s.fields {
                    self.register_member_ident(path, version, parent, &f.name, new_keys);
                }
                for g in &s.getters {
                    self.register_member_ident(path, version, parent, &g.name, new_keys);
                }
            }
            TopLevelItem::Union(u) => {
                for p in &u.params.params {
                    self.register_member_ident(path, version, parent, &p.name, new_keys);
                }
                for v in &u.variants {
                    self.register_member_ident(path, version, parent, &v.name, new_keys);
                }
            }
            TopLevelItem::Interface(i) => {
                for p in &i.params.params {
                    self.register_member_ident(path, version, parent, &p.name, new_keys);
                }
                for item in &i.items {
                    self.register_member_ident(path, version, parent, item.name(), new_keys);
                }
            }
            TopLevelItem::Module(m) => {
                for p in &m.params.params {
                    self.register_member_ident(path, version, parent, &p.name, new_keys);
                }
                for io in &m.io {
                    self.register_member_ident(path, version, parent, io.name(), new_keys);
                }
                for stmt in &m.body.stmts {
                    if let Stmt::LogicDecl { name, .. }
                    | Stmt::ModInst { name, .. }
                    | Stmt::Let { name, .. } = stmt
                    {
                        self.register_member_ident(path, version, parent, name, new_keys);
                    }
                }
            }
        }
    }

    fn register_member_ident(
        &mut self,
        path: &Path,
        version: u64,
        parent: &str,
        ident: &Ident,
        new_keys: &mut Vec<SymbolKey>,
    ) {
        let key = SymbolKey::Member {
            path: path.to_path_buf(),
            parent: parent.to_string(),
            member: ident.name.clone(),
        };
        let span = ident.span;
        self.versioned_span_to_key
            .insert((span.file, version, span.start, span.end), key.clone());
        self.live_key_to_span.insert(key.clone(), span);
        new_keys.push(key);
    }

    /// Invalidates all live spans for a deleted `file_id` while advancing its version number so a
    /// recreated file with identical content allocates a fresh version and never collides with
    /// stale `dep_versions`.
    pub(crate) fn remove_file(&mut self, file_id: FileId) {
        if let Some(old_keys) = self.live_keys_by_file.remove(&file_id) {
            for old_key in old_keys {
                self.live_key_to_span.remove(&old_key);
            }
        }
        if let Some(&(ver, _)) = self.file_versions.get(&file_id) {
            self.file_versions.insert(file_id, (ver + 1, None));
        }
    }

    /// Drops historical `versioned_span_to_key` entries whose `(file_id, version)` is neither the
    /// current live version nor referenced by any `active` cached check.
    pub(crate) fn retain_versions(&mut self, active: &HashSet<(FileId, u64)>) {
        self.versioned_span_to_key.retain(|&(fid, ver, _, _), _| {
            self.file_versions
                .get(&fid)
                .is_some_and(|&(cur, _)| cur == ver)
                || active.contains(&(fid, ver))
        });
    }

    /// Returns the current live version number for `file_id`.
    pub(crate) fn current_version(&self, file_id: FileId) -> Option<u64> {
        self.file_versions.get(&file_id).map(|&(v, _)| v)
    }

    /// Remaps `span` recorded at `dep_versions` to the latest live `Span` for the same canonical
    /// declaration/member, returning `None` if that declaration/member no longer exists.
    pub(crate) fn resolve_live_span(
        &self,
        span: Span,
        dep_versions: &HashMap<FileId, u64>,
    ) -> Option<Span> {
        let Some(&recorded_ver) = dep_versions.get(&span.file) else {
            return Some(span);
        };
        if self.current_version(span.file) == Some(recorded_ver) {
            return Some(span);
        }
        self.versioned_span_to_key
            .get(&(span.file, recorded_ver, span.start, span.end))
            .and_then(|key| self.live_key_to_span.get(key).copied())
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

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use neo_diag::FileId;
    use neo_syntax::parse_file;

    use super::LiveSpanRegistry;

    #[test]
    fn renamed_declaration_at_same_span_resolves_to_none() {
        let mut reg = LiveSpanRegistry::default();
        let path = Path::new("/tmp/dep.neo");
        let fid = FileId(0);

        let ast1 = parse_file(fid, "pub let Foo = 1;\n").ast;
        let foo_span = ast1.items[0].name().span;
        let ver1 = reg.register_file_ast(path, fid, 1, &ast1);
        let v1_deps = HashMap::from([(fid, ver1)]);

        let ast2 = parse_file(fid, "pub let Bar = 1;\n").ast;
        let bar_span = ast2.items[0].name().span;
        assert_eq!(foo_span, bar_span);
        let _ver2 = reg.register_file_ast(path, fid, 2, &ast2);

        assert_eq!(reg.resolve_live_span(foo_span, &v1_deps), None);
    }

    #[test]
    fn shifted_declaration_remaps_to_new_span() {
        let mut reg = LiveSpanRegistry::default();
        let path = Path::new("/tmp/dep.neo");
        let fid = FileId(0);

        let ast1 = parse_file(fid, "pub let Foo = 1;\n").ast;
        let foo_v1_span = ast1.items[0].name().span;
        let ver1 = reg.register_file_ast(path, fid, 1, &ast1);
        let v1_deps = HashMap::from([(fid, ver1)]);

        let ast2 = parse_file(fid, "// leading comment\npub let Foo = 1;\n").ast;
        let foo_v2_span = ast2.items[0].name().span;
        assert_ne!(foo_v1_span, foo_v2_span);
        let _ver2 = reg.register_file_ast(path, fid, 2, &ast2);

        assert_eq!(
            reg.resolve_live_span(foo_v1_span, &v1_deps),
            Some(foo_v2_span)
        );
    }

    #[test]
    fn remove_file_invalidates_and_recreation_allocates_fresh_version() {
        let mut reg = LiveSpanRegistry::default();
        let path = Path::new("/tmp/dep.neo");
        let fid = FileId(0);

        let ast1 = parse_file(fid, "pub let Foo = 1;\n").ast;
        let foo_span = ast1.items[0].name().span;
        let ver1 = reg.register_file_ast(path, fid, 42, &ast1);
        let v1_deps = HashMap::from([(fid, ver1)]);

        reg.remove_file(fid);
        assert_eq!(reg.resolve_live_span(foo_span, &v1_deps), None);
        assert!(!reg.is_version_live(fid, &v1_deps));

        // Re-registering identical content (same content_hash=42) must allocate a fresh version.
        let ver2 = reg.register_file_ast(path, fid, 42, &ast1);
        assert!(ver2 > ver1);
        let v2_deps = HashMap::from([(fid, ver2)]);

        assert!(!reg.is_version_live(fid, &v1_deps));
        assert!(reg.is_version_live(fid, &v2_deps));
        assert_eq!(reg.resolve_live_span(foo_span, &v2_deps), Some(foo_span));
        assert_eq!(reg.resolve_live_span(foo_span, &v1_deps), Some(foo_span));
    }

    #[test]
    fn retain_versions_drops_unreferenced_old_versions() {
        let mut reg = LiveSpanRegistry::default();
        let path = Path::new("/tmp/dep.neo");
        let fid = FileId(0);

        let ast1 = parse_file(fid, "pub let Foo = 1;\n").ast;
        let foo_v1 = ast1.items[0].name().span;
        let ver1 = reg.register_file_ast(path, fid, 1, &ast1);

        let ast2 = parse_file(fid, "// a\npub let Foo = 1;\n").ast;
        let foo_v2 = ast2.items[0].name().span;
        let ver2 = reg.register_file_ast(path, fid, 2, &ast2);

        let ast3 = parse_file(fid, "// a\n// b\npub let Foo = 1;\n").ast;
        let foo_v3 = ast3.items[0].name().span;
        let ver3 = reg.register_file_ast(path, fid, 3, &ast3);

        let v1_deps = HashMap::from([(fid, ver1)]);
        let v2_deps = HashMap::from([(fid, ver2)]);
        let v3_deps = HashMap::from([(fid, ver3)]);

        assert_eq!(reg.resolve_live_span(foo_v1, &v1_deps), Some(foo_v3));
        assert_eq!(reg.resolve_live_span(foo_v2, &v2_deps), Some(foo_v3));

        reg.retain_versions(&HashSet::from([(fid, ver2)]));

        assert_eq!(reg.resolve_live_span(foo_v1, &v1_deps), None);
        assert_eq!(reg.resolve_live_span(foo_v2, &v2_deps), Some(foo_v3));
        assert_eq!(reg.resolve_live_span(foo_v3, &v3_deps), Some(foo_v3));
    }
}
