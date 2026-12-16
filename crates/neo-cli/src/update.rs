use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

/// Effective version reported by `neo --version` and compared during updates.
///
/// Release CI sets `NEO_RELEASE_VERSION` from the git tag so the binary reports
/// the release version even if `Cargo.toml` was not bumped beforehand.
pub const VERSION: &str = match option_env!("NEO_RELEASE_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

/// Cargo target triple compiled into this binary (e.g. `x86_64-unknown-linux-gnu`).
pub const TARGET_TRIPLE: &str = env!("NEO_TARGET_TRIPLE");

/// Default GitHub repository hosting official Neo releases.
pub const DEFAULT_REPO: &str = "nklayman/neo";

/// Default interval between automatic background update checks (24 hours).
pub const DEFAULT_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Environment variable set when delegating execution to a cached project-pinned binary.
pub const TOOLCHAIN_ACTIVE_ENV: &str = "NEO_TOOLCHAIN_ACTIVE";

const LOCK_STALE_SECS: u64 = 10 * 60;
const INTERACTIVE_DOWNLOAD_TIMEOUT_SECS: u64 = 120;
const BACKGROUND_DOWNLOAD_TIMEOUT_SECS: u64 = 30;
static STAGED_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AutoUpdateMode {
    On,
    Off,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Check whether a newer release is available without installing it.
    #[arg(long)]
    pub check: bool,

    /// Install a specific release version or tag (e.g. `0.2.0` or `v0.2.0`).
    #[arg(long, value_name = "VERSION")]
    pub version: Option<String>,

    /// Reinstall even if already running the target version.
    #[arg(long)]
    pub force: bool,

    /// Suppress non-error status output.
    #[arg(long)]
    pub quiet: bool,

    /// Enable or disable automatic background updates (`on` or `off`).
    #[arg(long, value_enum, value_name = "MODE")]
    pub auto: Option<AutoUpdateMode>,

    /// Internal detached background update check mode.
    #[arg(long, hide = true)]
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<Vec<PreId>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreId {
    Numeric(u64),
    Alpha(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (PreId::Numeric(a), PreId::Numeric(b)) => a.cmp(b),
            (PreId::Numeric(_), PreId::Alpha(_)) => Ordering::Less,
            (PreId::Alpha(_), PreId::Numeric(_)) => Ordering::Greater,
            (PreId::Alpha(a), PreId::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let core = (self.major, self.minor, self.patch).cmp(&(
            other.major,
            other.minor,
            other.patch,
        ));
        if core != Ordering::Equal {
            return core;
        }
        match (&self.pre, &other.pre) {
            (None, None) => Ordering::Equal,
            // A normal release has higher precedence than a pre-release.
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a SemVer string with optional leading `v`/`V` and optional `+build` metadata.
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = without_v
        .split_once('+')
        .map_or(without_v, |(before, _)| before);
    let (core, pre_raw) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };

    let mut parts = core.split('.');
    let major = parts.next().and_then(parse_ascii_u64)?;
    let minor = parts.next().and_then(parse_ascii_u64)?;
    let patch = parts.next().and_then(parse_ascii_u64)?;
    if parts.next().is_some() {
        return None;
    }

    let pre = match pre_raw {
        None => None,
        Some("") => return None,
        Some(p) => {
            let mut ids = Vec::new();
            for part in p.split('.') {
                if part.is_empty() {
                    return None;
                }
                if let Some(n) = parse_ascii_u64(part) {
                    ids.push(PreId::Numeric(n));
                } else {
                    ids.push(PreId::Alpha(part.to_string()));
                }
            }
            Some(ids)
        }
    };

    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

pub(crate) fn display_version(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
}

pub(crate) fn normalize_tag(raw: &str) -> String {
    format!("v{}", display_version(raw))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub tag: String,
    pub version: String,
    pub assets: BTreeMap<String, ReleaseAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateNotice {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    #[serde(default = "default_true")]
    pub auto_update: bool,
    #[serde(default)]
    pub last_check_epoch: u64,
    #[serde(default)]
    pub pending_notice: Option<UpdateNotice>,
}

const fn default_true() -> bool {
    true
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            auto_update: true,
            last_check_epoch: 0,
            pending_notice: None,
        }
    }
}

/// Runtime configuration for update checks and installation.
#[derive(Debug, Clone)]
pub struct UpdateEnv {
    pub current_version: String,
    pub target_triple: String,
    pub current_exe: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub release_base_url: Option<String>,
    pub repo: String,
    pub no_auto_update: bool,
    pub in_ci: bool,
    pub force_auto_update: bool,
    pub toolchain_active: bool,
    pub check_interval_secs: u64,
    pub now_epoch: u64,
}

impl UpdateEnv {
    pub fn from_process() -> Self {
        let target_triple = non_empty_env("NEO_TARGET_OVERRIDE")
            .unwrap_or_else(|| TARGET_TRIPLE.to_string());
        let current_exe = std::env::current_exe()
            .ok()
            .map(|p| fs::canonicalize(&p).unwrap_or(p))
            .unwrap_or_default();
        let state_dir = non_empty_env("NEO_STATE_DIR")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".neo")));
        let release_base_url = non_empty_env("NEO_RELEASE_BASE_URL");
        let repo = non_empty_env("NEO_REPO").unwrap_or_else(|| DEFAULT_REPO.to_string());
        let no_auto_update = env_truthy("NEO_NO_AUTO_UPDATE");
        let in_ci = env_truthy("CI");
        let force_auto_update = env_truthy("NEO_FORCE_AUTO_UPDATE");
        let toolchain_active = non_empty_env(TOOLCHAIN_ACTIVE_ENV).is_some();
        let check_interval_secs = non_empty_env("NEO_AUTO_UPDATE_INTERVAL_SECS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_CHECK_INTERVAL_SECS);
        let now_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        Self {
            current_version: VERSION.to_string(),
            target_triple,
            current_exe,
            state_dir,
            release_base_url,
            repo,
            no_auto_update,
            in_ci,
            force_auto_update,
            toolchain_active,
            check_interval_secs,
            now_epoch,
        }
    }
}

pub(crate) fn non_empty_env(name: &str) -> Option<String> {
    let val = std::env::var(name).ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn env_truthy(name: &str) -> bool {
    let Some(val) = non_empty_env(name) else {
        return false;
    };
    !matches!(val.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off")
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = non_empty_env("USERPROFILE") {
            return Some(PathBuf::from(profile));
        }
        if let (Some(drive), Some(path)) = (non_empty_env("HOMEDRIVE"), non_empty_env("HOMEPATH")) {
            return Some(PathBuf::from(format!("{drive}{path}")));
        }
        non_empty_env("HOME").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        non_empty_env("HOME").map(PathBuf::from)
    }
}

/// Returns `true` when `exe_path` looks like a local Cargo `target/{debug,release}` artifact.
pub fn is_dev_build_path(exe_path: &Path) -> bool {
    let raw = exe_path.to_string_lossy();
    let segs: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    for (i, seg) in segs.iter().enumerate() {
        if !seg.eq_ignore_ascii_case("target") {
            continue;
        }
        if let Some(next) = segs.get(i + 1)
            && (next.eq_ignore_ascii_case("debug") || next.eq_ignore_ascii_case("release"))
            && segs.len() > i + 2
        {
            return true;
        }
        if let Some(next2) = segs.get(i + 2)
            && (next2.eq_ignore_ascii_case("debug") || next2.eq_ignore_ascii_case("release"))
            && segs.len() > i + 3
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `exe_path` points inside a cached project-version directory
/// (`.../versions/v<version>/neo[.exe]`).
pub fn is_cached_version_path(exe_path: &Path) -> bool {
    let raw = exe_path.to_string_lossy();
    let segs: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    for (i, seg) in segs.iter().enumerate() {
        if seg.eq_ignore_ascii_case("versions")
            && let Some(ver_seg) = segs.get(i + 1)
            && (ver_seg.starts_with('v') || ver_seg.starts_with('V'))
            && segs.len() > i + 2
        {
            return true;
        }
    }
    false
}

/// Runs the auto-update startup hook (prints any pending notice and spawns a detached check).
pub fn maybe_run_auto_update_hook<W: Write>(args: &[OsString], stderr: &mut W) {
    let env = UpdateEnv::from_process();
    #[cfg(windows)]
    cleanup_stale_windows_backup(&env.current_exe);

    if env.toolchain_active || is_cached_version_path(&env.current_exe) {
        return;
    }

    let Some(ref state_dir) = env.state_dir else {
        return;
    };
    let mut state = load_state(state_dir);

    let stderr_is_tty = std::io::stderr().is_terminal();
    if let Some(notice) = state.pending_notice.as_ref()
        && should_print_notice(args, stderr_is_tty)
    {
        let _ = writeln!(
            stderr,
            "note: neo automatically updated from v{} to v{} (disable with 'neo update --auto off' or NEO_NO_AUTO_UPDATE=1)",
            display_version(&notice.from),
            display_version(&notice.to)
        );
        state.pending_notice = None;
        let _ = save_state(state_dir, &state);
    }

    if should_spawn_background_check(args, &env, &state) {
        // Record the check timestamp before spawning so concurrent invocations do not stampede.
        state.last_check_epoch = env.now_epoch;
        if save_state(state_dir, &state).is_ok() {
            let _ = Command::new(&env.current_exe)
                .args(["update", "--background"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

#[cfg(windows)]
fn cleanup_stale_windows_backup(current_exe: &Path) {
    if current_exe.as_os_str().is_empty() {
        return;
    }
    let backup = windows_old_exe_path(current_exe);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
}

#[cfg(windows)]
fn windows_old_exe_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

fn inspect_cli_args(args: &[OsString]) -> (Option<String>, bool, bool, bool) {
    let mut subcommand: Option<String> = None;
    let mut has_help_or_version = false;
    let mut has_interactive = false;
    let mut has_json_format = false;

    let mut iter = args.iter().skip(1).peekable();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os.to_string_lossy();
        if matches!(arg.as_ref(), "--help" | "-h" | "--version" | "-V") {
            has_help_or_version = true;
        } else if arg == "--interactive" {
            has_interactive = true;
        } else if arg == "--message-format=json" {
            has_json_format = true;
        } else if arg == "--message-format"
            && let Some(next) = iter.peek()
            && next.to_string_lossy().eq_ignore_ascii_case("json")
        {
            has_json_format = true;
        } else if subcommand.is_none() && !arg.starts_with('-') {
            subcommand = Some(arg.into_owned());
        }
    }

    (
        subcommand,
        has_help_or_version,
        has_interactive,
        has_json_format,
    )
}

pub fn should_print_notice(args: &[OsString], stderr_is_terminal: bool) -> bool {
    if !stderr_is_terminal {
        return false;
    }
    let (subcommand, has_help_or_version, has_interactive, has_json_format) =
        inspect_cli_args(args);
    if has_help_or_version || has_interactive || has_json_format {
        return false;
    }
    !matches!(
        subcommand.as_deref(),
        None | Some("lsp") | Some("update") | Some("doc-hovers")
    )
}

pub fn should_spawn_background_check(
    args: &[OsString],
    env: &UpdateEnv,
    state: &UpdateState,
) -> bool {
    if env.no_auto_update
        || env.in_ci
        || env.toolchain_active
        || !state.auto_update
    {
        return false;
    }
    if env.state_dir.is_none() || env.current_exe.as_os_str().is_empty() {
        return false;
    }
    if is_cached_version_path(&env.current_exe)
        || (!env.force_auto_update && is_dev_build_path(&env.current_exe))
    {
        return false;
    }
    let (subcommand, has_help_or_version, _, _) = inspect_cli_args(args);
    if has_help_or_version
        || matches!(
            subcommand.as_deref(),
            None | Some("update") | Some("doc-hovers")
        )
    {
        return false;
    }
    env.now_epoch.saturating_sub(state.last_check_epoch) >= env.check_interval_secs
}

/// Executes `neo update` using the current process environment.
pub fn run_update<W1: Write, W2: Write>(
    args: &UpdateArgs,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    let env = UpdateEnv::from_process();
    run_update_with_env(args, &env, stdout, stderr)
}

/// Executes `neo update` using an explicit `UpdateEnv` (used by tests).
pub fn run_update_with_env<W1: Write, W2: Write>(
    args: &UpdateArgs,
    env: &UpdateEnv,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32 {
    if args.background {
        let _ = run_background_update(env);
        return 0;
    }

    if let Some(mode) = args.auto {
        let Some(ref state_dir) = env.state_dir else {
            let _ = writeln!(
                stderr,
                "error: cannot determine state directory (set HOME or NEO_STATE_DIR)"
            );
            return 1;
        };
        let mut state = load_state(state_dir);
        state.auto_update = mode == AutoUpdateMode::On;
        if let Err(err) = save_state(state_dir, &state) {
            let _ = writeln!(stderr, "error: failed to save update settings: {err}");
            return 1;
        }
        if !args.quiet {
            if state.auto_update {
                let _ = writeln!(stdout, "Automatic updates enabled.");
            } else {
                let _ = writeln!(
                    stdout,
                    "Automatic updates disabled (re-enable with 'neo update --auto on')."
                );
            }
        }
        // Return immediately if no check/install flags were passed alongside `--auto`.
        if !args.check && args.version.is_none() && !args.force {
            return 0;
        }
    }

    match run_interactive_update(args, env, stdout) {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            1
        }
    }
}

fn run_background_update(env: &UpdateEnv) -> Result<(), String> {
    if env.no_auto_update
        || env.in_ci
        || env.toolchain_active
        || is_cached_version_path(&env.current_exe)
        || (!env.force_auto_update && is_dev_build_path(&env.current_exe))
    {
        return Ok(());
    }
    let state_dir = env
        .state_dir
        .as_deref()
        .ok_or_else(|| "missing state directory".to_string())?;
    let state = load_state(state_dir);
    if !state.auto_update {
        return Ok(());
    }

    let Some(_lock) = UpdateLock::try_acquire(state_dir)? else {
        return Ok(());
    };

    let manifest = fetch_manifest(env, None, BACKGROUND_DOWNLOAD_TIMEOUT_SECS)?;
    if !is_remote_newer(&env.current_version, &manifest.version)? {
        let mut updated = load_state(state_dir);
        updated.last_check_epoch = env.now_epoch;
        let _ = save_state(state_dir, &updated);
        return Ok(());
    }

    let asset = manifest.assets.get(&env.target_triple).ok_or_else(|| {
        format!(
            "release {} has no binary for target {}",
            manifest.tag, env.target_triple
        )
    })?;

    install_release_asset(
        env,
        &manifest,
        asset,
        BACKGROUND_DOWNLOAD_TIMEOUT_SECS,
    )?;

    let mut updated = load_state(state_dir);
    updated.last_check_epoch = env.now_epoch;
    updated.pending_notice = Some(UpdateNotice {
        from: display_version(&env.current_version).to_string(),
        to: display_version(&manifest.version).to_string(),
    });
    let _ = save_state(state_dir, &updated);
    Ok(())
}

fn run_interactive_update<W: Write>(
    args: &UpdateArgs,
    env: &UpdateEnv,
    stdout: &mut W,
) -> Result<(), String> {
    let lock_dir = env
        .state_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("neo-state"));
    let Some(_lock) = UpdateLock::try_acquire(&lock_dir)? else {
        return Err(format!(
            "another neo update is already in progress (lock: {})",
            lock_dir.join("update.lock").display()
        ));
    };

    let manifest = fetch_manifest(
        env,
        args.version.as_deref(),
        INTERACTIVE_DOWNLOAD_TIMEOUT_SECS,
    )?;
    let asset = manifest.assets.get(&env.target_triple).ok_or_else(|| {
        format!(
            "release {} does not include a prebuilt binary for `{}`",
            manifest.tag, env.target_triple
        )
    })?;

    let current_disp = display_version(&env.current_version);
    let remote_disp = display_version(&manifest.version);
    let needs_install = if args.force {
        true
    } else if args.version.is_some() {
        current_disp != remote_disp
    } else {
        is_remote_newer(&env.current_version, &manifest.version)?
    };

    if let Some(ref state_dir) = env.state_dir {
        let mut state = load_state(state_dir);
        state.last_check_epoch = env.now_epoch;
        let _ = save_state(state_dir, &state);
    }

    if !needs_install {
        if !args.quiet {
            let _ = writeln!(stdout, "neo v{current_disp} is already up to date.");
        }
        return Ok(());
    }

    if args.check {
        if !args.quiet {
            let _ = writeln!(
                stdout,
                "Update available: v{current_disp} -> v{remote_disp} (run 'neo update' to install)"
            );
        }
        return Ok(());
    }

    if !args.quiet {
        let _ = writeln!(stdout, "Downloading neo v{remote_disp} ({})...", env.target_triple);
    }

    install_release_asset(
        env,
        &manifest,
        asset,
        INTERACTIVE_DOWNLOAD_TIMEOUT_SECS,
    )?;

    if let Some(ref state_dir) = env.state_dir {
        let mut state = load_state(state_dir);
        state.last_check_epoch = env.now_epoch;
        state.pending_notice = None;
        let _ = save_state(state_dir, &state);
    }

    if !args.quiet {
        let _ = writeln!(stdout, "Updated neo from v{current_disp} to v{remote_disp}.");
    }
    Ok(())
}

fn is_remote_newer(current: &str, remote: &str) -> Result<bool, String> {
    let cur_sv = parse_semver(current)
        .ok_or_else(|| format!("invalid current version `{current}`"))?;
    let rem_sv = parse_semver(remote)
        .ok_or_else(|| format!("invalid release version `{remote}`"))?;
    Ok(rem_sv > cur_sv)
}

pub(crate) fn manifest_url(env: &UpdateEnv, requested_version: Option<&str>) -> String {
    if let Some(ref base) = env.release_base_url {
        let base_trimmed = base.trim_end_matches('/');
        if let Some(ver) = requested_version {
            let tag = normalize_tag(ver);
            let versioned = format!("{base_trimmed}/{tag}/release.json");
            if file_url_to_path(&versioned).is_some_and(|p| p.is_file()) {
                return versioned;
            }
        }
        return format!("{base_trimmed}/release.json");
    }
    match requested_version {
        Some(ver) => {
            let tag = normalize_tag(ver);
            format!(
                "https://github.com/{}/releases/download/{tag}/release.json",
                env.repo
            )
        }
        None => format!(
            "https://github.com/{}/releases/latest/download/release.json",
            env.repo
        ),
    }
}

pub(crate) fn asset_url(
    env: &UpdateEnv,
    manifest: &ReleaseManifest,
    asset_name: &str,
) -> String {
    if let Some(ref base) = env.release_base_url {
        let base_trimmed = base.trim_end_matches('/');
        let versioned = format!("{base_trimmed}/{}/{asset_name}", manifest.tag);
        if file_url_to_path(&versioned).is_some_and(|p| p.is_file()) {
            return versioned;
        }
        return format!("{base_trimmed}/{asset_name}");
    }
    format!(
        "https://github.com/{}/releases/download/{}/{asset_name}",
        env.repo, manifest.tag
    )
}

pub(crate) fn fetch_manifest(
    env: &UpdateEnv,
    requested_version: Option<&str>,
    timeout_secs: u64,
) -> Result<ReleaseManifest, String> {
    let url = manifest_url(env, requested_version);
    let scratch = UpdateTempDir::new("manifest")?;
    let manifest_path = scratch.path.join("release.json");
    download_to_file(&url, &manifest_path, timeout_secs)?;
    let bytes = fs::read(&manifest_path)
        .map_err(|e| format!("failed to read release manifest: {e}"))?;
    serde_json::from_slice::<ReleaseManifest>(&bytes)
        .map_err(|e| format!("failed to parse release manifest from {url}: {e}"))
}

pub(crate) fn validate_asset_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Err(format!("invalid release asset filename `{name}`"));
    }
    Ok(())
}

fn install_release_asset(
    env: &UpdateEnv,
    manifest: &ReleaseManifest,
    asset: &ReleaseAsset,
    timeout_secs: u64,
) -> Result<(), String> {
    if env.current_exe.as_os_str().is_empty() {
        return Err("cannot determine current executable path".to_string());
    }
    install_binary_to_path(env, manifest, asset, &env.current_exe, timeout_secs)
}

/// Downloads, verifies SHA-256, extracts, validates `--version`, and atomically
/// installs a release binary to `dest_bin`.
pub(crate) fn install_binary_to_path(
    env: &UpdateEnv,
    manifest: &ReleaseManifest,
    asset: &ReleaseAsset,
    dest_bin: &Path,
    timeout_secs: u64,
) -> Result<(), String> {
    validate_asset_name(&asset.name)?;

    let scratch = UpdateTempDir::new("install")?;
    let archive_path = scratch.path.join(&asset.name);
    let url = asset_url(env, manifest, &asset.name);
    download_to_file(&url, &archive_path, timeout_secs)?;

    let actual_sha = sha256_file(&archive_path)
        .map_err(|e| format!("failed to hash `{}`: {e}", archive_path.display()))?;
    if !actual_sha.eq_ignore_ascii_case(asset.sha256.trim()) {
        return Err(format!(
            "checksum mismatch for `{}`: expected {}, got {}",
            asset.name,
            asset.sha256.trim(),
            actual_sha
        ));
    }

    let extract_dir = scratch.path.join("extract");
    fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("failed to create staging directory: {e}"))?;

    let is_zip = asset.name.ends_with(".zip");
    extract_archive(&archive_path, &extract_dir, is_zip)?;

    let bin_name = if env.target_triple.contains("windows") {
        "neo.exe"
    } else {
        "neo"
    };
    let staged_bin = find_extracted_binary(&extract_dir, bin_name).ok_or_else(|| {
        format!(
            "archive `{}` did not contain `{bin_name}`",
            asset.name
        )
    })?;

    ensure_executable(&staged_bin)?;
    verify_and_replace(dest_bin, &staged_bin)
}

pub(crate) fn find_extracted_binary(extract_dir: &Path, bin_name: &str) -> Option<PathBuf> {
    let direct = extract_dir.join(bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(extract_dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn ensure_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(path, perms)
            .map_err(|e| format!("failed to set executable permissions: {e}"))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn verify_and_replace(dest_bin: &Path, staged_bin: &Path) -> Result<(), String> {
    let ver_output = Command::new(staged_bin)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to execute downloaded binary for verification: {e}"))?;
    if !ver_output.status.success() {
        return Err(format!(
            "downloaded binary failed `--version` check (exit code {:?})",
            ver_output.status.code()
        ));
    }

    let dest_dir = dest_bin
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("invalid executable path `{}`", dest_bin.display()))?;
    fs::create_dir_all(dest_dir).map_err(|e| {
        format!(
            "failed to create installation directory `{}`: {e}",
            dest_dir.display()
        )
    })?;

    let seq = STAGED_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let temp_dest = dest_dir.join(format!(".neo-update-{pid}-{seq}.tmp"));

    if let Err(err) = fs::copy(staged_bin, &temp_dest) {
        let _ = fs::remove_file(&temp_dest);
        if err.kind() == io::ErrorKind::PermissionDenied {
            return Err(format!(
                "permission denied updating `{}` (re-run with appropriate permissions or install to a user-writable directory)",
                dest_bin.display()
            ));
        }
        return Err(format!(
            "failed to stage update at `{}`: {err}",
            temp_dest.display()
        ));
    }
    if let Err(err) = ensure_executable(&temp_dest) {
        let _ = fs::remove_file(&temp_dest);
        return Err(err);
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(&temp_dest, dest_bin) {
            let _ = fs::remove_file(&temp_dest);
            if err.kind() == io::ErrorKind::PermissionDenied {
                return Err(format!(
                    "permission denied replacing `{}`",
                    dest_bin.display()
                ));
            }
            return Err(format!(
                "failed to replace `{}`: {err}",
                dest_bin.display()
            ));
        }
    }

    #[cfg(windows)]
    {
        let existed = dest_bin.exists();
        let backup = windows_old_exe_path(dest_bin);
        if existed {
            let _ = fs::remove_file(&backup);
            if let Err(err) = fs::rename(dest_bin, &backup) {
                let _ = fs::remove_file(&temp_dest);
                return Err(format!(
                    "failed to move current executable `{}` aside: {err}",
                    dest_bin.display()
                ));
            }
        }
        if let Err(err) = fs::rename(&temp_dest, dest_bin) {
            if existed {
                let _ = fs::rename(&backup, dest_bin);
            }
            let _ = fs::remove_file(&temp_dest);
            return Err(format!(
                "failed to install new executable at `{}`: {err}",
                dest_bin.display()
            ));
        }
        if existed {
            let _ = fs::remove_file(&backup);
        }
    }

    Ok(())
}

pub(crate) fn download_to_file(url: &str, dest: &Path, timeout_secs: u64) -> Result<(), String> {
    if let Some(src_path) = file_url_to_path(url) {
        fs::copy(&src_path, dest).map_err(|e| {
            format!(
                "failed to read local release file `{}`: {e}",
                src_path.display()
            )
        })?;
        return Ok(());
    }

    let timeout_str = timeout_secs.to_string();
    let curl_cmd = if cfg!(windows) { "curl.exe" } else { "curl" };
    match Command::new(curl_cmd)
        .args([
            "-fsSL",
            "--retry",
            "2",
            "--connect-timeout",
            "10",
            "--max-time",
            &timeout_str,
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .output()
    {
        Ok(out) if out.status.success() => return Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "failed to download `{url}`: {}",
                stderr.trim()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("failed to invoke `{curl_cmd}`: {e}")),
    }

    #[cfg(not(windows))]
    {
        match Command::new("wget")
            .args(["-q", "--timeout", &timeout_str, "-O"])
            .arg(dest)
            .arg(url)
            .output()
        {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                Err(format!("failed to download `{url}`: {}", stderr.trim()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(
                "neither `curl` nor `wget` was found in PATH to download updates".to_string(),
            ),
            Err(e) => Err(format!("failed to invoke `wget`: {e}")),
        }
    }

    #[cfg(windows)]
    {
        let script = format!(
            "$ProgressPreference = 'SilentlyContinue'; Invoke-WebRequest -Uri '{}' -OutFile '{}' -TimeoutSec {} -UseBasicParsing",
            ps_single_quote(url),
            ps_single_quote(&dest.to_string_lossy()),
            timeout_secs
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .map_err(|e| format!("failed to invoke PowerShell to download `{url}`: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!(
            "failed to download `{url}`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub(crate) fn extract_archive(
    archive: &Path,
    extract_dir: &Path,
    is_zip: bool,
) -> Result<(), String> {
    if !is_zip {
        let tar_cmd = if cfg!(windows) { "tar.exe" } else { "tar" };
        let out = Command::new(tar_cmd)
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(extract_dir)
            .output()
            .map_err(|e| format!("failed to run `{tar_cmd}`: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        return Err(format!(
            "failed to extract `{}`: {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let tar_cmd = if cfg!(windows) { "tar.exe" } else { "tar" };
    if let Ok(out) = Command::new(tar_cmd)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(extract_dir)
        .output()
        && out.status.success()
    {
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let out = Command::new("unzip")
            .args(["-q", "-o"])
            .arg(archive)
            .arg("-d")
            .arg(extract_dir)
            .output()
            .map_err(|e| format!("failed to extract zip archive: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!(
            "failed to extract `{}`: {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }

    #[cfg(windows)]
    {
        let script = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            ps_single_quote(&archive.to_string_lossy()),
            ps_single_quote(&extract_dir.to_string_lossy())
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .map_err(|e| format!("failed to invoke PowerShell Expand-Archive: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!(
            "failed to extract `{}`: {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(windows)]
fn ps_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(rest);
    if cfg!(windows) {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
        {
            return Some(PathBuf::from(&decoded[1..]));
        }
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn load_state(state_dir: &Path) -> UpdateState {
    let path = state_dir.join("update-state.json");
    let Ok(bytes) = fs::read(&path) else {
        return UpdateState::default();
    };
    serde_json::from_slice::<UpdateState>(&bytes).unwrap_or_default()
}

fn save_state(state_dir: &Path, state: &UpdateState) -> io::Result<()> {
    fs::create_dir_all(state_dir)?;
    let path = state_dir.join("update-state.json");
    let seq = STAGED_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = state_dir.join(format!("update-state.{}.{seq}.tmp", std::process::id()));
    let mut json = serde_json::to_string_pretty(state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    json.push('\n');
    fs::write(&tmp, json.as_bytes())?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

pub(crate) struct UpdateTempDir {
    pub(crate) path: PathBuf,
}

impl UpdateTempDir {
    pub(crate) fn new(prefix: &str) -> Result<Self, String> {
        let seq = STAGED_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "neo-update-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create temporary directory: {e}"))?;
        Ok(Self { path })
    }
}

impl Drop for UpdateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) struct UpdateLock {
    path: PathBuf,
}

impl UpdateLock {
    pub(crate) fn try_acquire(state_dir: &Path) -> Result<Option<Self>, String> {
        Self::try_acquire_at(&state_dir.join("update.lock"))
    }

    pub(crate) fn try_acquire_at(lock_path: &Path) -> Result<Option<Self>, String> {
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create lock directory `{}`: {e}",
                    parent.display()
                )
            })?;
        }

        for attempt in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(lock_path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Some(Self {
                        path: lock_path.to_path_buf(),
                    }));
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if attempt == 0 && is_lock_stale(lock_path) {
                        let _ = fs::remove_file(lock_path);
                        continue;
                    }
                    return Ok(None);
                }
                Err(err) => {
                    return Err(format!(
                        "failed to create update lock `{}`: {err}",
                        lock_path.display()
                    ));
                }
            }
        }
        Ok(None)
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn is_lock_stale(lock_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(lock_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(elapsed) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    elapsed > Duration::from_secs(LOCK_STALE_SECS)
}

/// Streaming FIPS 180-4 SHA-256 hasher.
struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            block: [0; 64],
            block_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        let mut offset = 0;

        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            offset += take;
            if self.block_len == 64 {
                let block = self.block;
                compress(&mut self.state, &block);
                self.block_len = 0;
            }
        }

        while offset + 64 <= data.len() {
            let chunk: &[u8; 64] = data[offset..offset + 64]
                .try_into()
                .expect("64-byte slice");
            compress(&mut self.state, chunk);
            offset += 64;
        }

        let rem = data.len() - offset;
        if rem > 0 {
            self.block[..rem].copy_from_slice(&data[offset..]);
            self.block_len = rem;
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let block = self.block;
            compress(&mut self.state, &block);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.block;
        compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn finalize_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = self.finalize();
        let mut out = String::with_capacity(64);
        for b in digest {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }
}

fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut w = [0u32; 64];
    for (i, word) in w.iter_mut().take(16).enumerate() {
        *word = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let seq = STAGED_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "neo_update_unit_{prefix}_{}_{seq}",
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

    fn path_to_file_url(path: &Path) -> String {
        let s = path.to_string_lossy().replace('\\', "/");
        if s.starts_with('/') {
            format!("file://{s}")
        } else {
            format!("file:///{s}")
        }
    }

    fn create_mock_tar_gz_release(
        release_dir: &Path,
        tag: &str,
        version: &str,
        target: &str,
        marker: &str,
        corrupt_sha: bool,
    ) -> String {
        let stage = release_dir.join(format!("stage_{version}"));
        fs::create_dir_all(&stage).expect("create mock stage dir");
        let bin_name = if target.contains("windows") {
            "neo.exe"
        } else {
            "neo"
        };
        let bin_path = stage.join(bin_name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = format!("#!/bin/sh\necho \"neo {version} ({marker})\"\n");
            fs::write(&bin_path, script).expect("write mock binary");
            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755))
                .expect("chmod mock binary");
        }
        #[cfg(windows)]
        {
            fs::copy(std::env::current_exe().unwrap(), &bin_path).expect("copy mock exe");
        }

        let asset_name = format!("neo-{tag}-{target}.tar.gz");
        let asset_path = release_dir.join(&asset_name);
        let tar_cmd = if cfg!(windows) { "tar.exe" } else { "tar" };
        let status = Command::new(tar_cmd)
            .args(["-czf"])
            .arg(&asset_path)
            .arg("-C")
            .arg(&stage)
            .arg(bin_name)
            .status()
            .expect("pack mock release archive");
        assert!(status.success(), "tar failed creating mock archive");

        let mut sha = sha256_file(&asset_path).expect("hash mock archive");
        if corrupt_sha {
            sha = "0".repeat(64);
        }

        let manifest = ReleaseManifest {
            tag: tag.to_string(),
            version: version.to_string(),
            assets: BTreeMap::from([(
                target.to_string(),
                ReleaseAsset {
                    name: asset_name.clone(),
                    sha256: sha,
                },
            )]),
        };
        let json = serde_json::to_string_pretty(&manifest).expect("serialize mock manifest");
        fs::write(release_dir.join("release.json"), json).expect("write release.json");
        asset_name
    }

    fn base_test_env(dir: &Path, exe: &Path, version: &str) -> UpdateEnv {
        UpdateEnv {
            current_version: version.to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            current_exe: exe.to_path_buf(),
            state_dir: Some(dir.join("state")),
            release_base_url: Some(path_to_file_url(&dir.join("release"))),
            repo: DEFAULT_REPO.to_string(),
            no_auto_update: false,
            in_ci: false,
            force_auto_update: true,
            toolchain_active: false,
            check_interval_secs: DEFAULT_CHECK_INTERVAL_SECS,
            now_epoch: 1_700_000_000,
        }
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn semver_parsing_and_ordering() {
        assert_eq!(
            parse_semver("v1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                pre: None,
            })
        );
        assert_eq!(
            parse_semver("1.2.3+build.42"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                pre: None,
            })
        );
        assert!(parse_semver("0.2.0").unwrap() > parse_semver("0.1.9").unwrap());
        assert!(parse_semver("1.0.0").unwrap() > parse_semver("1.0.0-rc.1").unwrap());
        assert!(parse_semver("1.0.0-alpha.1").unwrap() < parse_semver("1.0.0-alpha.beta").unwrap());
        assert!(parse_semver("1.0.0-1").unwrap() < parse_semver("1.0.0-alpha").unwrap());
        assert!(parse_semver("1.0.0-alpha").unwrap() < parse_semver("1.0.0-alpha.1").unwrap());
        assert_eq!(parse_semver("1.2"), None);
        assert_eq!(parse_semver("1.2.3-"), None);
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn detects_cargo_dev_build_paths() {
        assert!(is_dev_build_path(Path::new("/home/dev/neo/target/debug/neo")));
        assert!(is_dev_build_path(Path::new("/home/dev/neo/target/release/neo")));
        assert!(is_dev_build_path(Path::new(
            "/home/dev/neo/target/x86_64-unknown-linux-gnu/release/neo"
        )));
        assert!(is_dev_build_path(Path::new(
            r"C:\work\neo\target\release\neo.exe"
        )));
        assert!(is_dev_build_path(Path::new(
            "/home/dev/neo/target/debug/deps/neo_cli-1234"
        )));
        assert!(!is_dev_build_path(Path::new("/home/dev/.neo/bin/neo")));
        assert!(!is_dev_build_path(Path::new("/usr/local/bin/neo")));
        assert!(!is_dev_build_path(Path::new(
            r"C:\Users\dev\.neo\bin\neo.exe"
        )));
    }

    #[test]
    fn notice_and_background_spawn_filters() {
        let dir = TestDir::new("filters");
        let installed_exe = dir.path().join("bin/neo");
        let mut env = base_test_env(dir.path(), &installed_exe, "0.1.0");
        env.force_auto_update = false;
        let state = UpdateState::default();

        assert!(should_print_notice(&os_args(&["neo", "check"]), true));
        assert!(!should_print_notice(&os_args(&["neo", "check"]), false));
        assert!(!should_print_notice(&os_args(&["neo", "lsp"]), true));
        assert!(!should_print_notice(
            &os_args(&["neo", "lsp", "--stdio"]),
            true
        ));
        assert!(!should_print_notice(&os_args(&["neo", "update"]), true));
        assert!(!should_print_notice(&os_args(&["neo", "--version"]), true));
        assert!(!should_print_notice(&os_args(&["neo", "--help"]), true));
        assert!(!should_print_notice(
            &os_args(&["neo", "sim", "--interactive"]),
            true
        ));
        assert!(!should_print_notice(
            &os_args(&["neo", "check", "--message-format", "json"]),
            true
        ));
        assert!(!should_print_notice(
            &os_args(&["neo", "check", "--message-format=json"]),
            true
        ));

        assert!(should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &env,
            &state
        ));
        assert!(should_spawn_background_check(
            &os_args(&["neo", "lsp"]),
            &env,
            &state
        ));
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "update"]),
            &env,
            &state
        ));
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "--version"]),
            &env,
            &state
        ));

        let mut recently_checked = state.clone();
        recently_checked.last_check_epoch = env.now_epoch - 60;
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &env,
            &recently_checked
        ));

        let mut disabled = state.clone();
        disabled.auto_update = false;
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &env,
            &disabled
        ));

        let mut ci_env = env.clone();
        ci_env.in_ci = true;
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &ci_env,
            &state
        ));

        let mut dev_env = env.clone();
        dev_env.current_exe = PathBuf::from("/repo/target/debug/neo");
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &dev_env,
            &state
        ));

        let mut active_env = env.clone();
        active_env.toolchain_active = true;
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &active_env,
            &state
        ));

        let mut cached_env = env.clone();
        cached_env.current_exe = PathBuf::from("/home/dev/.neo/versions/v0.2.0/neo");
        assert!(!should_spawn_background_check(
            &os_args(&["neo", "check"]),
            &cached_env,
            &state
        ));
    }

    #[test]
    fn detects_cached_version_paths() {
        assert!(is_cached_version_path(Path::new(
            "/home/dev/.neo/versions/v0.2.0/neo"
        )));
        assert!(is_cached_version_path(Path::new(
            r"C:\Users\dev\.neo\versions\v0.2.0\neo.exe"
        )));
        assert!(!is_cached_version_path(Path::new("/home/dev/.neo/bin/neo")));
        assert!(!is_cached_version_path(Path::new("/repo/target/debug/neo")));
    }

    #[cfg(unix)]
    #[test]
    fn update_end_to_end_check_install_checksum_force_auto_and_background() {
        let dir = TestDir::new("e2e");
        let release_dir = dir.path().join("release");
        fs::create_dir_all(&release_dir).unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let exe_path = bin_dir.join("neo");
        fs::write(&exe_path, "#!/bin/sh\necho \"neo 0.1.0 (orig)\"\n").unwrap();

        let env = base_test_env(dir.path(), &exe_path, "0.1.0");
        create_mock_tar_gz_release(
            &release_dir,
            "v0.2.0",
            "0.2.0",
            &env.target_triple,
            "updated-020",
            false,
        );

        // 1. `--check` reports available update without modifying binary.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_update_with_env(
            &UpdateArgs {
                check: true,
                version: None,
                force: false,
                quiet: false,
                auto: None,
                background: false,
            },
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("Update available: v0.1.0 -> v0.2.0"));
        assert!(fs::read_to_string(&exe_path).unwrap().contains("(orig)"));

        // 2. Corrupted checksum must fail without replacing binary.
        create_mock_tar_gz_release(
            &release_dir,
            "v0.2.0",
            "0.2.0",
            &env.target_triple,
            "tampered",
            true,
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_update_with_env(
            &UpdateArgs {
                check: false,
                version: None,
                force: false,
                quiet: false,
                auto: None,
                background: false,
            },
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 1);
        assert!(String::from_utf8(err).unwrap().contains("checksum mismatch"));
        assert!(fs::read_to_string(&exe_path).unwrap().contains("(orig)"));

        // 3. Valid update replaces binary and records state.
        create_mock_tar_gz_release(
            &release_dir,
            "v0.2.0",
            "0.2.0",
            &env.target_triple,
            "updated-020",
            false,
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_update_with_env(
            &UpdateArgs {
                check: false,
                version: None,
                force: false,
                quiet: false,
                auto: None,
                background: false,
            },
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("Updated neo from v0.1.0 to v0.2.0"));
        assert!(fs::read_to_string(&exe_path).unwrap().contains("updated-020"));

        // 4. Same version reports up to date; `--force` reinstalls.
        let env_020 = base_test_env(dir.path(), &exe_path, "0.2.0");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_update_with_env(
            &UpdateArgs {
                check: false,
                version: None,
                force: false,
                quiet: false,
                auto: None,
                background: false,
            },
            &env_020,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("already up to date"));

        create_mock_tar_gz_release(
            &release_dir,
            "v0.2.0",
            "0.2.0",
            &env.target_triple,
            "reinstalled-020",
            false,
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_update_with_env(
            &UpdateArgs {
                check: false,
                version: None,
                force: true,
                quiet: false,
                auto: None,
                background: false,
            },
            &env_020,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(fs::read_to_string(&exe_path)
            .unwrap()
            .contains("reinstalled-020"));

        // 5. `--auto off` and `--auto on` persist state.
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_update_with_env(
                &UpdateArgs {
                    check: false,
                    version: None,
                    force: false,
                    quiet: false,
                    auto: Some(AutoUpdateMode::Off),
                    background: false,
                },
                &env_020,
                &mut out,
                &mut err,
            ),
            0
        );
        assert!(!load_state(env_020.state_dir.as_deref().unwrap()).auto_update);

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_update_with_env(
                &UpdateArgs {
                    check: false,
                    version: None,
                    force: false,
                    quiet: false,
                    auto: Some(AutoUpdateMode::On),
                    background: false,
                },
                &env_020,
                &mut out,
                &mut err,
            ),
            0
        );
        assert!(load_state(env_020.state_dir.as_deref().unwrap()).auto_update);

        // 6. `--background` silently updates to v0.3.0 and records `pending_notice`.
        create_mock_tar_gz_release(
            &release_dir,
            "v0.3.0",
            "0.3.0",
            &env.target_triple,
            "bg-030",
            false,
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_update_with_env(
            &UpdateArgs {
                check: false,
                version: None,
                force: false,
                quiet: false,
                auto: None,
                background: true,
            },
            &env_020,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(out.is_empty());
        assert!(err.is_empty());
        assert!(fs::read_to_string(&exe_path).unwrap().contains("bg-030"));
        let st = load_state(env_020.state_dir.as_deref().unwrap());
        assert_eq!(
            st.pending_notice,
            Some(UpdateNotice {
                from: "0.2.0".to_string(),
                to: "0.3.0".to_string(),
            })
        );
    }
}
