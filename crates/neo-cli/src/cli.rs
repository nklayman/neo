use std::ffi::OsString;
use std::io::{BufReader, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use neo_diag::{Diagnostic, DiagnosticFormatter, Severity, SourceDb};
use neo_dyno::{DynoOptions, emit_dyno};
use neo_firrtl::{FirrtlOptions, emit_firrtl};
use neo_ir::{IrDesign, sanitize_ident};
use neo_sim::{SimOptions, emit_sim};
use neo_sv::{SvOptions, emit_rohd_stubs, emit_sv, emit_sv_split};
use neo_workspace::{
    MANIFEST_FILE_NAME, PhysicalSourceProvider, Workspace, normalize_lexical_path,
};
use serde_json::json;

/// Neo hardware description language compiler and LSP server.
#[derive(Debug, Parser)]
#[command(
    name = "neo",
    version,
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
    /// Elaborate and compile a Neo project or file to hardware artifacts.
    Build(BuildArgs),
    /// Initialize a new Neo project with `neo.toml` and `src/main.neo`.
    Init(InitArgs),
    /// Start the Neo Language Server Protocol (LSP) server over stdio.
    Lsp(LspArgs),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BuildFormat {
    Sv,
    Firrtl,
    Dyno,
    Sim,
    Ir,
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
            BuildFormat::Ir => "neo.ir.json",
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

    /// Emit one `.sv` file per module into `--out <DIR>` (requires `--format sv` and `--out`).
    #[arg(long)]
    pub split_files: bool,

    /// Disable `SingleCycle` pipeline stage fusion when emitting `--format sim` (reference mode).
    #[arg(long)]
    pub sim_no_fuse: bool,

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
        Command::Check(check_args) => run_check(&check_args, &mut stderr),
        Command::Build(build_args) => run_build(&build_args, &mut stdout, &mut stderr),
        Command::Init(init_args) => run_init(&init_args, &mut stdout, &mut stderr),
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

fn format_path_relative_to_cwd(path: &Path, cwd: &Path, canon_cwd: Option<&Path>) -> Option<String> {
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
                        (sf.name.as_str(), s.line + 1, s.col + 1, e.line + 1, e.col + 1)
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

fn run_check<W: Write>(args: &CheckArgs, stderr: &mut W) -> i32 {
    let use_color = should_use_color(args.color);
    let provider = PhysicalSourceProvider::new();
    let mut workspace = Workspace::new();

    let (_config, program) = match workspace.load_project(&args.path, &provider, args.root.as_deref())
    {
        Ok(loaded) => loaded,
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            return 1;
        }
    };

    let checked = neo_check::check_program_with_options(
        &program,
        &neo_check::CheckOptions {
            z3_timeout_ms: args.z3_timeout,
            z3_rlimit: args.z3_rlimit,
            collect_ide_info: false,
        },
    );
    write_diagnostics(
        stderr,
        &checked.diagnostics,
        &workspace,
        use_color,
        args.message_format,
    );

    if has_blocking_diagnostics(&checked.diagnostics, args.deny_warnings) {
        1
    } else {
        0
    }
}

fn run_build<W1: Write, W2: Write>(args: &BuildArgs, stdout: &mut W1, stderr: &mut W2) -> i32 {
    if args.split_files {
        if args.format != BuildFormat::Sv {
            let _ = writeln!(
                stderr,
                "error: `--split-files` is only supported with `--format sv`"
            );
            return 1;
        }
        if args.out.is_none() {
            let _ = writeln!(
                stderr,
                "error: `--split-files` requires `--out <DIR>`"
            );
            return 1;
        }
    }

    let use_color = should_use_color(args.color);
    let provider = PhysicalSourceProvider::new();
    let mut workspace = Workspace::new();

    let (_config, program) = match workspace.load_project(&args.path, &provider, args.root.as_deref())
    {
        Ok(loaded) => loaded,
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}");
            return 1;
        }
    };

    let checked = neo_check::check_program_with_options(
        &program,
        &neo_check::CheckOptions {
            z3_timeout_ms: args.z3_timeout,
            z3_rlimit: args.z3_rlimit,
            collect_ide_info: false,
        },
    );
    write_diagnostics(
        stderr,
        &checked.diagnostics,
        &workspace,
        use_color,
        args.message_format,
    );
    if has_blocking_diagnostics(&checked.diagnostics, args.deny_warnings) {
        return 1;
    }

    let elab = neo_elab::elaborate_with_top(&program, &checked, args.top.as_deref());
    write_diagnostics(
        stderr,
        &elab.diagnostics,
        &workspace,
        use_color,
        args.message_format,
    );
    let Some(design) = elab.design else {
        return 1;
    };
    if has_blocking_diagnostics(&elab.diagnostics, args.deny_warnings) {
        return 1;
    }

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
        let units = emit_sv_split(&design, &SvOptions::default());
        for (mod_name, sv_code) in units {
            let dest = out_dir.join(format!("{mod_name}.sv"));
            if would_overwrite_input_source(&dest, &program) {
                let _ = writeln!(
                    stderr,
                    "error: refusing to overwrite input source file `{}`",
                    dest.display()
                );
                return 1;
            }
            if let Err(err) = std::fs::write(&dest, sv_code.as_bytes()) {
                let _ = writeln!(
                    stderr,
                    "error: failed to write output file `{}`: {err}",
                    dest.display()
                );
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
        BuildFormat::Dyno => match emit_dyno(&design, &DynoOptions::default()) {
            Ok(dyno) => dyno,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
        BuildFormat::Sim => match emit_sim(
            &design,
            &SimOptions {
                fuse_pipelines: !args.sim_no_fuse,
                class_name: None,
            },
        ) {
            Ok(cpp) => cpp,
            Err(err) => {
                let _ = writeln!(stderr, "error: {err}");
                return 1;
            }
        },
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
        let src_canon = std::fs::canonicalize(src_path)
            .unwrap_or_else(|_| normalize_lexical_path(src_path));
        dest_canon == src_canon
    })
}
