//! Out-of-process timer, cron, and model self-scheduling plugin binary for `oxide-code`.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-schedule",
    version,
    about = "Timers, cron, and model self-scheduling plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    ox_plugin_schedule::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
