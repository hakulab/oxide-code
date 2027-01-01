//! Standalone `ox-plugin-statusline` binary for `oxide-code`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use clap::Parser;
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use ox_plugin_statusline::protocol::StatusLineInput;
use ox_plugin_statusline::render::StatuslineEngine;
use ox_plugin_statusline::server::{DEFAULT_IDLE_TIMEOUT, serve_socket, serve_stdio};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-statusline",
    version,
    about = "Bundled statusline renderer plugin for oxide-code"
)]
struct Cli {
    /// Render one `StatusLineInput` JSON object from stdin and exit.
    #[arg(long, conflicts_with = "socket")]
    once: bool,
    /// Serve JSON-RPC requests over a Unix domain socket.
    #[arg(
        long,
        value_name = "PATH",
        allow_hyphen_values = true,
        value_parser = OsStringValueParser::new().try_map(parse_non_empty_path)
    )]
    socket: Option<PathBuf>,
    /// Exit after idle seconds with no connected clients (requires `--socket`).
    #[arg(long, value_name = "SECONDS", requires = "socket")]
    idle_timeout: Option<u64>,
}

fn parse_non_empty_path(raw: OsString) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    Ok(PathBuf::from(raw))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.once {
        let mut raw = String::new();
        tokio::io::stdin()
            .read_to_string(&mut raw)
            .await
            .context("failed to read stdin")?;
        let input: StatusLineInput =
            serde_json::from_str(&raw).context("invalid StatusLineInput JSON")?;
        let output = StatuslineEngine::for_once()
            .render(&input)
            .await
            .map_err(anyhow::Error::msg)?;
        let mut stdout = tokio::io::stdout();
        let mut payload = output.lines.join("\n");
        payload.push('\n');
        stdout
            .write_all(payload.as_bytes())
            .await
            .context("failed to write stdout")?;
        stdout.flush().await.context("failed to write stdout")?;
        return Ok(());
    }

    let engine = Arc::new(StatuslineEngine::new());
    if let Some(path) = cli.socket {
        let idle_timeout = cli
            .idle_timeout
            .map_or(DEFAULT_IDLE_TIMEOUT, Duration::from_secs);
        serve_socket(path, idle_timeout, engine).await?;
    } else {
        serve_stdio(tokio::io::stdin(), tokio::io::stdout(), engine).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;

    #[test]
    fn cli_contract_parses_and_rejects_invalid_flag_combinations() {
        Cli::command().debug_assert();

        let parsed = Cli::try_parse_from(["ox-plugin-statusline", "--socket", "-cache/ox.sock"])
            .expect("hyphen-prefixed socket path should parse");
        assert_eq!(parsed.socket, Some(PathBuf::from("-cache/ox.sock")));

        for args in [
            &["ox-plugin-statusline", "--socket", ""][..],
            &["ox-plugin-statusline", "--once", "--socket", "x"][..],
            &["ox-plugin-statusline", "--idle-timeout", "10"][..],
        ] {
            assert!(
                Cli::try_parse_from(args).is_err(),
                "expected clap parse error for {args:?}"
            );
        }
    }
}
