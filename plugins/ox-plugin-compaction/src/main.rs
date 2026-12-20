//! Out-of-process conversation compaction plugin binary for `oxide-code`.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-compaction",
    version,
    about = "Conversation compaction plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    ox_plugin_compaction::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
