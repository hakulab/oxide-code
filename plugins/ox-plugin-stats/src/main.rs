//! Out-of-process `/stats` plugin binary for `oxide-code`.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-stats",
    version,
    about = "Usage statistics (/stats) plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    ox_plugin_stats::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
