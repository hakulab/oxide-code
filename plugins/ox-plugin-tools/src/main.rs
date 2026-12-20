//! Out-of-process core filesystem and shell tools plugin binary for `oxide-code`.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-tools",
    version,
    about = "Core filesystem, search, and shell tools plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    ox_plugin_tools::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
