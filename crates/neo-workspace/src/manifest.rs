use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use crate::source::{SourceProvider, normalize_lexical_path};

pub const MANIFEST_FILE_NAME: &str = "neo.toml";

/// Checks whether `candidate` (after lexical normalization) stays within `dir`.
/// When `allow_equal` is `false`, `candidate == dir` is rejected.
fn is_within_dir(candidate: &Path, dir: &Path, allow_equal: bool) -> bool {
    let norm_cand = normalize_lexical_path(candidate);
    let norm_dir = normalize_lexical_path(dir);
    if norm_dir == Path::new(".") {
        if norm_cand.is_absolute()
            || matches!(norm_cand.components().next(), Some(Component::ParentDir))
        {
            return false;
        }
        allow_equal || norm_cand != Path::new(".")
    } else {
        norm_cand.starts_with(&norm_dir) && (allow_equal || norm_cand != norm_dir)
    }
}

fn validate_manifest_path(
    manifest_path: &Path,
    project_dir: &Path,
    field: &str,
    raw: &str,
    resolved: &Path,
    allow_equal: bool,
) -> Result<(), ManifestError> {
    let lexical = normalize_lexical_path(&project_dir.join(raw));
    if !is_within_dir(&lexical, project_dir, allow_equal)
        || !is_within_dir(resolved, project_dir, allow_equal)
    {
        return Err(ManifestError::InvalidSchema {
            path: manifest_path.to_path_buf(),
            message: format!(
                "`{field}` path `{raw}` must stay within project directory `{}`",
                project_dir.display()
            ),
        });
    }
    Ok(())
}

/// Parsed contents of a `neo.toml` project manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectManifest {
    pub root: Option<String>,
    pub entry: Option<String>,
}

/// Discovered project layout for a target file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub project_dir: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub root_dir: PathBuf,
    pub entry_file: Option<PathBuf>,
}

/// Errors that can occur while reading or parsing `neo.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    ReadFailed { path: PathBuf },
    ParseError { path: PathBuf, message: String },
    InvalidSchema { path: PathBuf, message: String },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadFailed { path } => {
                write!(f, "failed to read manifest `{}`", path.display())
            }
            Self::ParseError { path, message } => {
                write!(f, "malformed manifest `{}`: {message}", path.display())
            }
            Self::InvalidSchema { path, message } => {
                write!(f, "invalid manifest `{}`: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ManifestError {}

impl ProjectManifest {
    /// Parses a `neo.toml` string, rejecting unknown keys, malformed TOML, and escaping paths.
    pub fn parse(path: &Path, source: &str) -> Result<Self, ManifestError> {
        let table: toml::Table =
            toml::from_str(source).map_err(|err| ManifestError::ParseError {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?;

        for key in table.keys() {
            if matches!(key.as_str(), "root" | "entry") {
                return Err(ManifestError::InvalidSchema {
                    path: path.to_path_buf(),
                    message: format!(
                        "top-level key `{key}` is not allowed; move it under `[project]`"
                    ),
                });
            }
            if key != "project" {
                return Err(ManifestError::InvalidSchema {
                    path: path.to_path_buf(),
                    message: format!(
                        "unknown top-level key `{key}` in manifest; only `[project]` is supported"
                    ),
                });
            }
        }

        let manifest_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(normalize_lexical_path)
            .unwrap_or_else(|| PathBuf::from("."));

        let mut manifest = ProjectManifest::default();

        if let Some(project_val) = table.get("project") {
            let project_table =
                project_val
                    .as_table()
                    .ok_or_else(|| ManifestError::InvalidSchema {
                        path: path.to_path_buf(),
                        message: "`project` must be a TOML table".to_string(),
                    })?;

            for key in project_table.keys() {
                if !matches!(key.as_str(), "root" | "entry") {
                    return Err(ManifestError::InvalidSchema {
                        path: path.to_path_buf(),
                        message: format!(
                            "unknown key `project.{key}` in manifest; supported keys are `root` and `entry`"
                        ),
                    });
                }
            }

            if let Some(root_val) = project_table.get("root") {
                let root_str = root_val
                    .as_str()
                    .ok_or_else(|| ManifestError::InvalidSchema {
                        path: path.to_path_buf(),
                        message: "`project.root` must be a string".to_string(),
                    })?;
                if root_str.trim().is_empty() {
                    return Err(ManifestError::InvalidSchema {
                        path: path.to_path_buf(),
                        message: "`project.root` must not be empty".to_string(),
                    });
                }
                let lexical_root = normalize_lexical_path(&manifest_dir.join(root_str));
                validate_manifest_path(
                    path,
                    &manifest_dir,
                    "project.root",
                    root_str,
                    &lexical_root,
                    true,
                )?;
                manifest.root = Some(root_str.to_string());
            }

            if let Some(entry_val) = project_table.get("entry") {
                let entry_str =
                    entry_val
                        .as_str()
                        .ok_or_else(|| ManifestError::InvalidSchema {
                            path: path.to_path_buf(),
                            message: "`project.entry` must be a string".to_string(),
                        })?;
                if entry_str.trim().is_empty() {
                    return Err(ManifestError::InvalidSchema {
                        path: path.to_path_buf(),
                        message: "`project.entry` must not be empty".to_string(),
                    });
                }
                let lexical_entry = normalize_lexical_path(&manifest_dir.join(entry_str));
                validate_manifest_path(
                    path,
                    &manifest_dir,
                    "project.entry",
                    entry_str,
                    &lexical_entry,
                    false,
                )?;
                manifest.entry = Some(entry_str.to_string());
            }
        }

        Ok(manifest)
    }
}

/// Discovers project configuration for `target` (a file or directory) by walking upward
/// for `neo.toml`.
///
/// - When `neo.toml` is found, `root_dir` defaults to `<manifest_dir>/src` unless overridden
///   by `[project].root` or `root_override`.
/// - When `neo.toml` is not found, `root_dir` defaults to the entry file's parent directory
///   (or `target` itself if `target` is a directory), unless overridden by `root_override`.
/// - If `target` is a specific source file (not a directory or `neo.toml`), `entry_file` is
///   `Some(target)`. Otherwise `entry_file` comes from `[project].entry` or defaults to
///   `<root_dir>/main.neo` if that file exists.
pub fn discover_project(
    target: &Path,
    provider: &dyn SourceProvider,
    root_override: Option<&Path>,
) -> Result<ProjectConfig, ManifestError> {
    let resolved_target = provider
        .canonicalize(target)
        .unwrap_or_else(|| normalize_lexical_path(target));
    let target_is_dir = provider.is_dir(&resolved_target);
    let target_is_manifest =
        !target_is_dir && resolved_target.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME));
    let target_is_source_file = !target_is_dir && !target_is_manifest;

    let start_dir = if target_is_dir {
        resolved_target.clone()
    } else {
        resolved_target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };

    // Walk upward looking for `neo.toml`.
    let mut found_manifest: Option<(PathBuf, PathBuf)> = None;
    let mut cursor = Some(start_dir.as_path());
    while let Some(dir) = cursor {
        let candidate = dir.join(MANIFEST_FILE_NAME);
        if provider.exists(&candidate) && !provider.is_dir(&candidate) {
            let canon_manifest = provider.canonicalize(&candidate).unwrap_or(candidate);
            let manifest_dir = canon_manifest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.to_path_buf());
            found_manifest = Some((manifest_dir, canon_manifest));
            break;
        }
        cursor = dir.parent().filter(|p| !p.as_os_str().is_empty());
    }

    let resolve_path = |p: PathBuf| -> PathBuf {
        provider
            .canonicalize(&p)
            .unwrap_or_else(|| normalize_lexical_path(&p))
    };

    if let Some((manifest_dir, manifest_path)) = found_manifest {
        let text = provider
            .read_to_string(&manifest_path)
            .ok_or_else(|| ManifestError::ReadFailed {
                path: manifest_path.clone(),
            })?;
        let manifest = ProjectManifest::parse(&manifest_path, &text)?;

        // Enforce that resolved `root` and `entry` paths in `neo.toml` stay within `manifest_dir`
        // (including after canonicalization, to prevent symlink escapes).
        let validated_manifest_root = match &manifest.root {
            Some(rel) => {
                let resolved = resolve_path(manifest_dir.join(rel));
                validate_manifest_path(
                    &manifest_path,
                    &manifest_dir,
                    "project.root",
                    rel,
                    &resolved,
                    true,
                )?;
                Some(resolved)
            }
            None => None,
        };
        let validated_manifest_entry = match &manifest.entry {
            Some(rel) => {
                let resolved = resolve_path(manifest_dir.join(rel));
                validate_manifest_path(
                    &manifest_path,
                    &manifest_dir,
                    "project.entry",
                    rel,
                    &resolved,
                    false,
                )?;
                Some(resolved)
            }
            None => None,
        };

        let root_dir = if let Some(override_root) = root_override {
            resolve_path(override_root.to_path_buf())
        } else if let Some(manifest_root) = validated_manifest_root {
            manifest_root
        } else {
            resolve_path(manifest_dir.join("src"))
        };

        let entry_file = if target_is_source_file {
            Some(resolved_target)
        } else if let Some(manifest_entry) = validated_manifest_entry {
            Some(manifest_entry)
        } else {
            let default_entry = root_dir.join("main.neo");
            if provider.exists(&default_entry) && !provider.is_dir(&default_entry) {
                Some(resolve_path(default_entry))
            } else {
                None
            }
        };

        Ok(ProjectConfig {
            project_dir: manifest_dir,
            manifest_path: Some(manifest_path),
            root_dir,
            entry_file,
        })
    } else {
        let project_dir = start_dir.clone();
        let root_dir = if let Some(override_root) = root_override {
            resolve_path(override_root.to_path_buf())
        } else {
            start_dir
        };

        let entry_file = if target_is_source_file {
            Some(resolved_target)
        } else {
            let default_entry = root_dir.join("main.neo");
            if provider.exists(&default_entry) && !provider.is_dir(&default_entry) {
                Some(resolve_path(default_entry))
            } else {
                None
            }
        };

        Ok(ProjectConfig {
            project_dir,
            manifest_path: None,
            root_dir,
            entry_file,
        })
    }
}
