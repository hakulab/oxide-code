//! Out-of-process declarative prompt and agent guard hooks plugin binary for `oxide-code`.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use ox_plugin_guard::{GuardConfig, GuardServerOptions, serve};

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-guard",
    version,
    about = "Declarative prompt and agent guard hooks plugin for oxide-code"
)]
struct Cli {
    /// Path(s) to global (Layer 1) TOML guard configuration files.
    #[arg(short, long, value_name = "PATH")]
    config: Vec<PathBuf>,
    /// Path(s) to project (Layer 2) non-weakening TOML guard overlay files.
    #[arg(short, long, value_name = "PATH")]
    overlay: Vec<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let base = GuardConfig::from_override_files(&cli.config)?;
    let mut overlays = Vec::with_capacity(cli.overlay.len());
    let mut overlay_warnings = Vec::new();
    for path in &cli.overlay {
        let cfg = GuardConfig::from_file(path)?;
        for warning in cfg.overlay_warnings(path) {
            eprintln!("{warning}");
            overlay_warnings.push(warning);
        }
        overlays.push(cfg);
    }

    serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        GuardServerOptions::new(base).with_overlays(overlays, overlay_warnings),
    )
    .await
}
