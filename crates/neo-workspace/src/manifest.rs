use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use crate::source::{SourceProvider, normalize_lexical_path};

pub const MANIFEST_FILE_NAME: &str = "neo.toml";
pub const VERSION_FILE_NAME: &str = ".neo-version";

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
    pub neo: Option<String>,
}

/// Discovered project layout for a target file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub project_dir: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub root_dir: PathBuf,
    pub entry_file: Option<PathBuf>,
    pub neo_version: Option<String>,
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

fn parse_manifest_path_field(
    manifest_path: &Path,
    manifest_dir: &Path,
    project_table: &toml::Table,
    key: &str,
    allow_equal: bool,
) -> Result<Option<String>, ManifestError> {
    let Some(val) = project_table.get(key) else {
        return Ok(None);
    };
    let field = format!("project.{key}");
    let raw = val.as_str().ok_or_else(|| ManifestError::InvalidSchema {
        path: manifest_path.to_path_buf(),
        message: format!("`{field}` must be a string"),
    })?;
    if raw.trim().is_empty() {
        return Err(ManifestError::InvalidSchema {
            path: manifest_path.to_path_buf(),
            message: format!("`{field}` must not be empty"),
        });
    }
    let lexical = normalize_lexical_path(&manifest_dir.join(raw));
    validate_manifest_path(
        manifest_path,
        manifest_dir,
        &field,
        raw,
        &lexical,
        allow_equal,
    )?;
    Ok(Some(raw.to_string()))
}

/// Validates and normalizes a Neo toolchain version pin (`major.minor.patch[-prerelease]`,
/// with optional leading `v`/`V`), returning the normalized version without `v`.
pub fn normalize_neo_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if without_v.is_empty()
        || without_v.contains(char::is_whitespace)
        || without_v.contains('/')
        || without_v.contains('\\')
        || without_v.contains("..")
    {
        return None;
    }

    let (core, pre_opt) = match without_v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_v, None),
    };

    let mut core_parts = core.split('.');
    let major = core_parts.next().and_then(parse_ascii_u64)?;
    let minor = core_parts.next().and_then(parse_ascii_u64)?;
    let patch = core_parts.next().and_then(parse_ascii_u64)?;
    if core_parts.next().is_some() {
        return None;
    }

    match pre_opt {
        None => Some(format!("{major}.{minor}.{patch}")),
        Some(pre) => {
            if pre.is_empty() {
                return None;
            }
            for seg in pre.split('.') {
                if seg.is_empty()
                    || !seg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
            }
            Some(format!("{major}.{minor}.{patch}-{pre}"))
        }
    }
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Parses a `.neo-version` file, ignoring blank lines and `#` comments.
pub fn parse_version_file(source: &str) -> Result<Option<String>, String> {
    let mut found: Option<&str> = None;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if found.is_some() {
            return Err("expected a single version line in .neo-version".to_string());
        }
        found = Some(trimmed);
    }

    let Some(raw) = found else {
        return Ok(None);
    };
    normalize_neo_version(raw)
        .map(Some)
        .ok_or_else(|| format!("invalid Neo version `{raw}`; expected SemVer like `0.2.0`"))
}

fn parse_project_neo_value(
    path: &Path,
    project_table: &toml::Table,
) -> Result<Option<String>, ManifestError> {
    let Some(val) = project_table.get("neo") else {
        return Ok(None);
    };
    let raw = val.as_str().ok_or_else(|| ManifestError::InvalidSchema {
        path: path.to_path_buf(),
        message: "`project.neo` must be a string".to_string(),
    })?;
    if raw.trim().is_empty() {
        return Err(ManifestError::InvalidSchema {
            path: path.to_path_buf(),
            message: "`project.neo` must not be empty".to_string(),
        });
    }
    let normalized =
        normalize_neo_version(raw).ok_or_else(|| ManifestError::InvalidSchema {
            path: path.to_path_buf(),
            message: format!(
                "invalid `project.neo` version `{raw}`; expected SemVer like `0.2.0`"
            ),
        })?;
    Ok(Some(normalized))
}

/// Extracts and validates `[project].neo` from a `neo.toml` string without failing on
/// unrelated malformed TOML syntax (which normal workspace loading reports).
pub fn extract_manifest_neo_version(
    path: &Path,
    source: &str,
) -> Result<Option<String>, ManifestError> {
    let Ok(table) = toml::from_str::<toml::Table>(source) else {
        return Ok(None);
    };
    let Some(project_val) = table.get("project") else {
        return Ok(None);
    };
    let Some(project_table) = project_val.as_table() else {
        return Ok(None);
    };
    parse_project_neo_value(path, project_table)
}

impl ProjectManifest {
    /// Parses a `neo.toml` string, rejecting unknown keys, malformed TOML, and escaping paths.
    pub fn parse(path: &Path, source: &str) -> Result<Self, ManifestError> {
        let table: toml::Table =
            toml::from_str(source).map_err(|err| ManifestError::ParseError {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?;

        for key in table.keys() {
            if matches!(key.as_str(), "root" | "entry" | "neo") {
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
                if !matches!(key.as_str(), "root" | "entry" | "neo") {
                    return Err(ManifestError::InvalidSchema {
                        path: path.to_path_buf(),
                        message: format!(
                            "unknown key `project.{key}` in manifest; supported keys are `root`, `entry`, and `neo`"
                        ),
                    });
                }
            }

            manifest.root =
                parse_manifest_path_field(path, &manifest_dir, project_table, "root", true)?;
            manifest.entry =
                parse_manifest_path_field(path, &manifest_dir, project_table, "entry", false)?;
            manifest.neo = parse_project_neo_value(path, project_table)?;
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

    let (
        project_dir,
        manifest_path,
        validated_manifest_root,
        validated_manifest_entry,
        manifest_neo_version,
    ) =
        if let Some((manifest_dir, manifest_path)) = found_manifest {
            let text = provider
                .read_to_string(&manifest_path)
                .ok_or_else(|| ManifestError::ReadFailed {
                    path: manifest_path.clone(),
                })?;
            let manifest = ProjectManifest::parse(&manifest_path, &text)?;

            // Enforce that resolved `root` and `entry` paths in `neo.toml` stay within `manifest_dir`
            // (including after canonicalization, to prevent symlink escapes).
            let validate_opt = |field: &str,
                                rel: Option<&str>,
                                allow_equal: bool|
             -> Result<Option<PathBuf>, ManifestError> {
                let Some(rel) = rel else {
                    return Ok(None);
                };
                let resolved = resolve_path(manifest_dir.join(rel));
                validate_manifest_path(
                    &manifest_path,
                    &manifest_dir,
                    field,
                    rel,
                    &resolved,
                    allow_equal,
                )?;
                Ok(Some(resolved))
            };
            let validated_root = validate_opt("project.root", manifest.root.as_deref(), true)?;
            let validated_entry = validate_opt("project.entry", manifest.entry.as_deref(), false)?;
            (
                manifest_dir,
                Some(manifest_path),
                validated_root,
                validated_entry,
                manifest.neo,
            )
        } else {
            (start_dir, None, None, None, None)
        };

    let root_dir = if let Some(override_root) = root_override {
        resolve_path(override_root.to_path_buf())
    } else if let Some(manifest_root) = validated_manifest_root {
        manifest_root
    } else if manifest_path.is_some() {
        resolve_path(project_dir.join("src"))
    } else {
        project_dir.clone()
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
        project_dir,
        manifest_path,
        root_dir,
        entry_file,
        neo_version: manifest_neo_version,
    })
}
