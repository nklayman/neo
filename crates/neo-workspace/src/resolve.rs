use std::fmt;
use std::path::{Path, PathBuf};

use crate::source::{SourceProvider, normalize_lexical_path};

/// Errors produced when resolving a Neo module import path to a `.neo` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportResolveError {
    /// Module path is empty or has no module segments after leading `self`/`super`.
    EmptyPath,
    /// A segment after leading `self`/`super` is invalid (empty, `self`, `super`, `.`, `..`,
    /// or contains `/` or `\`).
    InvalidSegment { segment: String },
    /// Resolved path escapes `root_dir`.
    EscapesRoot {
        attempted: PathBuf,
        root_dir: PathBuf,
    },
    /// Either `root_dir` cannot be canonicalized or `current_file` has no parent directory.
    InvalidBase { message: String },
    /// Candidate `.neo` file does not exist (or is a directory).
    NotFound { path: PathBuf },
}

impl fmt::Display for ImportResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => write!(f, "module path must contain at least one module segment"),
            Self::InvalidSegment { segment } => {
                write!(f, "invalid module path segment `{segment}`")
            }
            Self::EscapesRoot {
                attempted,
                root_dir,
            } => write!(
                f,
                "module path `{}` escapes project root `{}`",
                attempted.display(),
                root_dir.display()
            ),
            Self::InvalidBase { message } => write!(f, "{message}"),
            Self::NotFound { path } => {
                write!(f, "module file `{}` not found", path.display())
            }
        }
    }
}

impl std::error::Error for ImportResolveError {}

/// Resolves a Neo import module path (without the imported item name) to a canonical `.neo` file.
///
/// Rules:
/// - `self::rest...` resolves relative to `current_file.parent()`.
/// - `super::...::super::rest...` (`N >= 1`) resolves relative to `current_file.parent()` popped `N` times.
/// - Otherwise resolves root-relative from `root_dir`.
/// - `rest` must be non-empty, and no segment in `rest` may be empty, `self`, `super`, `.`, `..`,
///   or contain `/` or `\`.
/// - The canonicalized target file MUST lie strictly inside the canonicalized `root_dir`.
pub fn resolve_import_path(
    current_file: &Path,
    root_dir: &Path,
    module_segments: &[String],
    provider: &dyn SourceProvider,
) -> Result<PathBuf, ImportResolveError> {
    if module_segments.is_empty() {
        return Err(ImportResolveError::EmptyPath);
    }

    let canon_root =
        provider
            .canonicalize(root_dir)
            .ok_or_else(|| ImportResolveError::InvalidBase {
                message: format!(
                    "project root directory `{}` does not exist",
                    root_dir.display()
                ),
            })?;

    let canon_current = provider
        .canonicalize(current_file)
        .unwrap_or_else(|| normalize_lexical_path(current_file));

    let (base_dir, remaining, _) =
        resolve_base_and_remaining(&canon_current, &canon_root, module_segments)?;

    if remaining.is_empty() {
        return Err(ImportResolveError::EmptyPath);
    }

    validate_segments(remaining)?;

    let mut candidate = base_dir;
    for seg in &remaining[..remaining.len() - 1] {
        candidate.push(seg);
    }
    candidate.push(format!("{}.neo", remaining[remaining.len() - 1]));

    let lexical_candidate = normalize_lexical_path(&candidate);
    if !is_strictly_within(&lexical_candidate, &canon_root) {
        return Err(ImportResolveError::EscapesRoot {
            attempted: lexical_candidate,
            root_dir: canon_root,
        });
    }

    let canon_target = provider
        .canonicalize(&lexical_candidate)
        .ok_or_else(|| ImportResolveError::NotFound {
            path: lexical_candidate.clone(),
        })?;

    if !is_strictly_within(&canon_target, &canon_root) {
        return Err(ImportResolveError::EscapesRoot {
            attempted: canon_target,
            root_dir: canon_root,
        });
    }

    if provider.is_dir(&canon_target) {
        return Err(ImportResolveError::NotFound { path: canon_target });
    }

    Ok(canon_target)
}

/// Resolves a Neo import module prefix to a sandboxed directory inside `root_dir`,
/// returning `(dir_path, allow_self, allow_super)` for IDE path completion.
pub fn resolve_import_dir(
    current_file: &Path,
    root_dir: &Path,
    module_segments: &[String],
    provider: &dyn SourceProvider,
) -> Option<(PathBuf, bool, bool)> {
    let canon_root = provider
        .canonicalize(root_dir)
        .unwrap_or_else(|| normalize_lexical_path(root_dir));
    let canon_current = provider
        .canonicalize(current_file)
        .unwrap_or_else(|| normalize_lexical_path(current_file));

    if module_segments.is_empty() {
        let cur_dir = canon_current.parent().filter(|p| p.starts_with(&canon_root));
        return Some((
            canon_root.clone(),
            cur_dir.is_some(),
            cur_dir.is_some_and(|p| p != canon_root),
        ));
    }

    let (mut candidate, remaining, leading_supers) =
        resolve_base_and_remaining(&canon_current, &canon_root, module_segments).ok()?;
    validate_segments(remaining).ok()?;
    for seg in remaining {
        candidate.push(seg);
    }

    let lexical = normalize_lexical_path(&candidate);
    if !lexical.starts_with(&canon_root) {
        return None;
    }
    let canon_dir = provider.canonicalize(&lexical)?;
    if !canon_dir.starts_with(&canon_root) || !provider.is_dir(&canon_dir) {
        return None;
    }
    let allow_super = leading_supers && remaining.is_empty() && canon_dir != canon_root;
    Some((canon_dir, false, allow_super))
}

fn resolve_base_and_remaining<'a>(
    canon_current: &Path,
    canon_root: &Path,
    module_segments: &'a [String],
) -> Result<(PathBuf, &'a [String], bool), ImportResolveError> {
    if module_segments[0] == "self" {
        let parent = canon_current
            .parent()
            .ok_or_else(|| ImportResolveError::InvalidBase {
                message: format!(
                    "current file `{}` has no parent directory",
                    canon_current.display()
                ),
            })?
            .to_path_buf();
        Ok((parent, &module_segments[1..], false))
    } else if module_segments[0] == "super" {
        let super_count = module_segments
            .iter()
            .take_while(|s| s.as_str() == "super")
            .count();
        let mut base = canon_current
            .parent()
            .ok_or_else(|| ImportResolveError::InvalidBase {
                message: format!(
                    "current file `{}` has no parent directory",
                    canon_current.display()
                ),
            })?
            .to_path_buf();
        for _ in 0..super_count {
            if !base.pop() {
                return Err(ImportResolveError::EscapesRoot {
                    attempted: base,
                    root_dir: canon_root.to_path_buf(),
                });
            }
        }
        Ok((base, &module_segments[super_count..], true))
    } else {
        Ok((canon_root.to_path_buf(), module_segments, false))
    }
}

fn validate_segments(segments: &[String]) -> Result<(), ImportResolveError> {
    for seg in segments {
        if seg.is_empty()
            || matches!(seg.as_str(), "self" | "super" | "." | "..")
            || seg.contains(['/', '\\'])
        {
            return Err(ImportResolveError::InvalidSegment {
                segment: seg.clone(),
            });
        }
    }
    Ok(())
}

fn is_strictly_within(candidate: &Path, root: &Path) -> bool {
    candidate.starts_with(root) && candidate != root
}
