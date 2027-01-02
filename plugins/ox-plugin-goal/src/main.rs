//! Out-of-process configurable goal loop and completeness gate plugin binary for `oxide-code`.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use ox_plugin_goal::{GoalConfig, GoalServerOptions, serve};

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-goal",
    version,
    about = "Configurable goal loop and completeness gate plugin for oxide-code"
)]
struct Cli {
    /// Path(s) to global TOML goal configuration files.
    #[arg(short, long, value_name = "PATH")]
    config: Vec<PathBuf>,
    /// Path(s) to project TOML goal overlay files.
    #[arg(short, long, value_name = "PATH")]
    overlay: Vec<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let base = GoalConfig::from_files(&cli.config)?;
    let overlays = cli
        .overlay
        .iter()
        .map(|path| GoalConfig::from_file(path))
        .collect::<Result<Vec<_>>>()?;

    serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        GoalServerOptions::new(base).with_overlays(overlays),
    )
    .await
}
