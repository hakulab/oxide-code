//! Standalone `ox-plugin-statusline` binary for `oxide-code`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use ox_plugin_statusline::protocol::StatusLineInput;
use ox_plugin_statusline::render::StatuslineEngine;
use ox_plugin_statusline::server::{DEFAULT_IDLE_TIMEOUT, serve_socket, serve_stdio};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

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
    /// Exit socket server after inactivity in seconds with zero connected clients (requires
    /// `--socket`).
    #[arg(long, value_name = "SECONDS", requires = "socket")]
    idle_timeout: Option<u64>,
}

fn parse_non_empty_path(raw: OsString) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    Ok(PathBuf::from(raw))
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Once,
    Socket {
        path: PathBuf,
        idle_timeout: Duration,
    },
    Stdio,
}

impl From<Cli> for Mode {
    fn from(cli: Cli) -> Self {
        if cli.once {
            Self::Once
        } else if let Some(path) = cli.socket {
            Self::Socket {
                path,
                idle_timeout: cli
                    .idle_timeout
                    .map_or(DEFAULT_IDLE_TIMEOUT, Duration::from_secs),
            }
        } else {
            Self::Stdio
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    execute(
        std::env::args_os().skip(1),
        tokio::io::stdin(),
        tokio::io::stdout(),
        &mut io::stderr(),
    )
    .await
}

async fn execute<R, W, E, I, T>(args: I, stdin: R, mut stdout: W, stderr: &mut E) -> ExitCode
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    E: Write,
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mode = match parse_args(args) {
        Ok(mode) => mode,
        Err(err) if err.exit_code() == 0 => {
            if let Err(io_err) = write_stdout(&mut stdout, err.to_string().as_bytes()).await {
                _ = writeln!(stderr, "ox-plugin-statusline: {io_err}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            _ = write!(stderr, "{err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = run(mode, stdin, stdout).await {
        _ = writeln!(stderr, "ox-plugin-statusline: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn parse_args<I, T>(args: I) -> Result<Mode, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    Cli::try_parse_from(
        std::iter::once(OsString::from("ox-plugin-statusline"))
            .chain(args.into_iter().map(Into::into)),
    )
    .map(Mode::from)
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

async fn run<R, W>(mode: Mode, mut stdin: R, mut stdout: W) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match mode {
        Mode::Once => {
            let mut raw = String::new();
            stdin
                .read_to_string(&mut raw)
                .await
                .map_err(|err| format!("failed to read stdin: {err}"))?;
            let input: StatusLineInput = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid StatusLineInput JSON: {err}"))?;
            let output = StatuslineEngine::for_once().render(&input).await?;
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
    async fn execute_once_renders_single_row_for_git_repo_subdirectory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("demo-repo");
        let subdir = repo.join("sub");
        std::fs::create_dir_all(&subdir).expect("create repo subdir");

        for args in [
            ["init", "-b", "main"].as_slice(),
            ["config", "user.email", "test@example.com"].as_slice(),
            ["config", "user.name", "Test User"].as_slice(),
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .args(args)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        }
        std::fs::write(repo.join("README.md"), "hello\n").expect("write README");
        for args in [
            ["add", "README.md"].as_slice(),
            ["commit", "-m", "initial"].as_slice(),
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .args(args)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        }

        let payload = json!({
            "cwd": subdir.to_string_lossy(),
            "model": { "id": "test-model", "display_name": "Test Model" },
            "context": { "used_tokens": 5_000, "window_size": 100_000 },
            "width": 80,
            "glyphs": { "ascii": true },
            "config": { "dir": { "style": "relative_to_git" } }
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
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 1, "rendered={rendered:?}");
        assert!(lines[0].contains("demo-repo/sub"), "row0={:?}", lines[0]);
        assert!(lines[0].contains("main"), "row0={:?}", lines[0]);
        assert!(lines[0].contains("Test Model"), "row0={:?}", lines[0]);
        assert_eq!(String::from_utf8_lossy(&stderr), "");
    }

    #[tokio::test]
    async fn execute_reports_invalid_json_io_and_argument_errors() {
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

        let mut arg_out = Vec::new();
        let mut arg_err = Vec::new();
        let arg_code = execute(
            ["--unknown".to_owned()],
            tokio::io::empty(),
            &mut arg_out,
            &mut arg_err,
        )
        .await;
        assert_eq!(arg_code, ExitCode::FAILURE);
        assert_eq!(String::from_utf8_lossy(&arg_out), "");
        assert!(
            String::from_utf8(arg_err)
                .expect("utf-8 stderr")
                .contains("--unknown")
        );

        let mut version_out = Vec::new();
        let mut version_err = Vec::new();
        let version_code = execute(
            ["--version".to_owned()],
            tokio::io::empty(),
            &mut version_out,
            &mut version_err,
        )
        .await;
        assert_eq!(version_code, ExitCode::SUCCESS);
        assert!(
            String::from_utf8(version_out)
                .expect("utf-8 stdout")
                .starts_with("ox-plugin-statusline ")
        );
        assert_eq!(String::from_utf8_lossy(&version_err), "");

        let mut help_out = Vec::new();
        let mut help_err = Vec::new();
        let help_code = execute(
            ["--help".to_owned()],
            tokio::io::empty(),
            &mut help_out,
            &mut help_err,
        )
        .await;
        assert_eq!(help_code, ExitCode::SUCCESS);
        assert!(
            String::from_utf8(help_out)
                .expect("utf-8 stdout")
                .contains("Usage: ox-plugin-statusline")
        );
        assert_eq!(String::from_utf8_lossy(&help_err), "");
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

        let code = execute(
            std::iter::empty::<&str>(),
            request.as_slice(),
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert_eq!(code, ExitCode::SUCCESS);
        let response = String::from_utf8(stdout).expect("utf-8 stdout");
        assert!(response.contains("\"id\":1"));
        assert_eq!(String::from_utf8_lossy(&stderr), "");
    }

    #[test]
    fn parse_args_handles_all_cli_modes_and_rejects_invalid_inputs() {
        let valid_cases: &[(&[&str], Mode)] = &[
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
            (
                &["--socket", "-cache/ox.sock"],
                Mode::Socket {
                    path: PathBuf::from("-cache/ox.sock"),
                    idle_timeout: DEFAULT_IDLE_TIMEOUT,
                },
            ),
            (&[], Mode::Stdio),
        ];

        for (args, expected) in valid_cases {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert_eq!(
                parse_args(owned).expect("valid args"),
                *expected,
                "args {args:?}"
            );
        }

        let display_cases: &[(&[&str], clap::error::ErrorKind)] = &[
            (&["--help"], clap::error::ErrorKind::DisplayHelp),
            (&["-h"], clap::error::ErrorKind::DisplayHelp),
            (&["--version"], clap::error::ErrorKind::DisplayVersion),
            (&["-V"], clap::error::ErrorKind::DisplayVersion),
        ];
        for (args, expected_kind) in display_cases {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let err = parse_args(owned).expect_err("help/version exits via clap::Error");
            assert_eq!(err.kind(), *expected_kind, "args {args:?}");
        }

        let invalid_cases: &[&[&str]] = &[
            &["--socket"],
            &["--socket", ""],
            &["--socket="],
            &["--socket", "/tmp/test.sock", "--idle-timeout"],
            &["--socket=/tmp/test.sock", "--idle-timeout="],
            &["--socket", "/tmp/test.sock", "--idle-timeout", "abc"],
            &["--socket=/tmp/test.sock", "--idle-timeout=abc"],
            &["--once", "--socket", "x"],
            &["--idle-timeout", "10"],
            &["--unknown"],
        ];

        for args in invalid_cases {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let err = parse_args(owned).expect_err("invalid args should fail");
            assert_ne!(err.exit_code(), 0, "args {args:?} should fail");
        }
    }
}
