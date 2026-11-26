use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Abstraction over filesystem / in-memory / LSP overlay source access.
pub trait SourceProvider {
    /// Returns the canonical path if the target exists (file or directory).
    fn canonicalize(&self, path: &Path) -> Option<PathBuf>;

    /// Reads the UTF-8 text of a file at `path`, returning `None` if it does not exist,
    /// is a directory, or cannot be read.
    fn read_to_string(&self, path: &Path) -> Option<String>;

    /// Returns `true` if a file or directory exists at `path`.
    fn exists(&self, path: &Path) -> bool;

    /// Returns `true` if `path` refers to an existing directory.
    fn is_dir(&self, path: &Path) -> bool {
        self.exists(path) && self.read_to_string(path).is_none()
    }
}

/// Lexically normalizes a path by removing `.` segments and collapsing `..` segments
/// where possible, without touching the filesystem.
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    let mut has_root = false;

    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                parts.push(Component::Prefix(p));
            }
            Component::RootDir => {
                has_root = true;
                parts.push(Component::RootDir);
            }
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {
                    // Cannot traverse above the root directory.
                }
                _ => {
                    if !has_root {
                        parts.push(Component::ParentDir);
                    }
                }
            },
            Component::Normal(seg) => {
                parts.push(Component::Normal(seg));
            }
        }
    }

    if parts.is_empty() {
        return PathBuf::from(".");
    }

    let mut out = PathBuf::new();
    for part in parts {
        out.push(part.as_os_str());
    }
    out
}

/// Physical filesystem-backed [`SourceProvider`].
#[derive(Debug, Default, Clone, Copy)]
pub struct PhysicalSourceProvider;

impl PhysicalSourceProvider {
    pub fn new() -> Self {
        Self
    }
}

impl SourceProvider for PhysicalSourceProvider {
    fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn exists(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok()
    }

    fn is_dir(&self, path: &Path) -> bool {
        std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
    }
}

/// In-memory [`SourceProvider`] keyed by lexically normalized paths.
///
/// Ancestor directories of inserted files are automatically considered existing directories.
#[derive(Debug, Default, Clone)]
pub struct MemorySourceProvider {
    files: HashMap<PathBuf, String>,
    dirs: HashSet<PathBuf>,
}

impl MemorySourceProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces an in-memory file at `path`.
    pub fn insert(&mut self, path: impl AsRef<Path>, content: impl Into<String>) {
        let norm = normalize_lexical_path(path.as_ref());
        self.dirs.remove(&norm);
        self.files.insert(norm, content.into());
    }

    /// Builder-style helper to insert an in-memory file.
    pub fn with_file(mut self, path: impl AsRef<Path>, content: impl Into<String>) -> Self {
        self.insert(path, content);
        self
    }

    /// Removes an in-memory file, returning its previous content if present.
    pub fn remove(&mut self, path: impl AsRef<Path>) -> Option<String> {
        let norm = normalize_lexical_path(path.as_ref());
        self.files.remove(&norm)
    }

    /// Registers an explicit directory (useful for empty directories).
    pub fn add_dir(&mut self, path: impl AsRef<Path>) {
        let norm = normalize_lexical_path(path.as_ref());
        if !self.files.contains_key(&norm) {
            self.dirs.insert(norm);
        }
    }

    fn has_dir(&self, norm: &Path) -> bool {
        if self.files.contains_key(norm) {
            return false;
        }
        if self.dirs.contains(norm) {
            return true;
        }
        self.files
            .keys()
            .any(|file_path| file_path.starts_with(norm) && file_path != norm)
            || self
                .dirs
                .iter()
                .any(|dir_path| dir_path.starts_with(norm) && dir_path != norm)
    }
}

impl SourceProvider for MemorySourceProvider {
    fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        let norm = normalize_lexical_path(path);
        if self.files.contains_key(&norm) || self.has_dir(&norm) {
            Some(norm)
        } else {
            None
        }
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        let norm = normalize_lexical_path(path);
        self.files.get(&norm).cloned()
    }

    fn exists(&self, path: &Path) -> bool {
        let norm = normalize_lexical_path(path);
        self.files.contains_key(&norm) || self.has_dir(&norm)
    }

    fn is_dir(&self, path: &Path) -> bool {
        let norm = normalize_lexical_path(path);
        self.has_dir(&norm)
    }
}

/// Wraps a base [`SourceProvider`] with unsaved in-memory buffer overrides
/// (e.g. for LSP `didOpen` / `didChange` / `didClose`).
#[derive(Debug, Clone)]
pub struct OverlaySourceProvider<B: SourceProvider> {
    base: B,
    overlays: HashMap<PathBuf, String>,
}

impl<B: SourceProvider> OverlaySourceProvider<B> {
    pub fn new(base: B) -> Self {
        Self {
            base,
            overlays: HashMap::new(),
        }
    }

    pub fn base(&self) -> &B {
        &self.base
    }

    pub fn base_mut(&mut self) -> &mut B {
        &mut self.base
    }

    pub fn into_inner(self) -> B {
        self.base
    }

    /// Sets or updates an in-memory overlay for `path`.
    pub fn set_overlay(&mut self, path: impl AsRef<Path>, text: impl Into<String>) {
        let key = self.normalize_key(path.as_ref());
        self.overlays.insert(key, text.into());
    }

    /// Removes an in-memory overlay for `path`, returning the removed text if any.
    pub fn remove_overlay(&mut self, path: impl AsRef<Path>) -> Option<String> {
        let key = self.normalize_key(path.as_ref());
        self.overlays.remove(&key)
    }

    /// Returns `true` if `path` currently has an active overlay.
    pub fn has_overlay(&self, path: impl AsRef<Path>) -> bool {
        let key = self.normalize_key(path.as_ref());
        self.overlays.contains_key(&key)
    }

    fn normalize_key(&self, path: &Path) -> PathBuf {
        if let Some(canon) = self.base.canonicalize(path) {
            return canon;
        }
        // For unsaved files whose parent directory exists in the base provider,
        // canonicalize the nearest existing ancestor so symlinks still align.
        let norm = normalize_lexical_path(path);
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        let mut cursor = norm.as_path();
        while let Some(parent) = cursor.parent() {
            if let Some(name) = cursor.file_name() {
                suffix.push(name.to_os_string());
            } else {
                break;
            }
            if let Some(mut canon_parent) = self.base.canonicalize(parent) {
                for seg in suffix.into_iter().rev() {
                    canon_parent.push(seg);
                }
                return canon_parent;
            }
            cursor = parent;
        }
        norm
    }

    fn has_overlay_dir(&self, key: &Path) -> bool {
        !self.overlays.contains_key(key)
            && self
                .overlays
                .keys()
                .any(|ov| ov.starts_with(key) && ov != key)
    }
}

impl<B: SourceProvider> SourceProvider for OverlaySourceProvider<B> {
    fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        let key = self.normalize_key(path);
        if self.overlays.contains_key(&key) || self.has_overlay_dir(&key) {
            return Some(key);
        }
        self.base.canonicalize(path)
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        let key = self.normalize_key(path);
        if let Some(text) = self.overlays.get(&key) {
            return Some(text.clone());
        }
        self.base.read_to_string(path)
    }

    fn exists(&self, path: &Path) -> bool {
        let key = self.normalize_key(path);
        if self.overlays.contains_key(&key) || self.has_overlay_dir(&key) {
            return true;
        }
        self.base.exists(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        let key = self.normalize_key(path);
        if self.overlays.contains_key(&key) {
            return false;
        }
        if self.has_overlay_dir(&key) {
            return true;
        }
        self.base.is_dir(path)
    }
}
