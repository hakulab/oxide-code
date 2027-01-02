//! Out-of-process model catalog sync and discovery plugin binary for `oxide-code`.

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-catalog",
    version,
    about = "Dynamic model catalog sync and discovery plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    _ = Cli::parse();
    ox_plugin_catalog::serve(tokio::io::stdin(), tokio::io::stdout()).await
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .try_init();
}
