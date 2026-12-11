//! Out-of-process declarative prompt and agent guard hooks plugin binary for `oxide-code`.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use ox_plugin_guard::{GuardConfig, serve};

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-guard",
    version,
    about = "Declarative prompt and agent guard hooks plugin for oxide-code"
)]
struct Cli {
    /// Path to a TOML guard configuration file.
    #[arg(short, long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = match cli.config {
        Some(path) => GuardConfig::from_file(&path)?,
        None => GuardConfig::default(),
    };

    serve(tokio::io::stdin(), tokio::io::stdout(), config).await
}
