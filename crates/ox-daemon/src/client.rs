//! Lightweight async NDJSON-RPC 2.0 Unix-socket client and transparent auto-start helper for
//! `ox daemon`.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use ox_jsonrpc::{
    LineReader, Notification as RpcNotification, ParsedFrame, Request as RpcRequest,
    Response as RpcResponse, RpcError, write_message,
};
use ox_sys::socket::connect_verified;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::Command;
use tokio::time::Instant;

use crate::protocol::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD,
    DAEMON_SHUTDOWN_METHOD, DAEMON_STATUS_METHOD, DaemonAttachMode, DaemonAttachParams,
    DaemonAttachResult, DaemonDetachParams, DaemonListSessionsParams, DaemonListSessionsResult,
    DaemonShutdownParams, DaemonShutdownResult, DaemonStatusResult, SESSION_CLOSE_METHOD,
    SESSION_CONTEXT_METADATA_METHOD, SESSION_FORK_METHOD, SessionCloseParams, SessionCloseResult,
    SessionContextMetadataParams, SessionContextMetadataResult, SessionForkParams,
    SessionForkResult,
};
use crate::socket::default_log_path;

const AUTOSTART_INITIAL_BACKOFF: Duration = Duration::from_millis(10);
const AUTOSTART_MAX_BACKOFF: Duration = Duration::from_millis(200);
const AUTOSTART_TIMEOUT: Duration = Duration::from_secs(10);

/// A decoded JSON-RPC 2.0 frame received from the daemon.
#[derive(Debug, Clone)]
pub enum DaemonFrame {
    /// Response to an earlier client request.
    Response(RpcResponse),
    /// Server-to-client request (such as `session/request_permission` or `elicitation/create`).
    Request(RpcRequest),
    /// Server-to-client notification (such as `session/update` or `$/cancel_request`).
    Notification(RpcNotification),
}

impl DaemonFrame {
    /// Parses a single newline-delimited JSON-RPC 2.0 line into a [`DaemonFrame`].
    pub fn parse_line(line: &str) -> Result<Self> {
        match ox_jsonrpc::parse_frame(line) {
            Ok(ParsedFrame::Response(resp)) => Ok(Self::Response(resp)),
            Ok(ParsedFrame::Request(req)) => {
                if req.id.is_some() {
                    Ok(Self::Request(req))
                } else {
                    Ok(Self::Notification(RpcNotification {
                        jsonrpc: req.jsonrpc,
                        method: req.method,
                        params: req.params,
                    }))
                }
            }
            Err(err_resp) => {
                let detail = err_resp
                    .error
                    .map_or_else(|| "invalid JSON-RPC frame".to_owned(), |err| err.message);
                bail!("malformed JSON-RPC frame from daemon: {detail}");
            }
        }
    }
}

/// Async NDJSON-RPC 2.0 client connected to a local `ox daemon` Unix domain socket.
pub struct DaemonClient {
    reader: LineReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    buffered_frames: VecDeque<DaemonFrame>,
}

impl DaemonClient {
    /// Connects to an already-running daemon at `socket_path` and verifies peer UID ownership.
    pub async fn connect(socket_path: &Path) -> std::io::Result<Self> {
        let stream = Self::connect_stream(socket_path).await?;
        Ok(Self::from_stream(stream))
    }

    /// Connects a raw [`UnixStream`] to `socket_path` and verifies peer UID ownership.
    pub async fn connect_stream(socket_path: &Path) -> std::io::Result<UnixStream> {
        connect_verified(socket_path).await
    }

    /// Wraps an already-connected [`UnixStream`] in a [`DaemonClient`].
    pub fn from_stream(stream: UnixStream) -> Self {
        let (read_half, write_half) = stream.into_split();
        Self {
            reader: LineReader::new(read_half),
            writer: write_half,
            next_id: 1,
            buffered_frames: VecDeque::new(),
        }
    }

    /// Consumes this client and returns its underlying read / write halves, next request ID, and
    /// any frames buffered during synchronous handshake calls.
    pub fn into_parts(
        self,
    ) -> (
        LineReader<OwnedReadHalf>,
        OwnedWriteHalf,
        u64,
        VecDeque<DaemonFrame>,
    ) {
        (self.reader, self.writer, self.next_id, self.buffered_frames)
    }

    /// Connects a verified [`UnixStream`] to `socket_path`, transparently auto-starting a detached
    /// daemon process if the socket is missing or refuses connections.
    pub async fn connect_or_autostart_stream(
        socket_path: &Path,
        ox_bin: Option<&Path>,
        extra_args: &[String],
    ) -> Result<UnixStream> {
        match Self::connect_stream(socket_path).await {
            Ok(stream) => return Ok(stream),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) => {}
            Err(err) => {
                let socket_display = socket_path.display();
                return Err(err).with_context(|| {
                    format!("failed to connect to ox daemon socket {socket_display}")
                });
            }
        }

        spawn_detached_daemon(socket_path, ox_bin, true, extra_args)?;
        wait_for_daemon_stream(socket_path, AUTOSTART_TIMEOUT).await
    }

    /// Connects to the daemon at `socket_path`, transparently auto-starting a detached daemon
    /// process if the socket is missing or refuses connections.
    ///
    /// Concurrent auto-start races resolve cleanly via the server's exclusive `.sock.lock` file
    /// and exponential backoff connect loop (10ms -> 200ms, 10s cap).
    pub async fn connect_or_autostart(
        socket_path: &Path,
        ox_bin: Option<&Path>,
        extra_args: &[String],
    ) -> Result<Self> {
        let stream = Self::connect_or_autostart_stream(socket_path, ox_bin, extra_args).await?;
        Ok(Self::from_stream(stream))
    }

    /// Sends a JSON-RPC request and returns its allocated request ID without waiting for the
    /// response.
    pub async fn send_request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = Value::Number(self.next_id.into());
        self.next_id = self.next_id.saturating_add(1);
        let req = RpcRequest::new(id.clone(), method, params);
        self.write_json(&req).await?;
        Ok(id)
    }

    /// Sends a JSON-RPC notification (no response expected).
    pub async fn send_notification(&mut self, method: &str, params: Value) -> Result<()> {
        let notification = RpcNotification::new(method, params);
        self.write_json(&notification).await
    }

    /// Sends a JSON-RPC success response to a server-to-client request.
    pub async fn send_response(&mut self, id: Value, result: Value) -> Result<()> {
        let resp = RpcResponse::ok(id, result);
        self.write_json(&resp).await
    }

    /// Sends a JSON-RPC error response to a server-to-client request.
    pub async fn send_error(&mut self, id: Value, error: RpcError) -> Result<()> {
        let resp = RpcResponse::err(id, error);
        self.write_json(&resp).await
    }

    /// Sends a JSON-RPC request and waits for its matching response, buffering any interleaved
    /// notifications or server requests for subsequent [`Self::next_frame`] reads.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let req_id = self.send_request(method, params).await?;
        loop {
            let Some(frame) = self.read_wire_frame().await? else {
                bail!("daemon closed connection while awaiting response to `{method}`");
            };
            match frame {
                DaemonFrame::Response(resp) if resp.id == req_id => {
                    if let Some(err) = resp.error {
                        let code = err.code;
                        let message = err.message;
                        return Err(anyhow!("daemon RPC `{method}` failed ({code}): {message}"));
                    }
                    return Ok(resp.result.unwrap_or(Value::Null));
                }
                other => {
                    self.buffered_frames.push_back(other);
                }
            }
        }
    }

    /// Calls `method` and deserializes the JSON-RPC result into `T`.
    pub async fn call_typed<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value)
            .with_context(|| format!("failed to decode response from `{method}`"))
    }

    /// Returns the next buffered or wire [`DaemonFrame`], or `None` on clean EOF.
    pub async fn next_frame(&mut self) -> Result<Option<DaemonFrame>> {
        if let Some(frame) = self.buffered_frames.pop_front() {
            return Ok(Some(frame));
        }
        self.read_wire_frame().await
    }

    /// Performs the ACP `initialize` handshake with optional `client_capabilities`.
    pub async fn initialize(&mut self, client_capabilities: Option<Value>) -> Result<Value> {
        let params = match client_capabilities {
            Some(caps) => json!({ "protocolVersion": 1, "clientCapabilities": caps }),
            None => json!({ "protocolVersion": 1 }),
        };
        self.call("initialize", params).await
    }

    /// Queries `daemon/status`.
    pub async fn status(&mut self) -> Result<DaemonStatusResult> {
        self.call_typed(DAEMON_STATUS_METHOD, json!({})).await
    }

    /// Queries `daemon/list_sessions`, optionally filtered by `cwd`.
    pub async fn list_sessions(
        &mut self,
        cwd: Option<PathBuf>,
    ) -> Result<DaemonListSessionsResult> {
        let params = serde_json::to_value(DaemonListSessionsParams { cwd })?;
        self.call_typed(DAEMON_LIST_SESSIONS_METHOD, params).await
    }

    /// Attaches to live session `session_id`.
    pub async fn attach(
        &mut self,
        session_id: impl Into<String>,
        mode: DaemonAttachMode,
        after_seq: Option<u64>,
    ) -> Result<DaemonAttachResult> {
        let params = serde_json::to_value(DaemonAttachParams {
            session_id: session_id.into(),
            mode,
            after_seq,
        })?;
        self.call_typed(DAEMON_ATTACH_METHOD, params).await
    }

    /// Detaches from live session `session_id` without closing it.
    pub async fn detach(&mut self, session_id: impl Into<String>) -> Result<()> {
        let params = serde_json::to_value(DaemonDetachParams {
            session_id: session_id.into(),
        })?;
        _ = self.call(DAEMON_DETACH_METHOD, params).await?;
        Ok(())
    }

    /// Requests daemon shutdown (`daemon/shutdown`).
    pub async fn shutdown(&mut self, force: bool) -> Result<()> {
        let params = serde_json::to_value(DaemonShutdownParams {
            force,
            only_if_idle: false,
        })?;
        _ = self.call(DAEMON_SHUTDOWN_METHOD, params).await?;
        Ok(())
    }

    /// Requests graceful daemon shutdown only if no live sessions are hosted.
    pub async fn shutdown_if_idle(&mut self) -> Result<DaemonShutdownResult> {
        let params = serde_json::to_value(DaemonShutdownParams {
            force: false,
            only_if_idle: true,
        })?;
        self.call_typed(DAEMON_SHUTDOWN_METHOD, params).await
    }

    /// Sends standard ACP `shutdown` to close only this client connection cleanly.
    pub async fn close_connection(&mut self) -> Result<()> {
        _ = self.call("shutdown", json!({})).await?;
        Ok(())
    }

    /// Queries static context metadata for `session_id` via `_session/context_metadata`.
    pub async fn session_context_metadata(
        &mut self,
        session_id: impl Into<String>,
    ) -> Result<SessionContextMetadataResult> {
        let params = serde_json::to_value(SessionContextMetadataParams {
            session_id: session_id.into(),
        })?;
        self.call_typed(SESSION_CONTEXT_METADATA_METHOD, params)
            .await
    }

    /// Forks a persisted session via `session/fork` (with optional `readOnly` enforcement).
    pub async fn session_fork(&mut self, params: SessionForkParams) -> Result<SessionForkResult> {
        let value = serde_json::to_value(params)?;
        self.call_typed(SESSION_FORK_METHOD, value).await
    }

    /// Closes live session `session_id` via `session/close`. When `if_last_client` is `true` and
    /// other clients remain attached, detaches this client while leaving the session live.
    pub async fn session_close(
        &mut self,
        session_id: impl Into<String>,
        if_last_client: bool,
    ) -> Result<SessionCloseResult> {
        let params = serde_json::to_value(SessionCloseParams {
            session_id: session_id.into(),
            if_last_client,
        })?;
        self.call_typed(SESSION_CLOSE_METHOD, params).await
    }

    async fn write_json<T: serde::Serialize>(&mut self, value: &T) -> Result<()> {
        write_message(&mut self.writer, value)
            .await
            .context("failed to write frame to daemon socket")
    }

    async fn read_wire_frame(&mut self) -> Result<Option<DaemonFrame>> {
        let Some(line) = self.reader.read_line().await? else {
            return Ok(None);
        };
        DaemonFrame::parse_line(&line).map(Some)
    }
}

/// Spawns `ox daemon start --foreground [--auto-started] --socket <socket_path>` in a detached
/// process group with stdin and stdout redirected to `/dev/null` and stderr redirected to
/// `$XDG_STATE_HOME/ox/daemon.log` (or `/dev/null` if unavailable).
///
/// Requires an active Tokio runtime so a background task can reap the child handle if it exits
/// while the caller remains alive.
pub fn spawn_detached_daemon(
    socket_path: &Path,
    ox_bin: Option<&Path>,
    auto_started: bool,
    extra_args: &[String],
) -> Result<()> {
    let handle = tokio::runtime::Handle::try_current()
        .context("spawn_detached_daemon requires an active Tokio runtime")?;
    let binary = match ox_bin {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe().context("failed to resolve current ox executable")?,
    };

    let stderr_stdio = open_daemon_log_stdio();

    let mut cmd = Command::new(&binary);
    cmd.arg("daemon")
        .arg("start")
        .arg("--foreground")
        .arg("--socket")
        .arg(socket_path);
    if auto_started {
        cmd.arg("--auto-started");
    }
    cmd.args(extra_args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio)
        .process_group(0)
        .kill_on_drop(false);

    let binary_display = binary.display();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn detached daemon `{binary_display}`"))?;
    handle.spawn(async move {
        _ = child.wait().await;
    });
    Ok(())
}

/// Polls `DaemonClient::connect_stream(socket_path)` with exponential backoff (10ms -> 200ms)
/// until connected and peer-UID verified, or `timeout` elapses.
pub async fn wait_for_daemon_stream(socket_path: &Path, timeout: Duration) -> Result<UnixStream> {
    let deadline = Instant::now() + timeout;
    let mut backoff = AUTOSTART_INITIAL_BACKOFF;

    loop {
        match DaemonClient::connect_stream(socket_path).await {
            Ok(stream) => return Ok(stream),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                let now = Instant::now();
                if now >= deadline {
                    let socket_display = socket_path.display();
                    let timeout_ms = timeout.as_millis();
                    return Err(err).with_context(|| {
                        format!(
                            "timed out waiting for ox daemon socket {socket_display} after {timeout_ms}ms"
                        )
                    });
                }
                let sleep_for = backoff.min(deadline.saturating_duration_since(now));
                tokio::time::sleep(sleep_for).await;
                backoff = (backoff * 2).min(AUTOSTART_MAX_BACKOFF);
            }
            Err(err) => {
                let socket_display = socket_path.display();
                return Err(err).with_context(|| {
                    format!("failed to connect to ox daemon socket {socket_display}")
                });
            }
        }
    }
}

/// Polls `DaemonClient::connect(socket_path)` with exponential backoff (10ms -> 200ms) until
/// connected or `timeout` elapses.
pub async fn wait_for_daemon_connect(
    socket_path: &Path,
    timeout: Duration,
) -> Result<DaemonClient> {
    let stream = wait_for_daemon_stream(socket_path, timeout).await?;
    Ok(DaemonClient::from_stream(stream))
}

fn open_daemon_log_stdio() -> Stdio {
    let Some(log_path) = default_log_path() else {
        return Stdio::null();
    };
    match ox_sys::fs::open_private_append(&log_path) {
        Ok(file) => Stdio::from(file),
        Err(_) => Stdio::null(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixStream;
    use tokio::time::Instant;

    use super::{DaemonClient, DaemonFrame, wait_for_daemon_stream};

    #[test]
    fn parse_line_distinguishes_response_request_notification_and_malformed() {
        let resp = DaemonFrame::parse_line(r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#)
            .expect("response");
        assert!(matches!(resp, DaemonFrame::Response(r) if r.id == json!(1)));

        let req = DaemonFrame::parse_line(
            r#"{"jsonrpc":"2.0","id":"ox-perm-1","method":"session/request_permission","params":{}}"#,
        )
        .expect("request");
        assert!(
            matches!(req, DaemonFrame::Request(r) if r.id == Some(json!("ox-perm-1")) && r.method == "session/request_permission")
        );

        let notification = DaemonFrame::parse_line(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1"}}"#,
        )
        .expect("notification");
        assert!(
            matches!(notification, DaemonFrame::Notification(n) if n.method == "session/update")
        );

        assert!(DaemonFrame::parse_line("not valid json").is_err());
    }

    #[tokio::test]
    async fn call_buffers_interleaved_frames_and_reports_clean_eof() {
        let (client_stream, server_stream) = UnixStream::pair().expect("unix stream pair");
        let mut client = DaemonClient::from_stream(client_stream);

        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = server_stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            _ = reader.read_line(&mut line).await.expect("read req 1");
            let frames = [
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1"}}"#,
                r#"{"jsonrpc":"2.0","id":"ox-perm-1","method":"session/request_permission","params":{}}"#,
                r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
            ]
            .join("\n")
                + "\n";
            write_half
                .write_all(frames.as_bytes())
                .await
                .expect("write interleaved frames");

            line.clear();
            _ = reader.read_line(&mut line).await.expect("read req 2");
            drop(write_half);
        });

        let result = client
            .call("daemon/status", json!({}))
            .await
            .expect("call 1");
        assert_eq!(result, json!({ "ok": true }));

        let first = client.next_frame().await.expect("frame 1").expect("some");
        assert!(matches!(first, DaemonFrame::Notification(n) if n.method == "session/update"));

        let second = client.next_frame().await.expect("frame 2").expect("some");
        assert!(
            matches!(second, DaemonFrame::Request(r) if r.method == "session/request_permission")
        );

        let err = client
            .call("daemon/status", json!({}))
            .await
            .expect_err("eof must error");
        assert!(
            err.to_string()
                .contains("daemon closed connection while awaiting response"),
            "unexpected eof error: {err}"
        );

        server.await.expect("server join");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_daemon_stream_respects_timeout_and_fast_fails_non_transient_errors() {
        let dir = TempDir::new().expect("tempdir");

        let missing = dir.path().join("missing.sock");
        let start = Instant::now();
        let timeout = Duration::from_millis(500);
        let err = wait_for_daemon_stream(&missing, timeout)
            .await
            .expect_err("missing socket must time out");
        assert!(
            err.to_string()
                .contains("timed out waiting for ox daemon socket"),
            "unexpected timeout error: {err}"
        );
        assert_eq!(start.elapsed(), timeout);

        let regular_file = dir.path().join("not-a-dir");
        std::fs::write(&regular_file, b"plain").expect("write regular file");
        let invalid_socket = regular_file.join("daemon.sock");
        let fast_start = Instant::now();
        let err = wait_for_daemon_stream(&invalid_socket, Duration::from_secs(10))
            .await
            .expect_err("non-directory socket path must fail immediately");
        assert!(
            err.to_string()
                .contains("failed to connect to ox daemon socket"),
            "unexpected fast-fail error: {err}"
        );
        let elapsed = fast_start.elapsed();
        assert!(
            elapsed < Duration::from_millis(10),
            "non-transient error must not sleep for backoff, elapsed={elapsed:?}"
        );
    }
}
