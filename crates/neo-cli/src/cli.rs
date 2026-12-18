use std::ffi::OsString;
use std::io::{BufReader, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use neo_diag::{Diagnostic, DiagnosticFormatter, Severity, SourceDb};
#[cfg(feature = "dyno")]
use neo_dyno::{DynoOptions, emit_dyno};
use neo_firrtl::{FirrtlOptions, emit_firrtl};
use neo_ir::{IrDesign, sanitize_ident};
use neo_sim::{
    CppBindgenOptions, GpuSimOptions, RustBindgenOptions, SimOptions, SplitSimOptions,
    emit_cpp_bindings, emit_gpu_sim, emit_interactive_cpp, emit_interactive_split,
    emit_rust_bindings, emit_sim, emit_sim_split, format_neowave_table, neowave_to_vcd,
    should_split_interactive, validate_cpp_namespace,
};
use neo_sv::{SvOptions, emit_rohd_stubs, emit_sv, emit_sv_split};
use neo_workspace::{
    MANIFEST_FILE_NAME, PhysicalSourceProvider, Workspace, normalize_lexical_path,
};
use serde_json::json;

use crate::update::UpdateArgs;

/// Neo hardware description language compiler and LSP server.
#[derive(Debug, Parser)]
#[command(
    name = "neo",
    version = crate::update::VERSION,
    about = "Neo hardware description language compiler and LSP server"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Type-check, width-check, and timing-check a Neo project or file.
    Check(CheckArgs),
    /// Compile the design and run a self-checking SystemVerilog testbench with Icarus.
    Test {
        #[command(flatten)]
        check: CheckArgs,
        /// Verilog sources, including the testbench.
        #[arg(long, required = true)]
        tb: Vec<PathBuf>,
        /// Name of the simulation root.
        #[arg(long, default_value = "tb")]
        bench: String,
        /// Select the Neo top module.
        #[arg(long)]
        top: Option<String>,
        /// How derived clocks (`divide`, `gate`) are lowered to hardware.
        #[arg(long, value_enum, default_value_t = ClockModeArg::Enable)]
        clock_mode: ClockModeArg,
    },
    /// Elaborate and compile a Neo project or file to hardware artifacts.
    Build(BuildArgs),
    /// Compile and run a Neo-native C++20 simulation (batch waveforms or interactive debugger).
    Sim(SimArgs),
    /// Inspect a `.neowave` rich typed waveform or convert it to standard `.vcd`.
    Wave(WaveArgs),
    /// Initialize a new Neo project with `neo.toml` and `src/main.neo`.
    Init(InitArgs),
    /// Start the Neo Language Server Protocol (LSP) server over stdio.
    Lsp(LspArgs),
    /// Update neo to the latest release or configure automatic updates.
    Update(UpdateArgs),
    /// Internal build helper exporting compiler hover docs and snippet annotations as JSON.
    #[command(hide = true)]
    DocHovers(DocHoversArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MessageFormat {
    Human,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ClockModeArg {
    #[default]
    Enable,
    Clock,
}

impl ClockModeArg {
    fn to_elab(self) -> neo_elab::ClockMode {
        match self {
            Self::Enable => neo_elab::ClockMode::Enable,
            Self::Clock => neo_elab::ClockMode::Clock,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BuildFormat {
    Sv,
    Firrtl,
    #[cfg_attr(not(feature = "dyno"), value(hide = true))]
    Dyno,
    Sim,
    #[value(name = "sim-gpu")]
    SimGpu,
    #[value(name = "rust-test")]
    RustTest,
    #[value(name = "cpp-test")]
    CppTest,
    Ir,
    Layout,
    #[value(name = "rohd-stub")]
    RohdStub,
}

impl BuildFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            BuildFormat::Sv => "sv",
            BuildFormat::Firrtl => "fir",
            BuildFormat::Dyno => "dyno",
            BuildFormat::Sim => "sim.hpp",
            BuildFormat::SimGpu => "gpu.hpp",
            BuildFormat::RustTest => "sim.rs",
            BuildFormat::CppTest => "test.hpp",
            BuildFormat::Ir => "neo.ir.json",
            BuildFormat::Layout => "layout.json",
            BuildFormat::RohdStub => "rohd.dart",
        }
    }
}

#[derive(Debug, Args)]
pub struct LspArgs {
    /// Communicate over stdio (accepted for compatibility with LSP clients such as VS Code).
    #[arg(long)]
    pub stdio: bool,
}

#[derive(Debug, Args)]
pub struct DocHoversArgs {
    /// Print the canonical JSON hover catalog instead of annotating a JSON snippet from stdin.
    #[arg(long)]
    pub catalog: bool,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Directory in which to create the new Neo project (defaults to current directory).
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Overwrite existing `neo.toml` and `src/main.neo` files if present.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Path to a Neo project directory, `neo.toml`, or `.neo` source file.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Override the project source root directory.
    #[arg(long, value_name = "DIR")]
    pub root: Option<PathBuf>,

    /// Control ANSI color output for diagnostics.
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,

    /// Diagnostic output format (`human` or `json` newline-delimited JSON).
    #[arg(long, value_enum, default_value_t = MessageFormat::Human)]
    pub message_format: MessageFormat,

    /// Fail with a non-zero exit code if any warning diagnostics are emitted.
    #[arg(long)]
    pub deny_warnings: bool,

    /// Per-query Z3 solver timeout in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 2000)]
    pub z3_timeout: u32,

    /// Optional Z3 solver resource limit per query.
    #[arg(long, value_name = "N")]
    pub z3_rlimit: Option<u32>,

    /// Parallel jobs for C++20 codegen and compilation (`0` = auto CPU count).
    #[arg(short = 'j', long = "jobs", value_name = "N", default_value_t = 0)]
    pub jobs: usize,
}

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// Path to a Neo project directory, `neo.toml`, or `.neo` source file.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Override the project source root directory.
    #[arg(long, value_name = "DIR")]
    pub root: Option<PathBuf>,

    /// Output artifact format.
    #[arg(long, value_enum, default_value_t = BuildFormat::Sv)]
    pub format: BuildFormat,

    /// Output file or directory (defaults to stdout; trailing `/` creates a directory).
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Elaborate a specific module in the entry file as the top module (overrides `@top`).
    #[arg(long, value_name = "MODULE")]
    pub top: Option<String>,

    /// How derived clocks (`divide`, `gate`) are lowered to hardware (`enable` or `clock`).
    #[arg(long, value_enum, default_value_t = ClockModeArg::Enable)]
    pub clock_mode: ClockModeArg,

    /// Emit one `.sv` file per module, or split C++20 translation units (for `--format sim`), into `--out <DIR>`.
    #[arg(long)]
    pub split_files: bool,

    /// Parallel thread count for C++20 simulator codegen (`0` = auto CPU count).
    #[arg(short = 'j', long = "jobs", value_name = "N", default_value_t = 0)]
    pub jobs: usize,

    /// Target maximum `.cpp` translation units when using `--format sim --split-files`.
    #[arg(long, value_name = "N")]
    pub sim_split_units: Option<usize>,

    /// Disable pipeline stage fusion when emitting `--format sim` or `--format sim-gpu` (reference mode).
    #[arg(long)]
    pub sim_no_fuse: bool,

    /// Emit `.neowave` / `.vcd` waveform tracing and snapshot hooks in `--format sim` headers.
    #[arg(long)]
    pub sim_trace: bool,

    /// Target CPU thread count for multicore `--format sim` parallelization (`1` disables multicore runtime).
    #[arg(long, value_name = "N", default_value_t = 1)]
    pub sim_threads: usize,

    /// Optional C++ namespace for `--format cpp-test` generated types and `<Top>Dut` (supports `a::b`).
    #[arg(long, value_name = "NAMESPACE")]
    pub cpp_namespace: Option<String>,

    /// Control ANSI color output for diagnostics.
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,

    /// Diagnostic output format (`human` or `json` newline-delimited JSON).
    #[arg(long, value_enum, default_value_t = MessageFormat::Human)]
    pub message_format: MessageFormat,

    /// Fail with a non-zero exit code if any warning diagnostics are emitted.
    #[arg(long)]
    pub deny_warnings: bool,

    /// Per-query Z3 solver timeout in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 2000)]
    pub z3_timeout: u32,

    /// Optional Z3 solver resource limit per query.
    #[arg(long, value_name = "N")]
    pub z3_rlimit: Option<u32>,
}

#[derive(Debug, Args)]
pub struct SimArgs {
    /// Path to a Neo project directory, `neo.toml`, or `.neo` source file.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Override the project source root directory.
    #[arg(long, value_name = "DIR")]
    pub root: Option<PathBuf>,

    /// Elaborate a specific module in the entry file as the top module (overrides `@top`).
    #[arg(long, value_name = "MODULE")]
    pub top: Option<String>,

    /// How derived clocks (`divide`, `gate`) are lowered to hardware (`enable` or `clock`).
    #[arg(long, value_enum, default_value_t = ClockModeArg::Enable)]
    pub clock_mode: ClockModeArg,

    /// Run an interactive NDJSON stdin/stdout simulation session (used by the VS Code debugger).
    #[arg(long)]
    pub interactive: bool,

    /// Number of steady-state cycles to execute in batch mode.
    #[arg(long, value_name = "N", default_value_t = 16)]
    pub cycles: u64,

    /// Number of initial reset cycles to execute in batch mode before steady-state stepping.
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub reset_cycles: u64,

    /// Clock name to step in batch mode (defaults to the first clock domain).
    #[arg(long, value_name = "CLK")]
    pub clock: Option<String>,

    /// Write rich typed `.neowave` trace to this file path (batch mode).
    #[arg(long, value_name = "PATH")]
    pub wave: Option<PathBuf>,

    /// Write standard IEEE-1364 `.vcd` trace to this file path (batch mode).
    #[arg(long, value_name = "PATH")]
    pub vcd: Option<PathBuf>,

    /// C++20 compiler to invoke (defaults to `clang++`, falling back to `c++`).
    #[arg(long, value_name = "CXX")]
    pub cxx: Option<String>,

    /// Control ANSI color output for diagnostics.
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,

    /// Diagnostic output format (`human` or `json` newline-delimited JSON).
    #[arg(long, value_enum, default_value_t = MessageFormat::Human)]
    pub message_format: MessageFormat,

    /// Fail with a non-zero exit code if any warning diagnostics are emitted.
    #[arg(long)]
    pub deny_warnings: bool,

    /// Per-query Z3 solver timeout in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 2000)]
    pub z3_timeout: u32,

    /// Optional Z3 solver resource limit per query.
    #[arg(long, value_name = "N")]
    pub z3_rlimit: Option<u32>,

    /// Parallel jobs for C++20 codegen and compilation (`0` = auto CPU count).
    #[arg(short = 'j', long = "jobs", value_name = "N", default_value_t = 0)]
    pub jobs: usize,
}

#[derive(Debug, Args)]
pub struct WaveArgs {
    /// Path to a `.neowave` waveform trace file.
    pub file: PathBuf,

    /// Export standard IEEE-1364 `.vcd` to this file path (or `-` for stdout).
    #[arg(long, value_name = "PATH")]
    pub to_vcd: Option<PathBuf>,

    /// First cycle index to display in terminal table mode.
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub start: u64,

    /// Maximum number of cycles to display in terminal table mode.
    #[arg(long, value_name = "N", default_value_t = 32)]
    pub count: usize,
}

/// Executes the `neo` CLI with the given arguments and output writers, returning a process exit code.
pub fn run_cli<I, T, W1, W2>(args: I, mut stdout: W1, mut stderr: W2) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    W1: Write,
    W2: Write,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = write!(stdout, "{err}");
                return 0;
            }
            let _ = write!(stderr, "{err}");
            return err.exit_code();
        }
    };

    match cli.command {
        Command::Test {
            check,
            tb,
            bench,
            top,
            clock_mode,
        } => {
            let build = BuildArgs {
                path: check.path,
                root: check.root,
                format: BuildFormat::Sv,
                out: None,
                top,
                clock_mode,
                split_files: false,
                jobs: 0,
                sim_split_units: None,
                sim_no_fuse: false,
                sim_trace: false,
                sim_threads: 1,
                cpp_namespace: None,
                color: check.color,
                message_format: check.message_format,
                deny_warnings: check.deny_warnings,
                z3_timeout: check.z3_timeout,
                z3_rlimit: check.z3_rlimit,
            };
            let mut sv = Vec::new();
            if run_build(&build, &mut sv, &mut stderr) != 0 {
                return 1;
            }
            match crate::sim::run(&sv, &tb, &bench, &mut stdout, &mut stderr) {
                Ok(code) => code,
                Err(e) => {
                    let _ = writeln!(stderr, "error: simulation failed: {e}");
                    1
                }
            }
        }
        Command::Check(check_args) => run_check(&check_args, &mut stderr),
        Command::Build(build_args) => run_build(&build_args, &mut stdout, &mut stderr),
        Command::Sim(sim_args) => run_sim(&sim_args, &mut stdout, &mut stderr),
        Command::Wave(wave_args) => run_wave(&wave_args, &mut stdout, &mut stderr),
        Command::Init(init_args) => run_init(&init_args, &mut stdout, &mut stderr),
        Command::Update(update_args) => crate::update::run_update(&update_args, &mut stdout, &mut stderr),
        Command::Lsp(_) => {
            let reader = BufReader::new(std::io::stdin());
            match neo_lsp::run_lsp_io_with_exit_code(reader, stdout) {
                Ok(code) => code,
                Err(err) => {
                    let _ = writeln!(stderr, "error: LSP server failed: {err}");
                    1
                }
            }
        }
        Command::DocHovers(args) => {
            let output = if args.catalog {
                neo_lsp::doc_catalog_json()
            } else {
                let mut input = String::new();
                if let Err(err) = std::io::stdin().read_to_string(&mut input) {
                    let _ = writeln!(stderr, "error: failed to read stdin: {err}");
                    return 1;
                }
                neo_lsp::annotate_snippet_hovers_request_json(&input)
            };
            if let Err(err) = writeln!(stdout, "{output}") {
                let _ = writeln!(stderr, "error: failed to write output: {err}");
                return 1;
            }
            0
        }
    }
}

fn should_use_color(choice: ColorChoice) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
            !no_color && std::io::stderr().is_terminal()
        }
    }
}

fn format_path_relative_to_cwd(
    path: &Path,
    cwd: &Path,
    canon_cwd: Option<&Path>,
) -> Option<String> {
    let rel = canon_cwd
        .and_then(|c| path.strip_prefix(c).ok())
        .or_else(|| path.strip_prefix(cwd).ok())?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn source_db_with_cwd_relative_paths(db: &SourceDb) -> SourceDb {
    let mut display_db = db.clone();
    let Ok(cwd) = std::env::current_dir() else {
        return display_db;
    };
    let canon_cwd = std::fs::canonicalize(&cwd).ok();
    for file in db.files() {
        if let Some(ref file_path) = file.path
            && let Some(rel) = format_path_relative_to_cwd(file_path, &cwd, canon_cwd.as_deref())
        {
            display_db.add_file(rel, Some(file_path.clone()), file.text.clone());
        }
    }
    display_db
}

fn write_diagnostics<W: Write>(
    stderr: &mut W,
    diags: &[Diagnostic],
    workspace: &Workspace,
    use_color: bool,
    format: MessageFormat,
) {
    if diags.is_empty() {
        return;
    }
    let display_db = source_db_with_cwd_relative_paths(workspace.source_db());
    match format {
        MessageFormat::Human => {
            let formatted = DiagnosticFormatter::new(use_color).format_all(diags, &display_db);
            let _ = write!(stderr, "{formatted}");
        }
        MessageFormat::Json => {
            for diag in diags {
                let (file_name, start_line, start_col, end_line, end_col) =
                    if let Some(sf) = display_db.get(diag.span.file) {
                        let s = sf.line_col(diag.span.start);
                        let e = sf.line_col(diag.span.end.max(diag.span.start));
                        (
                            sf.name.as_str(),
                            s.line + 1,
                            s.col + 1,
                            e.line + 1,
                            e.col + 1,
                        )
                    } else {
                        ("<unknown>", 1, 1, 1, 1)
                    };
                let related: Vec<serde_json::Value> = diag
                    .related
                    .iter()
                    .map(|rel| {
                        let (rf, rl, rc) = if let Some(sf) = display_db.get(rel.span.file) {
                            let s = sf.line_col(rel.span.start);
                            (sf.name.as_str(), s.line + 1, s.col + 1)
                        } else {
                            ("<unknown>", 1, 1)
                        };
                        json!({
                            "file": rf,
                            "line": rl,
                            "col": rc,
                            "message": rel.message,
                        })
                    })
                    .collect();
                let record = json!({
                    "severity": diag.severity.label(),
                    "code": diag.code,
                    "message": diag.message,
                    "file": file_name,
                    "line": start_line,
                    "col": start_col,
                    "end_line": end_line,
                    "end_col": end_col,
                    "related": related,
                });
                let _ = writeln!(stderr, "{record}");
            }
        }
    }
}

fn has_blocking_diagnostics(diags: &[Diagnostic], deny_warnings: bool) -> bool {
    diags.iter().any(|d| {
        d.severity == Severity::Error || (deny_warnings && d.severity == Severity::Warning)
    })
}

fn run_init<W1: Write, W2: Write>(args: &InitArgs, stdout: &mut W1, stderr: &mut W2) -> i32 {
    let project_dir = &args.path;
    let manifest_path = project_dir.join(MANIFEST_FILE_NAME);
    let src_dir = project_dir.join("src");
    let main_path = src_dir.join("main.neo");

    if !args.force {
        if manifest_path.exists() {
            let _ = writeln!(
                stderr,
                "error: `{}` already exists (pass `--force` to overwrite)",
                manifest_path.display()
            );
            return 1;
        }
        if main_path.exists() {
            let _ = writeln!(
                stderr,
                "error: `{}` already exists (pass `--force` to overwrite)",
                main_path.display()
            );
            return 1;
        }
    }

    if let Err(err) = std::fs::create_dir_all(&src_dir) {
        let _ = writeln!(
            stderr,
            "error: failed to create directory `{}`: {err}",
            src_dir.display()
        );
        return 1;
    }

    let manifest_content = "[project]\nroot = \"src\"\nentry = \"src/main.neo\"\n";
    let main_content = concat!(
        "@top\n",
        "module Top(t: Timing) {\n",
        "  input a(t): Int(8);\n",
        "  input b(t): Int(8);\n",
        "  output sum(t): Int(8);\n",
        "} {\n",
        "  assign sum = a + b;\n",
        "}\n",
    );

    if let Err(err) = std::fs::write(&manifest_path, manifest_content) {
        let _ = writeln!(
            stderr,
            "error: failed to write `{}`: {err}",
            manifest_path.display()
        );
        return 1;
    }
    if let Err(err) = std::fs::write(&main_path, main_content) {
        let _ = writeln!(
            stderr,
            "error: failed to write `{}`: {err}",
            main_path.display()
        );
        return 1;
    }

    let _ = writeln!(
        stdout,
        "Initialized Neo project in `{}` ({}, {})",
        project_dir.display(),
        manifest_path.display(),
        main_path.display()
    );
    0
}

static SIM_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn resolve_cli_jobs(requested: usize) -> usize {
    if requested == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    } else {
        requested.max(1)
    }
}

fn sim_table_max_rows(cycles: u64, reset_cycles: u64) -> usize {
    usize::try_from(cycles.saturating_add(reset_cycles).saturating_add(1)).unwrap_or(usize::MAX)
}

struct FrontendConfig<'a> {
    path: &'a Path,
    root: Option<&'a Path>,
    color: ColorChoice,
    message_format: MessageFormat,
    deny_warnings: bool,
    z3_timeout: u32,
    z3_rlimit: Option<u32>,
}

fn load_and_check<W: Write>(
    cfg: &FrontendConfig<'_>,
    stderr: &mut W,
) -> Option<(Workspace, neo_workspace::LoadedProgram, neo_check::CheckedProgram, bool)> {
    let use_color = should_use_color(cfg.color);
    let provider = PhysicalSourceProvider::new();
    let mut workspace = Workspace::new();

    let (_config, program) = match workspace.load_project(cfg.path, &provider, cfg.root) {
        Ok(loaded) => loaded,
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            return None;
        }
    };

    let checked = neo_check::check_program_with_options(
        &program,
        &neo_check::CheckOptions {
            z3_timeout_ms: cfg.z3_timeout,
            z3_rlimit: cfg.z3_rlimit,
            collect_ide_info: false,
        },
    );
    write_diagnostics(
        stderr,
        &checked.diagnostics,
        &workspace,
        use_color,
        cfg.message_format,
    );
    if has_blocking_diagnostics(&checked.diagnostics, cfg.deny_warnings) {
        return None;
    }
    Some((workspace, program, checked, use_color))
}

fn load_check_and_elaborate<W: Write>(
    cfg: &FrontendConfig<'_>,
    top: Option<&str>,
    elab_options: neo_elab::ElabOptions,
    stderr: &mut W,
) -> Option<(neo_workspace::LoadedProgram, IrDesign)> {
    let (workspace, program, checked, use_color) = load_and_check(cfg, stderr)?;
    let elab = neo_elab::elaborate_with_options(&program, &checked, top, elab_options);
    write_diagnostics(
        stderr,
        &elab.diagnostics,
        &workspace,
        use_color,
        cfg.message_format,
    );
    let design = elab.design?;
    if has_blocking_diagnostics(&elab.diagnostics, cfg.deny_warnings) {
        return None;
    }
    Some((program, design))
}

fn run_check<W: Write>(args: &CheckArgs, stderr: &mut W) -> i32 {
    let cfg = FrontendConfig {
        path: &args.path,
        root: args.root.as_deref(),
        color: args.color,
        message_format: args.message_format,
        deny_warnings: args.deny_warnings,
        z3_timeout: args.z3_timeout,
        z3_rlimit: args.z3_rlimit,
    };
    if load_and_check(&cfg, stderr).is_some() {
        0
    } else {
        1
    }
}

fn run_build<W1: Write, W2: Write>(args: &BuildArgs, stdout: &mut W1, stderr: &mut W2) -> i32 {
    #[cfg(not(feature = "dyno"))]
    if args.format == BuildFormat::Dyno {
        let _ = writeln!(
            stderr,
            "error: `--format dyno` is not enabled in this build of `neo`; rebuild with `--features dyno` (requires the `third_party/dyno` submodule and Clang 22+ with libc++)"
        );
        return 1;
    }

    if args.split_files {
        if !matches!(args.format, BuildFormat::Sv | BuildFormat::Sim) {
            let _ = writeln!(
                stderr,
                "error: `--split-files` is only supported with `--format sv` or `--format sim`"
            );
            return 1;
        }
        if args.out.is_none() {
            let _ = writeln!(stderr, "error: `--split-files` requires `--out <DIR>`");
            return 1;
        }
    }
    if let Some(n) = args.sim_split_units {
        if n == 0 {
            let _ = writeln!(stderr, "error: `--sim-split-units` must be at least 1");
            return 1;
        }
        if args.format != BuildFormat::Sim || !args.split_files {
            let _ = writeln!(
                stderr,
                "error: `--sim-split-units` requires `--format sim --split-files`"
            );
            return 1;
        }
    }
    if args.sim_threads == 0 {
        let _ = writeln!(stderr, "error: `--sim-threads` must be at least 1");
        return 1;
    }
    if args.sim_threads > 1 && args.format != BuildFormat::Sim {
        let _ = writeln!(
            stderr,
            "error: `--sim-threads` is only supported with `--format sim`"
        );
        return 1;
    }
    if args.sim_threads > 1 && args.sim_trace {
        let _ = writeln!(
            stderr,
            "error: `--sim-threads` is not supported with `--sim-trace`"
        );
        return 1;
    }
    if args.sim_trace && args.format == BuildFormat::SimGpu {
        let _ = writeln!(
            stderr,
            "error: `--sim-trace` is not supported with `--format sim-gpu`"
        );
        return 1;
    }
    if args.sim_trace && args.format == BuildFormat::CppTest {
        let _ = writeln!(
            stderr,
            "error: `--sim-trace` is only supported with `--format sim` (`--format cpp-test` already includes failure-replay tracing)"
        );
        return 1;
    }
    if let Some(ref ns) = args.cpp_namespace {
        if args.format != BuildFormat::CppTest {
            let _ = writeln!(
                stderr,
                "error: `--cpp-namespace` is only supported with `--format cpp-test`"
            );
            return 1;
        }
        if let Err(err) = validate_cpp_namespace(ns) {
            let _ = writeln!(stderr, "error: {err}");
            return 1;
        }
    }

    let cfg = FrontendConfig {
        path: &args.path,
        root: args.root.as_deref(),
        color: args.color,
        message_format: args.message_format,
        deny_warnings: args.deny_warnings,
        z3_timeout: args.z3_timeout,
        z3_rlimit: args.z3_rlimit,
    };
    let elab_options = neo_elab::ElabOptions {
        clock_mode: args.clock_mode.to_elab(),
    };
    let Some((program, design)) =
        load_check_and_elaborate(&cfg, args.top.as_deref(), elab_options, stderr)
    else {
        return 1;
    };

    if args.split_files {
        let out_dir = args.out.as_ref().expect("checked above");
        if out_dir.is_file() {
            let _ = writeln!(
                stderr,
                "error: `--split-files` output path `{}` is an existing file, expected a directory",
                out_dir.display()
            );
            return 1;
        }
        if let Err(err) = std::fs::create_dir_all(out_dir) {
            let _ = writeln!(
                stderr,
                "error: failed to create output directory `{}`: {err}",
                out_dir.display()
            );
            return 1;
        }
        let write_split_file = |dest: &Path, content: &[u8], stderr: &mut W2| -> bool {
            if would_overwrite_input_source(dest, &program) {
                let _ = writeln!(
                    stderr,
                    "error: refusing to overwrite input source file `{}`",
                    dest.display()
                );
                return false;
            }
            if let Err(err) = std::fs::write(dest, content) {
                let _ = writeln!(
                    stderr,
                    "error: failed to write output file `{}`: {err}",
                    dest.display()
                );
                return false;
            }
            true
        };
        if args.format == BuildFormat::Sim {
            let top_name = primary_top_name(&design);
            let max_units = args
                .sim_split_units
                .unwrap_or_else(|| resolve_cli_jobs(args.jobs).clamp(1, 16));
            let header_name = format!("{top_name}.sim.hpp");
            let split_opts = SplitSimOptions {
                sim: SimOptions {
                    fuse_pipelines: !args.sim_no_fuse,
                    class_name: None,
                    enable_trace: args.sim_trace,
                    threads: args.sim_threads,
                    force_partition: false,
                    codegen_threads: args.jobs,
                    ..SimOptions::default()
                },
                max_units,
                header_name: header_name.clone(),
                unit_stem: top_name,
            };
            let split_out = match emit_sim_split(&design, &split_opts) {
                Ok(out) => out,
                Err(err) => {
                    let _ = writeln!(stderr, "error: {err}");
                    return 1;
                }
            };
            let hdr_dest = out_dir.join(&header_name);
            if !write_split_file(&hdr_dest, split_out.header.as_bytes(), stderr) {
                return 1;
            }
            for unit in split_out.units {
                let dest = out_dir.join(&unit.filename);
                if !write_split_file(&dest, unit.source.as_bytes(), stderr) {
                    return 1;
                }
            }
            return 0;
        }
        let units = emit_sv_split(&design, &SvOptions::default());
        for (mod_name, sv_code) in units {
            let dest = out_dir.join(format!("{mod_name}.sv"));
            if !write_split_file(&dest, sv_code.as_bytes(), stderr) {
                return 1;
            }
        }
        return 0;
    }

    let artifact = match args.format {
        BuildFormat::Sv => emit_sv(&design, &SvOptions::default()),
        BuildFormat::Firrtl => match emit_firrtl(&design, &FirrtlOptions::default()) {
            Ok(fir) => fir,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        #[cfg(feature = "dyno")]
        BuildFormat::Dyno => match emit_dyno(&design, &DynoOptions::default()) {
            Ok(dyno) => dyno,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        #[cfg(not(feature = "dyno"))]
        BuildFormat::Dyno => unreachable!("checked at start of run_build"),
        BuildFormat::Sim => match emit_sim(
            &design,
            &SimOptions {
                fuse_pipelines: !args.sim_no_fuse,
                class_name: None,
                enable_trace: args.sim_trace,
                threads: args.sim_threads,
                force_partition: false,
                codegen_threads: args.jobs,
                ..SimOptions::default()
            },
        ) {
            Ok(cpp) => cpp,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        BuildFormat::SimGpu => match emit_gpu_sim(
            &design,
            &GpuSimOptions {
                fuse_pipelines: !args.sim_no_fuse,
                ..GpuSimOptions::default()
            },
        ) {
            Ok(hpp) => hpp,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        BuildFormat::RustTest => match emit_rust_bindings(
            &design,
            &RustBindgenOptions {
                codegen_threads: args.jobs,
                ..RustBindgenOptions::default()
            },
        ) {
            Ok(b) => b.rust_code,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        BuildFormat::CppTest => match emit_cpp_bindings(
            &design,
            &CppBindgenOptions {
                namespace: args.cpp_namespace.clone(),
                codegen_threads: args.jobs,
                ..CppBindgenOptions::default()
            },
        ) {
            Ok(b) => b.header,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        BuildFormat::Layout => crate::sim::layout(&design),
        BuildFormat::Ir => match design.to_json_pretty() {
            Ok(mut json) => {
                json.push('\n');
                json
            }
            Err(err) => {
                let _ = writeln!(stderr, "error: failed to serialize IR: {err}");
                return 1;
            }
        },
        BuildFormat::RohdStub => emit_rohd_stubs(&design),
    };

    match &args.out {
        None => {
            if let Err(err) = stdout.write_all(artifact.as_bytes()) {
                let _ = writeln!(stderr, "error: failed to write output: {err}");
                return 1;
            }
            if let Err(err) = stdout.flush() {
                let _ = writeln!(stderr, "error: failed to flush output: {err}");
                return 1;
            }
        }
        Some(out_path) => {
            let dest = resolve_output_path(out_path, &design, args.format);
            if would_overwrite_input_source(&dest, &program) {
                let _ = writeln!(
                    stderr,
                    "error: refusing to overwrite input source file `{}`",
                    dest.display()
                );
                return 1;
            }
            if let Some(parent) = dest.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                let _ = writeln!(
                    stderr,
                    "error: failed to create output directory `{}`: {err}",
                    parent.display()
                );
                return 1;
            }
            if let Err(err) = std::fs::write(&dest, artifact.as_bytes()) {
                let _ = writeln!(
                    stderr,
                    "error: failed to write output file `{}`: {err}",
                    dest.display()
                );
                return 1;
            }
        }
    }

    0
}

fn primary_top_name(design: &IrDesign) -> String {
    let top = design
        .top_modules
        .first()
        .and_then(|&id| design.module(id))
        .or_else(|| design.modules.iter().find(|m| m.is_top))
        .or_else(|| design.modules.first());
    match top {
        Some(m) => sanitize_ident(&m.name),
        None => "design".to_string(),
    }
}

fn resolve_output_path(out_path: &Path, design: &IrDesign, format: BuildFormat) -> PathBuf {
    let raw = out_path.as_os_str().to_string_lossy();
    let has_trailing_sep = raw.ends_with('/') || raw.ends_with(std::path::MAIN_SEPARATOR);
    if out_path.is_dir() || has_trailing_sep {
        let filename = format!("{}.{}", primary_top_name(design), format.extension());
        out_path.join(filename)
    } else {
        out_path.to_path_buf()
    }
}

fn would_overwrite_input_source(dest: &Path, program: &neo_workspace::LoadedProgram) -> bool {
    let dest_canon = std::fs::canonicalize(dest).unwrap_or_else(|_| {
        if dest.is_absolute() {
            normalize_lexical_path(dest)
        } else if let Ok(cwd) = std::env::current_dir() {
            normalize_lexical_path(&cwd.join(dest))
        } else {
            normalize_lexical_path(dest)
        }
    });

    let entry_canon = std::fs::canonicalize(&program.entry_path)
        .unwrap_or_else(|_| normalize_lexical_path(&program.entry_path));
    if dest_canon == entry_canon {
        return true;
    }

    program.file_paths.keys().any(|src_path| {
        let src_canon =
            std::fs::canonicalize(src_path).unwrap_or_else(|_| normalize_lexical_path(src_path));
        dest_canon == src_canon
    })
}

fn fnv1a_64_feed(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_feed(0xcbf29ce484222325, bytes)
}

fn run_sim<W1: Write, W2: Write>(args: &SimArgs, stdout: &mut W1, stderr: &mut W2) -> i32 {
    let cfg = FrontendConfig {
        path: &args.path,
        root: args.root.as_deref(),
        color: args.color,
        message_format: args.message_format,
        deny_warnings: args.deny_warnings,
        z3_timeout: args.z3_timeout,
        z3_rlimit: args.z3_rlimit,
    };
    let Some((_program, design)) = load_check_and_elaborate(
        &cfg,
        args.top.as_deref(),
        neo_elab::ElabOptions::default(),
        stderr,
    ) else {
        return 1;
    };

    let cache_dir = std::env::temp_dir().join("neo-sim-cache");
    if let Err(err) = std::fs::create_dir_all(&cache_dir) {
        let _ = writeln!(stderr, "error: failed to create cache dir: {err}");
        return 1;
    }

    let effective_jobs = resolve_cli_jobs(args.jobs);
    let bin_path = if effective_jobs > 1 && should_split_interactive(&design) {
        let max_units = effective_jobs.min(16);
        let split_out = match emit_interactive_split(&design, max_units, effective_jobs) {
            Ok(out) => out,
            Err(err) => {
                let _ = writeln!(stderr, "error: failed to emit simulator: {err}");
                return 1;
            }
        };
        let top_name = primary_top_name(&design);
        let header_name = format!("{top_name}.sim.hpp");
        let mut h = fnv1a_64(b"split\0");
        h = fnv1a_64_feed(h, args.cxx.as_deref().unwrap_or("").as_bytes());
        h = fnv1a_64_feed(h, b"\0");
        h = fnv1a_64_feed(h, split_out.header.as_bytes());
        for unit in &split_out.units {
            h = fnv1a_64_feed(h, b"\0");
            h = fnv1a_64_feed(h, unit.filename.as_bytes());
            h = fnv1a_64_feed(h, b"\0");
            h = fnv1a_64_feed(h, unit.source.as_bytes());
        }
        let bin_path = cache_dir.join(format!("sim_{h:016x}{}", std::env::consts::EXE_SUFFIX));
        if !bin_path.is_file() {
            let pid = std::process::id();
            let seq = SIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_dir = TempDirGuard(cache_dir.join(format!("sim_build_{h:016x}_{pid}_{seq}")));
            if let Err(err) = std::fs::create_dir_all(tmp_dir.path()) {
                let _ = writeln!(stderr, "error: failed to create build dir: {err}");
                return 1;
            }
            if let Err(err) =
                std::fs::write(tmp_dir.path().join(&header_name), split_out.header.as_bytes())
            {
                let _ = writeln!(stderr, "error: failed to write simulator header: {err}");
                return 1;
            }
            let mut unit_paths = Vec::with_capacity(split_out.units.len());
            for (idx, unit) in split_out.units.iter().enumerate() {
                let cpp_path = tmp_dir.path().join(&unit.filename);
                let obj_path = tmp_dir.path().join(format!("u_{idx}.o"));
                if let Err(err) = std::fs::write(&cpp_path, unit.source.as_bytes()) {
                    let _ = writeln!(stderr, "error: failed to write simulator source: {err}");
                    return 1;
                }
                unit_paths.push((cpp_path, obj_path));
            }
            let candidates: Vec<&str> = match &args.cxx {
                Some(c) => vec![c.as_str()],
                None => vec!["clang++", "g++", "c++"],
            };
            let mut selected_cxx: Option<&str> = None;
            let mut last_err = String::new();
            for &cxx in &candidates {
                match std::process::Command::new(cxx)
                    .arg("--version")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                {
                    Ok(st) if st.success() => {
                        selected_cxx = Some(cxx);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        last_err = format!("compiler `{cxx}` not found");
                    }
                    Ok(_) | Err(_) => {
                        selected_cxx = Some(cxx);
                        break;
                    }
                }
            }
            let Some(cxx) = selected_cxx else {
                let _ = writeln!(stderr, "error: failed to compile simulator: {last_err}");
                return 1;
            };

            let next_unit = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let err_msg = std::sync::Mutex::new(String::new());
            let worker_count = effective_jobs.min(unit_paths.len().max(1));
            std::thread::scope(|s| {
                for _ in 0..worker_count {
                    s.spawn(|| {
                        while !failed.load(Ordering::Relaxed) {
                            let idx = next_unit.fetch_add(1, Ordering::Relaxed);
                            if idx >= unit_paths.len() {
                                break;
                            }
                            let (ref cpp_path, ref obj_path) = unit_paths[idx];
                            let out = std::process::Command::new(cxx)
                                .args(["-O2", "-std=c++20", "-I"])
                                .arg(tmp_dir.path())
                                .arg("-c")
                                .arg(cpp_path)
                                .arg("-o")
                                .arg(obj_path)
                                .output();
                            match out {
                                Ok(o) if o.status.success() => {}
                                Ok(o) => {
                                    failed.store(true, Ordering::Relaxed);
                                    let mut guard = err_msg.lock().unwrap();
                                    if guard.is_empty() {
                                        *guard = format!(
                                            "{cxx} failed:\n{}",
                                            String::from_utf8_lossy(&o.stderr)
                                        );
                                    }
                                }
                                Err(e) => {
                                    failed.store(true, Ordering::Relaxed);
                                    let mut guard = err_msg.lock().unwrap();
                                    if guard.is_empty() {
                                        *guard = format!("failed to invoke `{cxx}`: {e}");
                                    }
                                }
                            }
                        }
                    });
                }
            });

            if failed.load(Ordering::Relaxed) {
                let msg = err_msg.into_inner().unwrap_or_default();
                let _ = writeln!(stderr, "error: failed to compile simulator: {msg}");
                return 1;
            }

            let tmp_seq = SIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_bin = TempFileGuard(cache_dir.join(format!(
                "sim_{h:016x}_{pid}_{tmp_seq}.tmp{}",
                std::env::consts::EXE_SUFFIX
            )));
            let mut link_cmd = std::process::Command::new(cxx);
            for (_, obj_path) in &unit_paths {
                link_cmd.arg(obj_path);
            }
            link_cmd.arg("-o").arg(tmp_bin.path());
            match link_cmd.output() {
                Ok(out) if out.status.success() => {
                    if let Err(err) = std::fs::rename(tmp_bin.path(), &bin_path)
                        && !bin_path.is_file()
                    {
                        let _ = writeln!(
                            stderr,
                            "error: failed to install compiled simulator `{}`: {err}",
                            bin_path.display()
                        );
                        return 1;
                    }
                }
                Ok(out) => {
                    let _ = writeln!(
                        stderr,
                        "error: failed to compile simulator: {cxx} link failed:\n{}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    return 1;
                }
                Err(e) => {
                    let _ = writeln!(
                        stderr,
                        "error: failed to compile simulator: failed to invoke `{cxx}`: {e}"
                    );
                    return 1;
                }
            }
        }
        bin_path
    } else {
        let cpp_source = match emit_interactive_cpp(&design) {
            Ok(src) => src,
            Err(err) => {
                let _ = writeln!(stderr, "error: failed to emit simulator: {err}");
                return 1;
            }
        };

        let hash = fnv1a_64(cpp_source.as_bytes());
        let bin_path = cache_dir.join(format!("sim_{hash:016x}{}", std::env::consts::EXE_SUFFIX));

        if !bin_path.is_file() {
            let pid = std::process::id();
            let seq = SIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let cpp_guard =
                TempFileGuard(cache_dir.join(format!("sim_{hash:016x}_{pid}_{seq}.cpp")));
            if let Err(err) = std::fs::write(cpp_guard.path(), cpp_source.as_bytes()) {
                let _ = writeln!(stderr, "error: failed to write simulator source: {err}");
                return 1;
            }
            let candidates: Vec<&str> = match &args.cxx {
                Some(c) => vec![c.as_str()],
                None => vec!["clang++", "g++", "c++"],
            };
            let mut compiled = false;
            let mut last_err = String::new();
            for cxx in candidates {
                let tmp_seq = SIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_bin = TempFileGuard(cache_dir.join(format!(
                    "sim_{hash:016x}_{pid}_{tmp_seq}.tmp{}",
                    std::env::consts::EXE_SUFFIX
                )));
                let res = std::process::Command::new(cxx)
                    .args(["-O2", "-std=c++20"])
                    .arg(cpp_guard.path())
                    .arg("-o")
                    .arg(tmp_bin.path())
                    .output();
                match res {
                    Ok(out) if out.status.success() => {
                        if let Err(err) = std::fs::rename(tmp_bin.path(), &bin_path)
                            && !bin_path.is_file()
                        {
                            last_err = format!(
                                "failed to install compiled simulator `{}`: {err}",
                                bin_path.display()
                            );
                            break;
                        }
                        compiled = true;
                        break;
                    }
                    Ok(out) => {
                        last_err =
                            format!("{cxx} failed:\n{}", String::from_utf8_lossy(&out.stderr));
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        last_err = format!("compiler `{cxx}` not found");
                        continue;
                    }
                    Err(e) => {
                        last_err = format!("failed to invoke `{cxx}`: {e}");
                        break;
                    }
                }
            }
            if !compiled {
                let _ = writeln!(stderr, "error: failed to compile simulator: {last_err}");
                return 1;
            }
        }
        bin_path
    };

    if args.interactive {
        let status = std::process::Command::new(&bin_path)
            .arg("--interactive")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status();
        return match status {
            Ok(s) => s.code().unwrap_or(1),
            Err(err) => {
                let _ = writeln!(stderr, "error: failed to launch simulator: {err}");
                1
            }
        };
    }

    let mut cmd = std::process::Command::new(&bin_path);
    cmd.arg("--cycles").arg(args.cycles.to_string());
    if args.reset_cycles > 0 {
        cmd.arg("--reset-cycles").arg(args.reset_cycles.to_string());
    }
    if let Some(ref clk) = args.clock {
        cmd.arg("--clock").arg(clk);
    }

    let temp_wave = if args.wave.is_none() && args.vcd.is_none() {
        let seq = SIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        Some(TempFileGuard(cache_dir.join(format!(
            "tmp_{}_{seq}.neowave",
            std::process::id()
        ))))
    } else {
        None
    };

    if let Some(ref wave_path) = args.wave {
        cmd.arg("--wave").arg(wave_path);
    } else if let Some(ref tmp) = temp_wave {
        cmd.arg("--wave").arg(tmp.path());
    }
    if let Some(ref vcd_path) = args.vcd {
        cmd.arg("--vcd").arg(vcd_path);
    }

    let out = match cmd.output() {
        Ok(o) => o,
        Err(err) => {
            let _ = writeln!(stderr, "error: failed to run simulator: {err}");
            return 1;
        }
    };
    if !out.status.success() {
        let _ = write!(stderr, "{}", String::from_utf8_lossy(&out.stderr));
        return out.status.code().unwrap_or(1);
    }

    if let Some(ref tmp) = temp_wave {
        let text = match std::fs::read_to_string(tmp.path()) {
            Ok(t) => t,
            Err(err) => {
                let _ = writeln!(stderr, "error: failed to read waveform: {err}");
                return 1;
            }
        };
        match format_neowave_table(&text, 0, sim_table_max_rows(args.cycles, args.reset_cycles)) {
            Ok(table) => {
                let _ = write!(stdout, "{table}");
            }
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        }
    }

    0
}

fn run_wave<W1: Write, W2: Write>(args: &WaveArgs, stdout: &mut W1, stderr: &mut W2) -> i32 {
    let text = match std::fs::read_to_string(&args.file) {
        Ok(t) => t,
        Err(err) => {
            let _ = writeln!(
                stderr,
                "error: failed to read `{}`: {err}",
                args.file.display()
            );
            return 1;
        }
    };

    if let Some(ref vcd_path) = args.to_vcd {
        let vcd = match neowave_to_vcd(&text) {
            Ok(v) => v,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        };
        if vcd_path.as_os_str() == "-" {
            let _ = write!(stdout, "{vcd}");
        } else if let Err(err) = std::fs::write(vcd_path, vcd.as_bytes()) {
            let _ = writeln!(
                stderr,
                "error: failed to write `{}`: {err}",
                vcd_path.display()
            );
            return 1;
        }
        return 0;
    }

    match format_neowave_table(&text, args.start, args.count) {
        Ok(table) => {
            let _ = write!(stdout, "{table}");
            0
        }
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sim_table_max_rows;

    #[test]
    fn sim_table_max_rows_saturates_without_overflow() {
        assert_eq!(sim_table_max_rows(u64::MAX, 0), usize::MAX);
        assert_eq!(sim_table_max_rows(u64::MAX, 1), usize::MAX);
        assert_eq!(sim_table_max_rows(u64::MAX - 1, 1), usize::MAX);
        assert_eq!(sim_table_max_rows(16, 3), 20);
    }
}
