//! Out-of-process MCP bridge plugin binary for `oxide-code`.

use std::io::Read as _;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use ox_plugin_mcp::{McpConfig, authenticate_server_cli, serve};
use tracing_subscriber::EnvFilter;

/// CLI arguments for `ox-plugin-mcp`.
#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-mcp",
    version,
    about = "MCP bridge plugin for oxide-code"
)]
struct Cli {
    /// Optional subcommand (defaults to stdio JSON-RPC plugin server).
    #[command(subcommand)]
    command: Option<Command>,

    /// Path to a TOML or JSON MCP server configuration file.
    #[arg(short, long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Read JSON MCP configuration from stdin (used by `ox mcp auth` to avoid secrets in argv).
    #[arg(long, global = true)]
    config_stdin: bool,

    /// Add a stdio MCP server (`NAME=COMMAND [ARGS...]`).
    #[arg(long, value_name = "NAME=COMMAND")]
    stdio: Vec<String>,

    /// Add a Streamable HTTP MCP server (`NAME=URL`).
    #[arg(long, value_name = "NAME=URL")]
    http: Vec<String>,

    /// Optional Unix domain socket path for local JSON-RPC IPC.
    #[arg(long, env = "OX_MCP_SOCK", value_name = "PATH")]
    listen: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run interactive OAuth 2.1 authentication for a configured remote MCP server.
    Auth {
        /// Configured MCP server name.
        server: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    let mut config = match cli.config {
        Some(path) => McpConfig::from_file(&path)?,
        None => McpConfig::default(),
    };
    if cli.config_stdin {
        let mut raw = String::new();
        std::io::stdin().read_to_string(&mut raw)?;
        if !raw.trim().is_empty() {
            let overlay = McpConfig::from_json_str(&raw)?;
            config.merge_from(overlay);
        }
    }
    for spec in &cli.stdio {
        config.add_stdio_cli(spec)?;
    }
    for spec in &cli.http {
        config.add_http_cli(spec)?;
    }

    match cli.command {
        Some(Command::Auth { server }) => {
            let message = authenticate_server_cli(&config, &server).await?;
            println!("{message}");
        }
        None => {
            serve(tokio::io::stdin(), tokio::io::stdout(), config, cli.listen).await?;
        }
    }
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
