use std::process::ExitCode;

fn main() -> ExitCode {
    let code = neo_cli::run_cli(std::env::args_os(), std::io::stdout(), std::io::stderr());
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
