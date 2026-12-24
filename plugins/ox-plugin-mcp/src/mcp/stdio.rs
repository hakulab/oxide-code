//! Stdio MCP transport startup, environment resolution, and bounded stderr draining.

use std::collections::{BTreeMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ox_sys::sync::lock_unpoisoned;
use rmcp::ServiceExt as _;
use rmcp::transport::TokioChildProcess;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::http::read_secret_file;
use super::{McpClient, McpError, OxMcpClientHandler, with_timeout};
use crate::config::StdioServerConfig;

pub(super) const PROXY_ENV_VARS: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

pub(super) const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
pub(super) const MAX_STDERR_TAIL_LINES: usize = 10;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

pub(super) type StderrTail = Arc<StdMutex<VecDeque<String>>>;

pub(super) struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    async fn drain_or_abort(mut self, timeout: Duration) {
        _ = tokio::time::timeout(timeout, &mut self.0).await;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl McpClient {
    pub(super) async fn connect_stdio(
        server_name: &str,
        config: &StdioServerConfig,
        startup_timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let command_line = config.argv();
        let Some((program, args)) = command_line.split_first() else {
            return Err(McpError::Spawn {
                program: String::new(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "MCP stdio server command must not be empty",
                ),
            });
        };

        let resolved_env = resolve_stdio_env(config).await?;
        let command = build_stdio_command(program, args, config, resolved_env);

        let (transport, child_stderr) = TokioChildProcess::builder(command)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| McpError::Spawn {
                program: program.clone(),
                source,
            })?;

        let stderr_tail = Arc::new(StdMutex::new(VecDeque::with_capacity(
            MAX_STDERR_TAIL_LINES,
        )));
        let mut stderr_task = child_stderr.map(|stderr| {
            AbortOnDrop(tokio::spawn(drain_child_stderr(
                stderr,
                server_name.to_owned(),
                Arc::clone(&stderr_tail),
            )))
        });

        let startup_timeout = startup_timeout.unwrap_or_else(|| config.startup_timeout());
        let serve_result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(McpError::Cancelled);
            }
            result = with_timeout(
                startup_timeout,
                "initialize",
                OxMcpClientHandler.serve(transport),
            ) => result,
        };

        let service = match serve_result {
            Ok(Ok(service)) => service,
            Ok(Err(err)) => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(McpError::Initialize {
                    source: Box::new(err),
                    stderr_tail: snapshot_stderr_tail(&stderr_tail),
                    hint: None,
                });
            }
            Err(McpError::Timeout {
                method, timeout_ms, ..
            }) => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(McpError::Timeout {
                    method,
                    timeout_ms,
                    stderr_tail: snapshot_stderr_tail(&stderr_tail),
                });
            }
            Err(err) => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(err);
            }
        };

        Ok(Self {
            service,
            server_name: server_name.to_owned(),
            timeout: config.timeout(),
            max_list_pages: config.max_list_pages(),
            is_http: false,
            has_extra_ca_certs: false,
            stderr_tail: Some(stderr_tail),
            _stderr_task: stderr_task,
        })
    }
}

pub(super) async fn resolve_stdio_env(
    config: &StdioServerConfig,
) -> Result<BTreeMap<String, String>, McpError> {
    let mut env = config.env.clone();
    for (key, path) in &config.env_files {
        if env.contains_key(key) {
            continue;
        }
        let value = read_secret_file(key, path).await?;
        env.insert(key.clone(), value);
    }
    Ok(env)
}

pub(super) fn build_stdio_command(
    program: &str,
    args: &[String],
    config: &StdioServerConfig,
    resolved_env: BTreeMap<String, String>,
) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    if config.clear_proxy {
        for var in PROXY_ENV_VARS {
            command.env_remove(var);
        }
    }
    command.envs(resolved_env);
    command
}

pub(super) async fn drain_child_stderr<R>(stderr: R, server_name: String, tail: StderrTail)
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut reader)
            .take(MAX_STDERR_LINE_BYTES as u64)
            .read_until(b'\n', &mut buf)
            .await
        {
            Ok(0) => break,

            Ok(_) => {
                let hit_limit = buf.len() == MAX_STDERR_LINE_BYTES && !buf.ends_with(b"\n");
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf);
                if !line.trim().is_empty() {
                    {
                        let mut guard = lock_unpoisoned(&tail);
                        if guard.len() >= MAX_STDERR_TAIL_LINES {
                            _ = guard.pop_front();
                        }
                        guard.push_back(line.clone().into_owned());
                    }
                    tracing::debug!(server = %server_name, stderr = %line, "MCP server stderr");
                }
                if hit_limit && discard_until_newline(&mut reader).await.is_err() {
                    break;
                }
            }

            Err(err) => {
                tracing::debug!(
                    server = %server_name,
                    error = %err,
                    "failed reading MCP server stderr"
                );
                break;
            }
        }
    }
}

async fn discard_until_newline<R>(reader: &mut BufReader<R>) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
{
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = chunk.len();
        reader.consume(len);
    }
}

async fn drain_stderr_task(stderr_task: &mut Option<AbortOnDrop>) {
    if let Some(task) = stderr_task.take() {
        task.drain_or_abort(STDERR_DRAIN_TIMEOUT).await;
    }
}

pub(super) fn snapshot_stderr_tail(tail: &StdMutex<VecDeque<String>>) -> Option<String> {
    let guard = lock_unpoisoned(tail);
    if guard.is_empty() {
        return None;
    }
    Some(guard.iter().cloned().collect::<Vec<_>>().join("\n"))
}

pub(crate) fn format_stderr_suffix(tail: Option<&str>) -> String {
    match tail {
        Some(lines) if !lines.is_empty() => format!(" (stderr: {lines})"),
        _ => String::new(),
    }
}
