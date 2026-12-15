//! Out-of-process MCP bridge plugin binary for `oxide-code`.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use ox_plugin_mcp::{McpConfig, serve};
use tracing_subscriber::EnvFilter;

/// CLI arguments for `ox-plugin-mcp`.
#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-mcp",
    version,
    about = "MCP bridge plugin for oxide-code"
)]
struct Cli {
    /// Path to a TOML or JSON MCP server configuration file.
    #[arg(short, long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Add a stdio MCP server (`NAME=COMMAND [ARGS...]`).
    #[arg(long, value_name = "NAME=COMMAND")]
    stdio: Vec<String>,

    /// Add a Streamable HTTP MCP server (`NAME=URL`).
    #[arg(long, value_name = "NAME=URL")]
    http: Vec<String>,

    /// Optional Unix domain socket path for local IPC (`tools/list` and `tool/call`).
    #[arg(long, env = "OX_MCP_SOCK", value_name = "PATH")]
    listen: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    let mut config = match cli.config {
        Some(path) => McpConfig::from_file(&path)?,
        None => McpConfig::default(),
    };
    for spec in &cli.stdio {
        config.add_stdio_cli(spec)?;
    }
    for spec in &cli.http {
        config.add_http_cli(spec)?;
    }

    serve(tokio::io::stdin(), tokio::io::stdout(), config, cli.listen).await?;
    Ok(())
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
