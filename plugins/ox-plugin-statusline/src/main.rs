//! Standalone `ox-plugin-statusline` binary for `oxide-code`.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt as _;

use ox_plugin_statusline::protocol::StatusLineInput;
use ox_plugin_statusline::render::StatuslineEngine;
use ox_plugin_statusline::server::{DEFAULT_IDLE_TIMEOUT, serve_socket, serve_stdio};

enum Mode {
    Stdio,
    Once,
    Socket {
        path: PathBuf,
        idle_timeout: Duration,
    },
    Version,
}

#[tokio::main]
async fn main() -> ExitCode {
    let mode = match parse_args(std::env::args().skip(1)) {
        Ok(mode) => mode,
        Err(msg) => {
            _ = writeln!(io::stderr(), "ox-plugin-statusline: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = run(mode).await {
        _ = writeln!(io::stderr(), "ox-plugin-statusline: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

async fn run(mode: Mode) -> Result<(), String> {
    match mode {
        Mode::Version => {
            println!("ox-plugin-statusline {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }

        Mode::Once => {
            let mut raw = String::new();
            tokio::io::stdin()
                .read_to_string(&mut raw)
                .await
                .map_err(|err| format!("failed to read stdin: {err}"))?;
            let input: StatusLineInput = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid StatusLineInput JSON: {err}"))?;
            let output = StatuslineEngine::new().render(&input).await?;
            let joined = output.lines.join("\n");
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(joined.as_bytes())
                .and_then(|()| stdout.write_all(b"\n"))
                .and_then(|()| stdout.flush())
                .map_err(|err| format!("failed to write stdout: {err}"))
        }

        Mode::Stdio => {
            let engine = Arc::new(StatuslineEngine::new());
            serve_stdio(tokio::io::stdin(), tokio::io::stdout(), engine)
                .await
                .map_err(|err| err.to_string())
        }

        Mode::Socket { path, idle_timeout } => {
            let engine = Arc::new(StatuslineEngine::new());
            serve_socket(path, idle_timeout, engine)
                .await
                .map_err(|err| err.to_string())
        }
    }
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Mode, String> {
    let mut iter = args.into_iter();
    let mut once = false;
    let mut version = false;
    let mut socket: Option<PathBuf> = None;
    let mut idle_timeout = DEFAULT_IDLE_TIMEOUT;
    let mut saw_idle_timeout = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--version" | "-V" => version = true,
            "--once" => once = true,
            "--socket" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--socket requires a path argument".to_owned())?;
                socket = Some(PathBuf::from(value));
            }
            "--idle-timeout" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--idle-timeout requires a seconds argument".to_owned())?;
                let secs: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid --idle-timeout value `{value}`"))?;
                idle_timeout = Duration::from_secs(secs);
                saw_idle_timeout = true;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }

    if version {
        return Ok(Mode::Version);
    }
    if once && socket.is_some() {
        return Err("--once and --socket cannot be used together".to_owned());
    }
    if saw_idle_timeout && socket.is_none() {
        return Err("--idle-timeout requires --socket".to_owned());
    }
    if once {
        return Ok(Mode::Once);
    }
    if let Some(path) = socket {
        return Ok(Mode::Socket { path, idle_timeout });
    }
    Ok(Mode::Stdio)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{Mode, parse_args};

    #[test]
    fn parse_args_handles_all_cli_modes_and_rejects_conflicts() {
        assert!(matches!(parse_args([]), Ok(Mode::Stdio)));
        assert!(matches!(parse_args(["--once".to_owned()]), Ok(Mode::Once)));
        assert!(matches!(
            parse_args(["--version".to_owned()]),
            Ok(Mode::Version)
        ));
        match parse_args([
            "--socket".to_owned(),
            "/tmp/test.sock".to_owned(),
            "--idle-timeout".to_owned(),
            "15".to_owned(),
        ]) {
            Ok(Mode::Socket { path, idle_timeout }) => {
                assert_eq!(path, PathBuf::from("/tmp/test.sock"));
                assert_eq!(idle_timeout, Duration::from_secs(15));
            }
            _ => panic!("expected socket mode"),
        }

        assert!(parse_args(["--once".to_owned(), "--socket".to_owned(), "x".to_owned()]).is_err());
        assert!(parse_args(["--idle-timeout".to_owned(), "10".to_owned()]).is_err());
        assert!(parse_args(["--unknown".to_owned()]).is_err());
    }
}
