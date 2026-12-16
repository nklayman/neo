use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let mut stderr = std::io::stderr();
    neo_cli::update::maybe_run_auto_update_hook(&args, &mut stderr);
    if let Some(code) = neo_cli::toolchain::maybe_delegate_to_pinned_version(&args, &mut stderr) {
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let code = neo_cli::run_cli(args, std::io::stdout(), stderr);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
