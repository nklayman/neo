use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use neo_workspace::{
    MANIFEST_FILE_NAME, VERSION_FILE_NAME, extract_manifest_neo_version, normalize_lexical_path,
    normalize_neo_version, parse_version_file,
};

use crate::update::{
    TOOLCHAIN_ACTIVE_ENV, UpdateEnv, UpdateLock, display_version, env_truthy, fetch_manifest,
    install_binary_to_path, is_cached_version_path, is_dev_build_path, non_empty_env,
    normalize_tag,
};

const CACHE_LOCK_RETRY_MS: u64 = 50;
const CACHE_LOCK_MAX_RETRIES: usize = 600;
const CACHE_DOWNLOAD_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionSource {
    EnvVar,
    VersionFile(PathBuf),
    Manifest(PathBuf),
}

impl VersionSource {
    fn describe(&self) -> String {
        match self {
            VersionSource::EnvVar => "from NEO_VERSION".to_string(),
            VersionSource::VersionFile(p) => format!("from {}", p.display()),
            VersionSource::Manifest(p) => format!("from {}", p.display()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedVersion {
    pub version: String,
    pub source: VersionSource,
}

#[derive(Debug, Clone)]
pub struct ToolchainEnv {
    pub update: UpdateEnv,
    pub cwd: PathBuf,
    pub env_version: Option<String>,
    pub disabled: bool,
    pub force_dispatch: bool,
}

impl ToolchainEnv {
    pub fn from_process() -> Self {
        let update = UpdateEnv::from_process();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let env_version = non_empty_env("NEO_VERSION");
        let disabled = env_truthy("NEO_NO_TOOLCHAIN")
            || env_version
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case("system"));
        let force_dispatch = env_truthy("NEO_FORCE_TOOLCHAIN");

        Self {
            update,
            cwd,
            env_version,
            disabled,
            force_dispatch,
        }
    }
}

/// Resolves and delegates execution to a project-pinned `neo` version when it differs
/// from the running binary. Returns `Some(exit_code)` when delegation took over or failed.
pub fn maybe_delegate_to_pinned_version<W: Write>(
    args: &[OsString],
    stderr: &mut W,
) -> Option<i32> {
    let env = ToolchainEnv::from_process();
    if should_skip_dispatch(args, &env) {
        return None;
    }

    let pinned = match discover_pinned_version(&env, args) {
        Ok(Some(p)) => p,
        Ok(None) => return None,
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            return Some(1);
        }
    };

    if display_version(&pinned.version) == display_version(&env.update.current_version) {
        return None;
    }

    let allow_progress = should_print_install_progress(args);
    let bin_path = match ensure_cached_version(&env, &pinned, stderr, allow_progress) {
        Ok(p) => p,
        Err(err) => {
            let _ = writeln!(
                stderr,
                "error: failed to prepare neo v{} ({}): {err}",
                display_version(&pinned.version),
                pinned.source.describe()
            );
            return Some(1);
        }
    };

    let tag = normalize_tag(&pinned.version);
    delegate_exec(&bin_path, args, &tag, stderr)
}

#[cfg(unix)]
fn delegate_exec<W: Write>(
    bin_path: &Path,
    args: &[OsString],
    tag: &str,
    stderr: &mut W,
) -> Option<i32> {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(bin_path);
    if args.len() > 1 {
        cmd.args(&args[1..]);
    }
    cmd.env(TOOLCHAIN_ACTIVE_ENV, tag);
    let err = cmd.exec();
    let _ = writeln!(
        stderr,
        "error: failed to execute `{}`: {err}",
        bin_path.display()
    );
    Some(1)
}

#[cfg(windows)]
fn delegate_exec<W: Write>(
    bin_path: &Path,
    args: &[OsString],
    tag: &str,
    stderr: &mut W,
) -> Option<i32> {
    use std::process::Stdio;

    let mut cmd = Command::new(bin_path);
    if args.len() > 1 {
        cmd.args(&args[1..]);
    }
    cmd.env(TOOLCHAIN_ACTIVE_ENV, tag)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match cmd.status() {
        Ok(status) => Some(status.code().unwrap_or(1)),
        Err(err) => {
            let _ = writeln!(
                stderr,
                "error: failed to execute `{}`: {err}",
                bin_path.display()
            );
            Some(1)
        }
    }
}

/// Returns `true` if project version dispatch should be skipped for this invocation.
pub fn should_skip_dispatch(args: &[OsString], env: &ToolchainEnv) -> bool {
    if env.disabled
        || env.update.toolchain_active
        || is_cached_version_path(&env.update.current_exe)
    {
        return true;
    }
    if !env.force_dispatch && is_dev_build_path(&env.update.current_exe) {
        return true;
    }

    let mut subcommand: Option<String> = None;
    for arg_os in args.iter().skip(1) {
        let arg = arg_os.to_string_lossy();
        if matches!(arg.as_ref(), "--help" | "-h") {
            return true;
        }
        if subcommand.is_none() && !arg.starts_with('-') {
            subcommand = Some(arg.into_owned());
        }
    }

    matches!(subcommand.as_deref(), Some("update") | Some("doc-hovers"))
}

/// Returns `false` when installer progress messages must not be printed to stderr.
pub fn should_print_install_progress(args: &[OsString]) -> bool {
    let mut iter = args.iter().skip(1).peekable();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os.to_string_lossy();
        if matches!(
            arg.as_ref(),
            "--interactive" | "--quiet" | "--message-format=json"
        ) {
            return false;
        }
        if arg == "--message-format"
            && let Some(next) = iter.peek()
            && next.to_string_lossy().eq_ignore_ascii_case("json")
        {
            return false;
        }
    }
    true
}

fn takes_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--root"
            | "--color"
            | "--message-format"
            | "--z3-timeout"
            | "--z3-rlimit"
            | "--format"
            | "--out"
            | "--top"
            | "--cycles"
            | "--reset-cycles"
            | "--clock"
            | "--wave"
            | "--vcd"
            | "--cxx"
            | "--tb"
            | "--bench"
            | "--to-vcd"
            | "--start"
            | "--count"
    )
}

/// Infers the starting directory for `.neo-version` / `neo.toml` lookup from CLI arguments.
pub fn infer_search_start_dir(args: &[OsString], cwd: &Path) -> PathBuf {
    let mut iter = args.iter().skip(1).peekable();
    let mut subcommand: Option<String> = None;
    for arg_os in iter.by_ref() {
        let arg = arg_os.to_string_lossy();
        if !arg.starts_with('-') {
            subcommand = Some(arg.into_owned());
            break;
        }
    }

    if !matches!(
        subcommand.as_deref(),
        Some("check") | Some("build") | Some("sim") | Some("test") | Some("wave")
    ) {
        return cwd.to_path_buf();
    }

    let mut target_arg: Option<PathBuf> = None;
    while let Some(arg_os) = iter.next() {
        let arg = arg_os.to_string_lossy();
        if arg == "--" {
            if let Some(next) = iter.next() {
                target_arg = Some(PathBuf::from(next));
            }
            break;
        }
        if arg.starts_with('-') {
            if !arg.contains('=') && takes_value_flag(arg.as_ref()) {
                let _ = iter.next();
            }
            continue;
        }
        target_arg = Some(PathBuf::from(arg_os));
        break;
    }

    let Some(raw_target) = target_arg else {
        return cwd.to_path_buf();
    };
    let candidate = if raw_target.is_absolute() {
        raw_target
    } else {
        cwd.join(raw_target)
    };
    if candidate.is_dir() {
        return candidate;
    }

    let mut cur = candidate.parent();
    while let Some(dir) = cur {
        if !dir.as_os_str().is_empty() && dir.is_dir() {
            return dir.to_path_buf();
        }
        cur = dir.parent();
    }
    cwd.to_path_buf()
}

/// Resolves the pinned Neo version from `NEO_VERSION`, `.neo-version`, or `neo.toml`.
pub fn discover_pinned_version(
    env: &ToolchainEnv,
    args: &[OsString],
) -> Result<Option<PinnedVersion>, String> {
    if env.disabled {
        return Ok(None);
    }

    if let Some(ref raw) = env.env_version {
        let version = normalize_neo_version(raw).ok_or_else(|| {
            format!("invalid NEO_VERSION `{raw}`; expected SemVer like `0.2.0`")
        })?;
        return Ok(Some(PinnedVersion {
            version,
            source: VersionSource::EnvVar,
        }));
    }

    let start_dir = infer_search_start_dir(args, &env.cwd);
    let resolved_start = fs::canonicalize(&start_dir)
        .unwrap_or_else(|_| normalize_lexical_path(&start_dir));

    for dir in resolved_start.ancestors() {
        let version_file = dir.join(VERSION_FILE_NAME);
        if version_file.is_file() {
            let text = fs::read_to_string(&version_file).map_err(|e| {
                format!("failed to read `{}`: {e}", version_file.display())
            })?;
            match parse_version_file(&text) {
                Ok(Some(version)) => {
                    return Ok(Some(PinnedVersion {
                        version,
                        source: VersionSource::VersionFile(version_file),
                    }));
                }
                Ok(None) => {}
                Err(msg) => {
                    return Err(format!(
                        "invalid `{}`: {msg}",
                        version_file.display()
                    ));
                }
            }
        }

        let manifest_file = dir.join(MANIFEST_FILE_NAME);
        if manifest_file.is_file() {
            let text = fs::read_to_string(&manifest_file).map_err(|e| {
                format!("failed to read `{}`: {e}", manifest_file.display())
            })?;
            match extract_manifest_neo_version(&manifest_file, &text) {
                Ok(Some(version)) => {
                    return Ok(Some(PinnedVersion {
                        version,
                        source: VersionSource::Manifest(manifest_file),
                    }));
                }
                Ok(None) => {}
                Err(err) => return Err(err.to_string()),
            }
        }
    }

    Ok(None)
}

/// Returns the expected cache path `<state_dir>/versions/v<version>/neo[.exe]`.
pub fn cached_binary_path(state_dir: &Path, version: &str, target_triple: &str) -> PathBuf {
    let tag = normalize_tag(version);
    let bin_name = if target_triple.contains("windows") {
        "neo.exe"
    } else {
        "neo"
    };
    state_dir.join("versions").join(tag).join(bin_name)
}

/// Ensures the requested Neo release binary is cached locally, downloading and verifying it if missing.
pub fn ensure_cached_version<W: Write>(
    env: &ToolchainEnv,
    pinned: &PinnedVersion,
    stderr: &mut W,
    allow_progress: bool,
) -> Result<PathBuf, String> {
    let state_dir = env.update.state_dir.as_deref().ok_or_else(|| {
        "cannot determine state directory for toolchain cache (set HOME or NEO_STATE_DIR)"
            .to_string()
    })?;
    let cached_bin = cached_binary_path(
        state_dir,
        &pinned.version,
        &env.update.target_triple,
    );
    if cached_bin.is_file() {
        return Ok(cached_bin);
    }

    let tag = normalize_tag(&pinned.version);
    let lock_path = state_dir.join("versions").join(format!(".{tag}.lock"));
    let mut lock_opt = None;
    for _ in 0..CACHE_LOCK_MAX_RETRIES {
        if cached_bin.is_file() {
            return Ok(cached_bin);
        }
        if let Some(lock) = UpdateLock::try_acquire_at(&lock_path)? {
            lock_opt = Some(lock);
            break;
        }
        std::thread::sleep(Duration::from_millis(CACHE_LOCK_RETRY_MS));
    }

    let Some(_lock) = lock_opt else {
        return Err(format!(
            "timed out waiting for lock `{}` while preparing neo {tag}",
            lock_path.display()
        ));
    };

    if cached_bin.is_file() {
        return Ok(cached_bin);
    }

    if allow_progress {
        let _ = writeln!(
            stderr,
            "info: installing neo {tag} ({})...",
            pinned.source.describe()
        );
    }

    let manifest = fetch_manifest(
        &env.update,
        Some(&pinned.version),
        CACHE_DOWNLOAD_TIMEOUT_SECS,
    )?;
    let asset = manifest
        .assets
        .get(&env.update.target_triple)
        .ok_or_else(|| {
            format!(
                "release {} does not include a prebuilt binary for `{}`",
                manifest.tag, env.update.target_triple
            )
        })?;

    install_binary_to_path(
        &env.update,
        &manifest,
        asset,
        &cached_bin,
        CACHE_DOWNLOAD_TIMEOUT_SECS,
    )?;

    Ok(cached_bin)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::update::{DEFAULT_CHECK_INTERVAL_SECS, DEFAULT_REPO, ReleaseAsset, ReleaseManifest, sha256_file};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "neo_toolchain_unit_{prefix}_{}_{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn path_to_file_url(path: &Path) -> String {
        let s = path.to_string_lossy().replace('\\', "/");
        if s.starts_with('/') {
            format!("file://{s}")
        } else {
            format!("file:///{s}")
        }
    }

    fn test_env(dir: &Path, cwd: &Path) -> ToolchainEnv {
        ToolchainEnv {
            update: UpdateEnv {
                current_version: "0.1.0".to_string(),
                target_triple: "x86_64-unknown-linux-gnu".to_string(),
                current_exe: dir.join("bin/neo"),
                state_dir: Some(dir.join("state")),
                release_base_url: Some(path_to_file_url(&dir.join("release"))),
                repo: DEFAULT_REPO.to_string(),
                no_auto_update: false,
                in_ci: false,
                force_auto_update: false,
                toolchain_active: false,
                check_interval_secs: DEFAULT_CHECK_INTERVAL_SECS,
                now_epoch: 1_700_000_000,
            },
            cwd: cwd.to_path_buf(),
            env_version: None,
            disabled: false,
            force_dispatch: true,
        }
    }

    fn create_versioned_mock_release(
        release_root: &Path,
        tag: &str,
        version: &str,
        target: &str,
        corrupt_sha: bool,
    ) {
        let ver_dir = release_root.join(tag);
        let stage = ver_dir.join("stage");
        fs::create_dir_all(&stage).unwrap();
        let bin_name = if target.contains("windows") {
            "neo.exe"
        } else {
            "neo"
        };
        let bin_path = stage.join(bin_name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&bin_path, format!("#!/bin/sh\necho \"neo {version}\"\n")).unwrap();
            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        {
            fs::copy(std::env::current_exe().unwrap(), &bin_path).unwrap();
        }

        let asset_name = format!("neo-{tag}-{target}.tar.gz");
        let asset_path = ver_dir.join(&asset_name);
        let tar_cmd = if cfg!(windows) { "tar.exe" } else { "tar" };
        let status = Command::new(tar_cmd)
            .args(["-czf"])
            .arg(&asset_path)
            .arg("-C")
            .arg(&stage)
            .arg(bin_name)
            .status()
            .unwrap();
        assert!(status.success());

        let mut sha = sha256_file(&asset_path).unwrap();
        if corrupt_sha {
            sha = "0".repeat(64);
        }

        let manifest = ReleaseManifest {
            tag: tag.to_string(),
            version: version.to_string(),
            assets: BTreeMap::from([(
                target.to_string(),
                ReleaseAsset {
                    name: asset_name,
                    sha256: sha,
                },
            )]),
        };
        let json = serde_json::to_string_pretty(&manifest).unwrap();
        fs::write(ver_dir.join("release.json"), json).unwrap();
    }

    #[test]
    fn resolves_pin_precedence_and_walks_past_unpinned_manifest() {
        let dir = TestDir::new("precedence");
        let repo = dir.path().join("repo");
        let child = repo.join("crates/subproj");
        let nested_src = child.join("src");
        fs::create_dir_all(&nested_src).unwrap();
        fs::write(nested_src.join("main.neo"), "").unwrap();

        // Root has `.neo-version`; child has `neo.toml` without `neo` field.
        fs::write(repo.join(".neo-version"), "v0.9.0\n").unwrap();
        fs::write(child.join("neo.toml"), "[project]\nroot = \"src\"\n").unwrap();

        let env = test_env(dir.path(), repo.as_path());
        let args = os_args(&["neo", "check", "--color", "never", "crates/subproj/src/main.neo"]);
        let pinned = discover_pinned_version(&env, &args).unwrap().unwrap();
        assert_eq!(pinned.version, "0.9.0");
        assert!(matches!(pinned.source, VersionSource::VersionFile(_)));

        // Adding `neo = "0.4.0"` to child `neo.toml` overrides the parent `.neo-version`.
        fs::write(
            child.join("neo.toml"),
            "[project]\nroot = \"src\"\nneo = \"0.4.0\"\n",
        )
        .unwrap();
        let pinned = discover_pinned_version(&env, &args).unwrap().unwrap();
        assert_eq!(pinned.version, "0.4.0");
        assert!(matches!(pinned.source, VersionSource::Manifest(_)));

        // Adding `.neo-version` in child overrides child `neo.toml`.
        fs::write(child.join(".neo-version"), "0.5.0\n").unwrap();
        let pinned = discover_pinned_version(&env, &args).unwrap().unwrap();
        assert_eq!(pinned.version, "0.5.0");
        assert!(matches!(pinned.source, VersionSource::VersionFile(_)));

        // `NEO_VERSION` overrides both files.
        let mut env_override = env.clone();
        env_override.env_version = Some("v0.6.1".to_string());
        let pinned = discover_pinned_version(&env_override, &args)
            .unwrap()
            .unwrap();
        assert_eq!(pinned.version, "0.6.1");
        assert_eq!(pinned.source, VersionSource::EnvVar);

        // Disabled / `NEO_VERSION=system` returns None.
        let mut disabled = env.clone();
        disabled.disabled = true;
        assert_eq!(discover_pinned_version(&disabled, &args).unwrap(), None);
    }

    #[test]
    fn infers_search_start_dir_across_flags() {
        let dir = TestDir::new("args");
        let proj = dir.path().join("proj");
        let src = proj.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("main.neo"), "").unwrap();

        let args = os_args(&[
            "neo",
            "build",
            "--format",
            "sv",
            "--out",
            "build/out.sv",
            "--top",
            "Top",
            "proj/src/main.neo",
        ]);
        assert_eq!(infer_search_start_dir(&args, dir.path()), src);

        let args_eq = os_args(&["neo", "check", "--color=never", "proj"]);
        assert_eq!(infer_search_start_dir(&args_eq, dir.path()), proj);

        let args_lsp = os_args(&["neo", "lsp", "--stdio"]);
        assert_eq!(infer_search_start_dir(&args_lsp, &proj), proj);

        let args_ver = os_args(&["neo", "--version"]);
        assert_eq!(infer_search_start_dir(&args_ver, &proj), proj);
    }

    #[test]
    fn skip_dispatch_filters_commands_and_guard_flags() {
        let dir = TestDir::new("skip");
        let mut env = test_env(dir.path(), dir.path());
        env.force_dispatch = false;

        assert!(!should_skip_dispatch(&os_args(&["neo", "check"]), &env));
        assert!(!should_skip_dispatch(&os_args(&["neo", "build"]), &env));
        assert!(!should_skip_dispatch(&os_args(&["neo", "lsp"]), &env));
        assert!(!should_skip_dispatch(&os_args(&["neo", "--version"]), &env));
        assert!(!should_skip_dispatch(&os_args(&["neo", "-V"]), &env));

        assert!(should_skip_dispatch(&os_args(&["neo", "update"]), &env));
        assert!(should_skip_dispatch(
            &os_args(&["neo", "doc-hovers", "--catalog"]),
            &env
        ));
        assert!(should_skip_dispatch(&os_args(&["neo", "--help"]), &env));
        assert!(should_skip_dispatch(
            &os_args(&["neo", "check", "-h"]),
            &env
        ));

        let mut dev_env = env.clone();
        dev_env.update.current_exe = PathBuf::from("/repo/target/debug/neo");
        assert!(should_skip_dispatch(&os_args(&["neo", "check"]), &dev_env));

        let mut active_env = env.clone();
        active_env.update.toolchain_active = true;
        assert!(should_skip_dispatch(
            &os_args(&["neo", "check"]),
            &active_env
        ));

        let mut cached_env = env;
        cached_env.update.current_exe = PathBuf::from("/home/dev/.neo/versions/v0.2.0/neo");
        assert!(should_skip_dispatch(
            &os_args(&["neo", "check"]),
            &cached_env
        ));
    }

    #[cfg(unix)]
    #[test]
    fn caches_and_reuses_pinned_release_and_rejects_corrupt_checksum() {
        let dir = TestDir::new("cache");
        let release_root = dir.path().join("release");
        create_versioned_mock_release(
            &release_root,
            "v0.2.0",
            "0.2.0",
            "x86_64-unknown-linux-gnu",
            false,
        );
        create_versioned_mock_release(
            &release_root,
            "v0.2.1",
            "0.2.1",
            "x86_64-unknown-linux-gnu",
            true,
        );

        let env = test_env(dir.path(), dir.path());
        let pinned_ok = PinnedVersion {
            version: "0.2.0".to_string(),
            source: VersionSource::Manifest(dir.path().join("neo.toml")),
        };

        let mut err = Vec::new();
        let bin = ensure_cached_version(&env, &pinned_ok, &mut err, true).unwrap();
        assert!(bin.is_file());
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("installing neo v0.2.0"));

        let out = Command::new(&bin).arg("--version").output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "neo 0.2.0");

        // Deleting the release directory proves the second call hits the local cache directly.
        fs::remove_dir_all(release_root.join("v0.2.0")).unwrap();
        let mut err2 = Vec::new();
        let bin2 = ensure_cached_version(&env, &pinned_ok, &mut err2, true).unwrap();
        assert_eq!(bin, bin2);
        assert!(err2.is_empty());

        // Corrupted checksum must fail without leaving a cached binary behind.
        let pinned_bad = PinnedVersion {
            version: "0.2.1".to_string(),
            source: VersionSource::VersionFile(dir.path().join(".neo-version")),
        };
        let mut err3 = Vec::new();
        let res = ensure_cached_version(&env, &pinned_bad, &mut err3, false);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("checksum mismatch"));
        assert!(!cached_binary_path(env.update.state_dir.as_deref().unwrap(), "0.2.1", &env.update.target_triple).exists());
    }
}
