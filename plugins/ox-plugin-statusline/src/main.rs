//! Standalone `ox-plugin-statusline` binary for `oxide-code`.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use indoc::indoc;
use ox_plugin_statusline::protocol::StatusLineInput;
use ox_plugin_statusline::render::StatuslineEngine;
use ox_plugin_statusline::server::{DEFAULT_IDLE_TIMEOUT, serve_socket, serve_stdio};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

const USAGE: &str = indoc! {"
    Usage: ox-plugin-statusline [OPTIONS]

    Options:
          --once                    Render one StatusLineInput JSON object from stdin and exit
          --socket <PATH>           Serve JSON-RPC requests over a Unix domain socket
          --idle-timeout <SECONDS>  Exit socket server after inactivity (requires --socket)
      -h, --help                    Print help
      -V, --version                 Print version
"};

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Help,
    Version,
    Once,
    Socket {
        path: PathBuf,
        idle_timeout: Duration,
    },
    Stdio,
}

#[tokio::main]
async fn main() -> ExitCode {
    execute(
        std::env::args().skip(1),
        tokio::io::stdin(),
        tokio::io::stdout(),
        &mut io::stderr(),
    )
    .await
}

async fn execute<R, W, E>(
    args: impl IntoIterator<Item = String>,
    stdin: R,
    stdout: W,
    stderr: &mut E,
) -> ExitCode
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    E: Write,
{
    let mode = match parse_args(args) {
        Ok(mode) => mode,
        Err(msg) => {
            _ = writeln!(stderr, "ox-plugin-statusline: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = run(mode, stdin, stdout).await {
        _ = writeln!(stderr, "ox-plugin-statusline: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

async fn run<R, W>(mode: Mode, mut stdin: R, mut stdout: W) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match mode {
        Mode::Help => write_stdout(&mut stdout, USAGE.as_bytes()).await,

        Mode::Version => {
            let line = format!("ox-plugin-statusline {}\n", env!("CARGO_PKG_VERSION"));
            write_stdout(&mut stdout, line.as_bytes()).await
        }

        Mode::Once => {
            let mut raw = String::new();
            stdin
                .read_to_string(&mut raw)
                .await
                .map_err(|err| format!("failed to read stdin: {err}"))?;
            let input: StatusLineInput = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid StatusLineInput JSON: {err}"))?;
            let output = StatuslineEngine::new().render(&input).await?;
            let mut payload = output.lines.join("\n");
            payload.push('\n');
            write_stdout(&mut stdout, payload.as_bytes()).await
        }

        Mode::Socket { path, idle_timeout } => {
            let engine = Arc::new(StatuslineEngine::new());
            serve_socket(path, idle_timeout, engine)
                .await
                .map_err(|err| err.to_string())
        }

        Mode::Stdio => {
            let engine = Arc::new(StatuslineEngine::new());
            serve_stdio(stdin, stdout, engine)
                .await
                .map_err(|err| err.to_string())
        }
    }
}

async fn write_stdout<W: AsyncWrite + Unpin>(stdout: &mut W, bytes: &[u8]) -> Result<(), String> {
    stdout
        .write_all(bytes)
        .await
        .map_err(|err| format!("failed to write stdout: {err}"))?;
    stdout
        .flush()
        .await
        .map_err(|err| format!("failed to write stdout: {err}"))
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Mode, String> {
    let mut iter = args.into_iter();
    let mut help = false;
    let mut version = false;
    let mut once = false;
    let mut socket: Option<PathBuf> = None;
    let mut idle_timeout = DEFAULT_IDLE_TIMEOUT;
    let mut saw_idle_timeout = false;

    while let Some(arg) = iter.next() {
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };

        match flag {
            "--help" | "-h" if inline_value.is_none() => help = true,
            "--version" | "-V" if inline_value.is_none() => version = true,
            "--once" if inline_value.is_none() => once = true,
            "--socket" => {
                let value = match inline_value {
                    Some(v) => v.to_owned(),
                    None => iter
                        .next()
                        .ok_or_else(|| "--socket requires a path argument".to_owned())?,
                };
                if value.is_empty() {
                    return Err("--socket requires a path argument".to_owned());
                }
                socket = Some(PathBuf::from(value));
            }
            "--idle-timeout" => {
                let value = match inline_value {
                    Some(v) => v.to_owned(),
                    None => iter
                        .next()
                        .ok_or_else(|| "--idle-timeout requires a seconds argument".to_owned())?,
                };
                if value.is_empty() {
                    return Err("--idle-timeout requires a seconds argument".to_owned());
                }
                let secs: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid --idle-timeout value `{value}`"))?;
                idle_timeout = Duration::from_secs(secs);
                saw_idle_timeout = true;
            }
            _ => return Err(format!("unknown argument `{arg}`")),
        }
    }

    if help {
        return Ok(Mode::Help);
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
    use std::io;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::process::ExitCode;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use ox_plugin_statusline::server::DEFAULT_IDLE_TIMEOUT;
    use serde_json::json;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    use super::{Mode, execute, parse_args};

    struct FailingIo;

    impl AsyncRead for FailingIo {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("simulated read failure")))
        }
    }

    impl AsyncWrite for FailingIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::other("simulated write failure")))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("simulated flush failure")))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn execute_help_prints_usage_and_succeeds() {
        for flag in ["--help", "-h"] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            let code = execute(
                [flag.to_owned()],
                tokio::io::empty(),
                &mut stdout,
                &mut stderr,
            )
            .await;

            assert_eq!(code, ExitCode::SUCCESS, "flag {flag}");
            let output = String::from_utf8(stdout).expect("utf-8 stdout");
            assert!(
                output.contains("Usage: ox-plugin-statusline"),
                "flag {flag}"
            );
            assert!(output.contains("--once"), "flag {flag}");
            assert!(output.contains("--socket"), "flag {flag}");
            assert_eq!(String::from_utf8_lossy(&stderr), "", "flag {flag}");
        }
    }

    #[tokio::test]
    async fn execute_version_prints_package_version_and_succeeds() {
        for flag in ["--version", "-V"] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            let code = execute(
                [flag.to_owned()],
                tokio::io::empty(),
                &mut stdout,
                &mut stderr,
            )
            .await;

            assert_eq!(code, ExitCode::SUCCESS, "flag {flag}");
            assert_eq!(
                String::from_utf8(stdout).expect("utf-8 stdout"),
                format!("ox-plugin-statusline {}\n", env!("CARGO_PKG_VERSION")),
                "flag {flag}"
            );
            assert_eq!(String::from_utf8_lossy(&stderr), "", "flag {flag}");
        }
    }

    #[tokio::test]
    async fn execute_once_renders_valid_input() {
        let payload = json!({
            "model": { "id": "test-model", "display_name": "Test Model" },
            "context": { "used_tokens": 5_000, "window_size": 100_000 },
            "width": 40,
            "glyphs": { "ascii": true }
        })
        .to_string();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute(
            ["--once".to_owned()],
            payload.as_bytes(),
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert_eq!(code, ExitCode::SUCCESS);
        let rendered = String::from_utf8(stdout).expect("utf-8 stdout");
        assert!(rendered.ends_with('\n'));
        assert!(rendered.contains("Test Model"));
        assert_eq!(String::from_utf8_lossy(&stderr), "");
    }

    #[tokio::test]
    async fn execute_once_reports_invalid_json_and_io_errors() {
        let valid_payload = json!({
            "model": { "id": "test-model", "display_name": "Test Model" },
            "context": { "used_tokens": 5_000, "window_size": 100_000 },
            "width": 40,
            "glyphs": { "ascii": true }
        })
        .to_string();

        let mut bad_json_out = Vec::new();
        let mut bad_json_err = Vec::new();
        let bad_json_code = execute(
            ["--once".to_owned()],
            b"{not-json".as_slice(),
            &mut bad_json_out,
            &mut bad_json_err,
        )
        .await;
        assert_eq!(bad_json_code, ExitCode::FAILURE);
        assert_eq!(String::from_utf8_lossy(&bad_json_out), "");
        assert!(
            String::from_utf8(bad_json_err)
                .expect("utf-8 stderr")
                .contains("invalid StatusLineInput JSON")
        );

        let mut read_err = Vec::new();
        let read_code = execute(
            ["--once".to_owned()],
            FailingIo,
            &mut Vec::new(),
            &mut read_err,
        )
        .await;
        assert_eq!(read_code, ExitCode::FAILURE);
        assert!(
            String::from_utf8(read_err)
                .expect("utf-8 stderr")
                .contains("failed to read stdin")
        );

        let mut write_err = Vec::new();
        let write_code = execute(
            ["--once".to_owned()],
            valid_payload.as_bytes(),
            FailingIo,
            &mut write_err,
        )
        .await;
        assert_eq!(write_code, ExitCode::FAILURE);
        assert!(
            String::from_utf8(write_err)
                .expect("utf-8 stderr")
                .contains("failed to write stdout")
        );
    }

    #[tokio::test]
    async fn execute_socket_exits_after_idle_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("statusline.sock");
        let mut stderr = Vec::new();

        let code = execute(
            [
                "--socket".to_owned(),
                sock_path.to_string_lossy().into_owned(),
                "--idle-timeout".to_owned(),
                "0".to_owned(),
            ],
            tokio::io::empty(),
            &mut Vec::new(),
            &mut stderr,
        )
        .await;

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8_lossy(&stderr), "");
    }

    #[tokio::test]
    async fn execute_stdio_serves_shutdown_request() {
        let request = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"shutdown\"}\n";
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute([], request.as_slice(), &mut stdout, &mut stderr).await;

        assert_eq!(code, ExitCode::SUCCESS);
        let response = String::from_utf8(stdout).expect("utf-8 stdout");
        assert!(response.contains("\"id\":1"));
        assert_eq!(String::from_utf8_lossy(&stderr), "");
    }

    #[tokio::test]
    async fn execute_reports_argument_parse_errors_to_stderr() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute(
            ["--unknown".to_owned()],
            tokio::io::empty(),
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(String::from_utf8_lossy(&stdout), "");
        assert!(
            String::from_utf8(stderr)
                .expect("utf-8 stderr")
                .contains("unknown argument `--unknown`")
        );
    }

    #[test]
    fn parse_args_handles_all_cli_modes_and_rejects_invalid_inputs() {
        let valid_cases: &[(&[&str], Mode)] = &[
            (&["--help"], Mode::Help),
            (&["-h"], Mode::Help),
            (&["--version"], Mode::Version),
            (&["-V"], Mode::Version),
            (&["--once"], Mode::Once),
            (
                &["--socket", "/tmp/test.sock"],
                Mode::Socket {
                    path: PathBuf::from("/tmp/test.sock"),
                    idle_timeout: DEFAULT_IDLE_TIMEOUT,
                },
            ),
            (
                &["--socket", "/tmp/test.sock", "--idle-timeout", "15"],
                Mode::Socket {
                    path: PathBuf::from("/tmp/test.sock"),
                    idle_timeout: Duration::from_secs(15),
                },
            ),
            (
                &["--socket=/tmp/test.sock"],
                Mode::Socket {
                    path: PathBuf::from("/tmp/test.sock"),
                    idle_timeout: DEFAULT_IDLE_TIMEOUT,
                },
            ),
            (
                &["--socket=/tmp/test.sock", "--idle-timeout=15"],
                Mode::Socket {
                    path: PathBuf::from("/tmp/test.sock"),
                    idle_timeout: Duration::from_secs(15),
                },
            ),
            (&[], Mode::Stdio),
        ];

        for (args, expected) in valid_cases {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert_eq!(parse_args(owned).as_ref(), Ok(expected), "args {args:?}");
        }

        let invalid_cases: &[(&[&str], &str)] = &[
            (&["--socket"], "--socket requires a path argument"),
            (&["--socket", ""], "--socket requires a path argument"),
            (&["--socket="], "--socket requires a path argument"),
            (
                &["--socket", "/tmp/test.sock", "--idle-timeout"],
                "--idle-timeout requires a seconds argument",
            ),
            (
                &["--socket=/tmp/test.sock", "--idle-timeout="],
                "--idle-timeout requires a seconds argument",
            ),
            (
                &["--socket", "/tmp/test.sock", "--idle-timeout", "abc"],
                "invalid --idle-timeout value `abc`",
            ),
            (
                &["--socket=/tmp/test.sock", "--idle-timeout=abc"],
                "invalid --idle-timeout value `abc`",
            ),
            (
                &["--once", "--socket", "x"],
                "--once and --socket cannot be used together",
            ),
            (
                &["--idle-timeout", "10"],
                "--idle-timeout requires --socket",
            ),
            (&["--unknown"], "unknown argument `--unknown`"),
        ];

        for (args, expected_err) in invalid_cases {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert_eq!(
                parse_args(owned),
                Err((*expected_err).to_owned()),
                "args {args:?}"
            );
        }
    }
}
