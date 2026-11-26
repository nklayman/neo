pub mod cli;
pub mod lsp;

pub use cli::{BuildArgs, BuildFormat, CheckArgs, Cli, ColorChoice, Command, run_cli};
pub use lsp::run_lsp_io;
