//! Out-of-process declarative prompt and agent guard hooks plugin binary for `oxide-code`.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use ox_plugin_guard::{GuardConfig, serve_with_overlays};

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
    let overlays = cli
        .overlay
        .iter()
        .map(|path| {
            let cfg = GuardConfig::from_file(path)?;
            if cfg.auto_classifier.is_some() {
                eprintln!(
                    "ox-plugin-guard: ignoring [auto_classifier] in project guard overlay `{}` because global config is authoritative",
                    path.display()
                );
            }
            Ok(cfg)
        })
        .collect::<Result<Vec<_>>>()?;

    serve_with_overlays(tokio::io::stdin(), tokio::io::stdout(), base, overlays).await
}
