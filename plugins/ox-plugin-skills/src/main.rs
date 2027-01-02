//! Out-of-process `SKILL.md` skills plugin binary for `oxide-code`.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-skills",
    version,
    about = "SKILL.md discovery, loading, inline triggers, and compaction preservation plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    ox_plugin_skills::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
