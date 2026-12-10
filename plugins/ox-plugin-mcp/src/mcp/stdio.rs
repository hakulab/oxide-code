//! Stdio NDJSON JSON-RPC 2.0 MCP client transport.

use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use super::McpError;
use super::wire::extract_rpc_result;
use crate::config::StdioServerConfig;

/// Stdio NDJSON JSON-RPC 2.0 MCP client.
pub struct StdioMcpClient {
    io: Mutex<StdioIo>,
    next_id: AtomicU64,
    timeout: Duration,
}

struct StdioIo {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    poisoned: bool,
}

impl StdioMcpClient {
    pub(super) fn spawn(config: &StdioServerConfig) -> Result<Self, McpError> {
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
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|source| McpError::Spawn {
            program: program.clone(),
            source,
        })?;

        let stdin = child.stdin.take().ok_or(McpError::Closed)?;
        let stdout = child.stdout.take().ok_or(McpError::Closed)?;

        Ok(Self {
            io: Mutex::new(StdioIo {
                child,
                stdin,
                stdout: BufReader::new(stdout),
                poisoned: false,
            }),
            next_id: AtomicU64::new(1),
            timeout: config.timeout(),
        })
    }

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = ox_jsonrpc::Request::new(id, method, params);

        let fut = async {
            let mut io = self.io.lock().await;
            if io.poisoned {
                return Err(McpError::Closed);
            }
            ox_jsonrpc::write_message(&mut io.stdin, &payload)
                .await
                .map_err(map_stdin_write_err)?;

            loop {
                let Some(line) = ox_jsonrpc::read_line(&mut io.stdout).await? else {
                    return Err(McpError::Closed);
                };
                let msg: Value = serde_json::from_str(&line)?;
                // Skip server-initiated notifications while waiting for our response id.
                if msg.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                return extract_rpc_result(msg);
            }
        };

        if let Ok(result) = tokio::time::timeout(self.timeout, fut).await {
            result
        } else {
            self.io.lock().await.poisoned = true;
            Err(McpError::Timeout {
                method: method.to_owned(),
                timeout_ms: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            })
        }
    }

    pub(super) async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = ox_jsonrpc::Notification::new(method, params);
        let mut io = self.io.lock().await;
        if io.poisoned {
            return Err(McpError::Closed);
        }
        ox_jsonrpc::write_message(&mut io.stdin, &payload)
            .await
            .map_err(map_stdin_write_err)?;
        Ok(())
    }

    pub(super) async fn shutdown(self) {
        let mut io = self.io.into_inner();
        drop(io.stdin);
        _ = tokio::time::timeout(Duration::from_secs(2), io.child.wait()).await;
        _ = io.child.kill().await;
    }
}

fn map_stdin_write_err(err: std::io::Error) -> McpError {
    match err.kind() {
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof => McpError::Closed,
        _ => McpError::Io(err),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::CommandSpec;

    #[test]
    fn stdio_spawn_rejects_empty_command_without_panicking() {
        let config = StdioServerConfig {
            command: CommandSpec::List(Vec::new()),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: None,
            defer_tools: None,
        };
        let err = StdioMcpClient::spawn(&config)
            .err()
            .expect("empty argv error");
        assert!(matches!(err, McpError::Spawn { .. }));
    }

    #[test]
    fn map_stdin_write_err_maps_closed_pipe_errors() {
        let cases = [
            ("broken_pipe", std::io::ErrorKind::BrokenPipe, true),
            ("unexpected_eof", std::io::ErrorKind::UnexpectedEof, true),
            (
                "permission_denied",
                std::io::ErrorKind::PermissionDenied,
                false,
            ),
        ];

        for (name, kind, expect_closed) in cases {
            let mapped = map_stdin_write_err(std::io::Error::new(kind, name));
            assert_eq!(
                matches!(mapped, McpError::Closed),
                expect_closed,
                "case `{name}` mapped to `{mapped:?}`"
            );
            assert_eq!(
                matches!(mapped, McpError::Io(_)),
                !expect_closed,
                "case `{name}` mapped to `{mapped:?}`"
            );
        }
    }
}
