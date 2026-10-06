//! `remotease` — one binary, three surfaces: the `serve`/`mcp` platform
//! modes, the management CLI, and the `dash` TUI. All parsing lives in
//! `cli::args`; dispatch in `cli::run`; platform plumbing in `platform`.

mod cli;
mod platform;
mod update;

use anyhow::Result;
use clap::Parser;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = cli::Cli::parse();
    if let Err(err) = cli::run(cli).await {
        cli::report_error(&err);
        std::process::exit(1);
    }
    Ok(())
}
