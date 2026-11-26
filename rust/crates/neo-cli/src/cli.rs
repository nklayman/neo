use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use neo_diag::{Diagnostic, DiagnosticFormatter};
use neo_firrtl::{FirrtlOptions, emit_firrtl};
use neo_ir::{IrDesign, sanitize_ident};
use neo_sv::{SvOptions, emit_rohd_stubs, emit_sv};
use neo_workspace::{PhysicalSourceProvider, Workspace};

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
    /// Start the Neo Language Server Protocol (LSP) server over stdio.
    Lsp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BuildFormat {
    Sv,
    Firrtl,
    Ir,
    #[value(name = "rohd-stub")]
    RohdStub,
}

impl BuildFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            BuildFormat::Sv => "sv",
            BuildFormat::Firrtl => "fir",
            BuildFormat::Ir => "neo.ir.json",
            BuildFormat::RohdStub => "rohd.dart",
        }
    }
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

    /// Output file or existing directory (defaults to stdout).
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Omit unused default clock ports from generated modules.
    #[arg(long)]
    pub prune_unused_clocks: bool,

    /// Coerce 4-state `x`/`z` literals to `0` when emitting FIRRTL.
    #[arg(long)]
    pub allow_x_as_zero: bool,

    /// Control ANSI color output for diagnostics.
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,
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
        Command::Lsp => {
            let stdin = std::io::stdin();
            match crate::lsp::run_lsp_io(stdin.lock(), stdout) {
                Ok(()) => 0,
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

fn write_diagnostics<W: Write>(
    stderr: &mut W,
    diags: &[Diagnostic],
    workspace: &Workspace,
    use_color: bool,
) {
    if diags.is_empty() {
        return;
    }
    let formatted = DiagnosticFormatter::new(use_color).format_all(diags, workspace.source_db());
    let _ = write!(stderr, "{formatted}");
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

    let checked = neo_check::check_program(&program);
    write_diagnostics(stderr, &checked.diagnostics, &workspace, use_color);

    if checked.has_errors() { 1 } else { 0 }
}

fn run_build<W1: Write, W2: Write>(args: &BuildArgs, stdout: &mut W1, stderr: &mut W2) -> i32 {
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

    let checked = neo_check::check_program(&program);
    write_diagnostics(stderr, &checked.diagnostics, &workspace, use_color);
    if checked.has_errors() {
        return 1;
    }

    let elab = neo_elab::elaborate(&program, &checked);
    write_diagnostics(stderr, &elab.diagnostics, &workspace, use_color);
    let Some(design) = elab.design else {
        return 1;
    };
    if Diagnostic::has_errors(&elab.diagnostics) {
        return 1;
    }

    let artifact = match args.format {
        BuildFormat::Sv => emit_sv(
            &design,
            &SvOptions {
                prune_unused_clocks: args.prune_unused_clocks,
            },
        ),
        BuildFormat::Firrtl => match emit_firrtl(
            &design,
            &FirrtlOptions {
                allow_x_as_zero: args.allow_x_as_zero,
                prune_unused_clocks: args.prune_unused_clocks,
            },
        ) {
            Ok(fir) => fir,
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
    if out_path.is_dir() {
        let filename = format!("{}.{}", primary_top_name(design), format.extension());
        out_path.join(filename)
    } else {
        out_path.to_path_buf()
    }
}
