//! Out-of-process OpenAI `ChatGPT` / Codex OAuth provider authentication plugin binary for
//! `oxide-code`.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-auth-openai",
    version,
    about = "OpenAI ChatGPT/Codex OAuth provider authentication plugin for oxide-code"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    ox_plugin_auth_openai::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
