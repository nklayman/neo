pub mod cli;
pub mod toolchain;
pub mod update;
pub use neo_lsp as lsp;

pub use cli::{
    BuildArgs, BuildFormat, CheckArgs, Cli, ColorChoice, Command, InitArgs, LspArgs, MessageFormat,
    run_cli,
};
pub use neo_lsp::{run_lsp_io, run_lsp_io_with_exit_code};
pub use update::{AutoUpdateMode, UpdateArgs};

mod sim;
