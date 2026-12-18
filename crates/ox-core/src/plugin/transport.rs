//! Low-level NDJSON JSON-RPC 2.0 transport for plugin subprocesses and async streams.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ox_jsonrpc::{CANCEL_REQUEST_METHOD, CancelRequestParams, RpcError};
use ox_sys::process::{ProcessGroupChild, TERM_GRACE_PERIOD};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use tokio::process::Command;
use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{HostCallback, PluginConfig, PluginError};
use crate::cancelled_or_pending;

const MAX_CANCELLED_IDS: usize = 1024;
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const OX_VERSION_ENV: &str = "OX_VERSION";

type WriterTx = Arc<StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>;

pub(super) struct RpcCall<'a> {
    pub(super) id: u64,
    pub(super) method: &'a str,
    pub(super) params: Value,
    pub(super) timeout: Option<Duration>,
    pub(super) cancel: Option<&'a CancellationToken>,
}

struct PendingState {
    closed: bool,
    requests: HashMap<u64, oneshot::Sender<Result<Value, PluginError>>>,
    cancelled_ids: VecDeque<u64>,
}

impl PendingState {
    fn new() -> Self {
        Self {
            closed: false,
            requests: HashMap::new(),
            cancelled_ids: VecDeque::new(),
        }
    }

    fn record_cancelled(&mut self, id: u64) {
        if self.cancelled_ids.len() >= MAX_CANCELLED_IDS {
            _ = self.cancelled_ids.pop_front();
        }
        self.cancelled_ids.push_back(id);
    }

    fn take_cancelled(&mut self, id: u64) -> bool {
        if let Some(pos) = self.cancelled_ids.iter().position(|&cid| cid == id) {
            _ = self.cancelled_ids.remove(pos);
            true
        } else {
            false
        }
    }
}

pub(super) struct PluginTransport {
    child: TokioMutex<Option<ProcessGroupChild>>,
    writer_tx: WriterTx,
    pending: Arc<StdMutex<PendingState>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl Drop for PluginTransport {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
        *crate::lock_unpoisoned(&self.writer_tx) = None;
    }
}

impl PluginTransport {
    pub(super) fn spawn(
        config: &PluginConfig,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError> {
        let (program, args) = config
            .command
            .split_first()
            .ok_or(PluginError::EmptyCommand)?;

        let mut command = Command::new(program);
        command
            .args(args)
            .env(OX_VERSION_ENV, env!("CARGO_PKG_VERSION"))
            .envs(&config.env);

        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child =
            ProcessGroupChild::spawn(&mut command).map_err(|source| PluginError::Spawn {
                program: program.clone(),
                source,
            })?;

        let stdin = child
            .take_stdin()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdin".into()))?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdout".into()))?;
        let stderr = child
            .take_stderr()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stderr".into()))?;

        let plugin_name = config.name.clone();
        _ = tokio::spawn(forward_stderr_lines(stderr, plugin_name));

        Ok(Self::from_parts(Some(child), stdout, stdin, callback))
    }

    pub(super) fn from_io<R, W>(reader: R, writer: W, callback: Arc<dyn HostCallback>) -> Self
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        Self::from_parts(None, reader, writer, callback)
    }

    fn from_parts<R, W>(
        child: Option<ProcessGroupChild>,
        reader: R,
        writer: W,
        callback: Arc<dyn HostCallback>,
    ) -> Self
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let writer_tx = Arc::new(StdMutex::new(Some(tx)));
        let pending = Arc::new(StdMutex::new(PendingState::new()));

        let writer_task = tokio::spawn(run_writer(Box::pin(writer), rx, Arc::clone(&pending)));
        let reader_task = tokio::spawn(run_reader(
            Box::pin(reader),
            callback,
            Arc::clone(&writer_tx),
            Arc::clone(&pending),
        ));

        Self {
            child: TokioMutex::new(child),
            writer_tx,
            pending,
            reader_task,
            writer_task,
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        crate::lock_unpoisoned(&self.pending).closed
    }

    pub(super) async fn send_request(&self, call: RpcCall<'_>) -> Result<Value, PluginError> {
        if call.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(PluginError::Cancelled);
        }

        let request = ox_jsonrpc::Request::new(call.id, call.method, call.params);
        let bytes = frame_message(&request)?;

        let (tx, rx) = oneshot::channel();
        {
            let mut state = crate::lock_unpoisoned(&self.pending);
            if state.closed {
                return Err(PluginError::Closed);
            }
            _ = state.requests.insert(call.id, tx);
        }

        let mut guard = PendingGuard::new(call.id, &self.pending, &self.writer_tx);
        if !enqueue_bytes(&self.writer_tx, bytes) {
            guard.disarm();
            _ = crate::lock_unpoisoned(&self.pending)
                .requests
                .remove(&call.id);
            return Err(PluginError::Closed);
        }

        tokio::select! {
            biased;
            () = cancelled_or_pending(call.cancel) => {
                guard.cancel_now();
                Err(PluginError::Cancelled)
            }
            res = rx => {
                guard.disarm();
                match res {
                    Ok(outcome) => outcome,
                    Err(_) => Err(PluginError::Closed),
                }
            }
            timeout_ms = sleep_or_pending(call.timeout) => {
                guard.cancel_now();
                Err(PluginError::Timeout(timeout_ms))
            }
        }
    }

    pub(super) fn send_notification(&self, method: &str, params: Value) -> Result<(), PluginError> {
        let notification = ox_jsonrpc::Notification::new(method, params);
        let bytes = frame_message(&notification)?;
        if enqueue_bytes(&self.writer_tx, bytes) {
            Ok(())
        } else {
            Err(PluginError::Closed)
        }
    }

    pub(super) async fn shutdown_child(&self) {
        fail_all_pending(&self.pending, PluginError::Closed);
        *crate::lock_unpoisoned(&self.writer_tx) = None;
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take()
            && tokio::time::timeout(TERM_GRACE_PERIOD, child.wait())
                .await
                .is_err()
        {
            child.terminate().await;
        }
    }
}

struct PendingGuard<'a> {
    id: u64,
    pending: &'a StdMutex<PendingState>,
    writer_tx: &'a StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    armed: bool,
}

impl<'a> PendingGuard<'a> {
    fn new(
        id: u64,
        pending: &'a StdMutex<PendingState>,
        writer_tx: &'a StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    ) -> Self {
        Self {
            id,
            pending,
            writer_tx,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn cancel_now(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let removed = {
            let mut state = crate::lock_unpoisoned(self.pending);
            let removed = state.requests.remove(&self.id).is_some();
            if removed {
                state.record_cancelled(self.id);
            }
            removed
        };
        if removed {
            send_cancel_notification(self.writer_tx, self.id);
        }
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.cancel_now();
    }
}

async fn run_writer<W>(
    mut stdin: W,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: Arc<StdMutex<PendingState>>,
) where
    W: AsyncWrite + Unpin,
{
    while let Some(bytes) = rx.recv().await {
        if let Err(err) = write_and_flush(&mut stdin, &bytes).await {
            fail_all_pending(&pending, PluginError::Io(err));
            return;
        }
    }
}

async fn write_and_flush<W>(writer: &mut W, bytes: &[u8]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(bytes).await?;
    writer.flush().await
}

async fn run_reader<R>(
    stdout: R,
    callback: Arc<dyn HostCallback>,
    writer_tx: WriterTx,
    pending: Arc<StdMutex<PendingState>>,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();

    loop {
        let line = match ox_jsonrpc::read_line_into(&mut reader, &mut buf).await {
            Ok(Some(line)) => line,
            Ok(None) => {
                fail_all_pending(&pending, PluginError::Closed);
                break;
            }
            Err(err) => {
                fail_all_pending(&pending, PluginError::Io(err));
                break;
            }
        };

        let mut msg: Value = match serde_json::from_str(&line) {
            Ok(msg) => msg,
            Err(err) => {
                fail_all_pending(&pending, PluginError::Serialize(err));
                break;
            }
        };

        if let Some(Value::String(req_method)) =
            msg.as_object_mut().and_then(|obj| match obj.get("method") {
                Some(Value::String(_)) => obj.remove("method"),
                _ => None,
            })
        {
            dispatch_host_message(&callback, &writer_tx, &req_method, msg).await;
            continue;
        }

        if let Err(err) = dispatch_response(&pending, msg) {
            fail_all_pending(&pending, err);
            break;
        }
    }

    callback.handle_disconnect().await;
}

async fn dispatch_host_message(
    callback: &Arc<dyn HostCallback>,
    writer_tx: &WriterTx,
    method: &str,
    mut msg: Value,
) {
    let params = msg.get_mut("params").map_or(Value::Null, Value::take);
    let Some(req_id) = msg.get_mut("id").map(Value::take) else {
        callback.handle_notification(method, params).await;
        return;
    };

    let callback = Arc::clone(callback);
    let writer_tx = Arc::clone(writer_tx);
    let method = method.to_owned();
    _ = tokio::spawn(async move {
        let reply = match callback.handle_request(&method, params).await {
            Ok(result) => ox_jsonrpc::Response::ok(req_id, result),
            Err(error) => ox_jsonrpc::Response::err(req_id, error),
        };
        if let Ok(bytes) = frame_message(&reply) {
            _ = enqueue_bytes(&writer_tx, bytes);
        }
    });
}

fn dispatch_response(pending: &StdMutex<PendingState>, mut msg: Value) -> Result<(), PluginError> {
    let Some(resp_id) = msg.get("id") else {
        return Err(PluginError::Protocol(
            "JSON-RPC message missing both `method` and `id`".into(),
        ));
    };

    let Some(id) = resp_id.as_u64() else {
        return Err(PluginError::Protocol(format!(
            "unexpected response id: {resp_id}"
        )));
    };

    let tx = {
        let mut state = crate::lock_unpoisoned(pending);
        if let Some(tx) = state.requests.remove(&id) {
            tx
        } else if state.take_cancelled(id) {
            tracing::debug!(
                request_id = id,
                "ignoring late response for cancelled plugin request"
            );
            return Ok(());
        } else {
            return Err(PluginError::Protocol(format!(
                "unexpected response id: {resp_id}"
            )));
        }
    };

    let outcome = parse_response_payload(&mut msg);
    _ = tx.send(outcome);
    Ok(())
}

fn parse_response_payload(msg: &mut Value) -> Result<Value, PluginError> {
    if let Some(err_val) = msg.get_mut("error").map(Value::take) {
        let rpc_err: RpcError = serde_json::from_value(err_val)?;
        return Err(PluginError::Rpc {
            code: rpc_err.code,
            message: rpc_err.message,
        });
    }

    msg.get_mut("result")
        .map(Value::take)
        .ok_or_else(|| PluginError::Protocol("JSON-RPC response missing `result`".into()))
}

fn fail_all_pending(pending: &StdMutex<PendingState>, first_err: PluginError) {
    let waiters: Vec<_> = {
        let mut state = crate::lock_unpoisoned(pending);
        state.closed = true;
        state.requests.drain().map(|(_, tx)| tx).collect()
    };
    let mut first = Some(first_err);
    for tx in waiters {
        let err = first.take().unwrap_or(PluginError::Closed);
        _ = tx.send(Err(err));
    }
}

fn enqueue_bytes(
    writer_tx: &StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    bytes: Vec<u8>,
) -> bool {
    let guard = crate::lock_unpoisoned(writer_tx);
    guard.as_ref().is_some_and(|tx| tx.send(bytes).is_ok())
}

fn send_cancel_notification(writer_tx: &StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>, id: u64) {
    let params = serde_json::to_value(CancelRequestParams { id: json!(id) })
        .unwrap_or_else(|_| json!({ "id": id }));
    let notification = ox_jsonrpc::Notification::new(CANCEL_REQUEST_METHOD, params);
    if let Ok(bytes) = frame_message(&notification) {
        _ = enqueue_bytes(writer_tx, bytes);
    }
}

fn frame_message<T: Serialize + ?Sized>(payload: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    Ok(bytes)
}

async fn sleep_or_pending(timeout: Option<Duration>) -> u64 {
    match timeout {
        Some(duration) => {
            tokio::time::sleep(duration).await;
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        }
        None => std::future::pending().await,
    }
}

async fn forward_stderr_lines<R>(stderr: R, name: String)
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
                if hit_limit {
                    log_stderr_line(&name, &line, Some(MAX_STDERR_LINE_BYTES));
                    if let Err(err) = discard_until_newline(&mut reader).await {
                        tracing::debug!(
                            plugin = %name,
                            error = %err,
                            "failed draining oversized plugin stderr line"
                        );
                        break;
                    }
                } else {
                    log_stderr_line(&name, &line, None);
                }
            }

            Err(err) => {
                tracing::debug!(plugin = %name, error = %err, "failed reading plugin stderr");
                break;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StderrLevel {
    Debug,
    Warn,
    Error,
}

fn log_stderr_line(plugin: &str, line: &str, truncated_max_bytes: Option<usize>) {
    let Some(level) = classify_stderr_level(line) else {
        return;
    };

    match (level, truncated_max_bytes) {
        (StderrLevel::Debug, Some(max_bytes)) => tracing::debug!(
            plugin = %plugin,
            stderr = %line,
            max_bytes,
            "plugin stderr (truncated)"
        ),
        (StderrLevel::Warn, Some(max_bytes)) => tracing::warn!(
            plugin = %plugin,
            stderr = %line,
            max_bytes,
            "plugin stderr (truncated)"
        ),
        (StderrLevel::Error, Some(max_bytes)) => tracing::error!(
            plugin = %plugin,
            stderr = %line,
            max_bytes,
            "plugin stderr (truncated)"
        ),
        (StderrLevel::Debug, None) => {
            tracing::debug!(plugin = %plugin, stderr = %line, "plugin stderr");
        }
        (StderrLevel::Warn, None) => {
            tracing::warn!(plugin = %plugin, stderr = %line, "plugin stderr");
        }
        (StderrLevel::Error, None) => {
            tracing::error!(plugin = %plugin, stderr = %line, "plugin stderr");
        }
    }
}

fn classify_stderr_level(line: &str) -> Option<StderrLevel> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if is_panic_stderr_line(&lower) {
        return Some(StderrLevel::Error);
    }
    if let Some(level) = structured_stderr_level(&lower) {
        return Some(level);
    }

    if is_error_stderr_line(trimmed, &lower) {
        Some(StderrLevel::Error)
    } else if is_warn_stderr_line(trimmed, &lower) {
        Some(StderrLevel::Warn)
    } else {
        Some(StderrLevel::Debug)
    }
}

fn is_panic_stderr_line(lower: &str) -> bool {
    lower.contains("panicked at") || (lower.contains("thread '") && lower.contains("panicked"))
}

fn structured_stderr_level(lower: &str) -> Option<StderrLevel> {
    for token in lower.split_whitespace() {
        if let Some(raw_value) = token.strip_prefix("level=") {
            let value = raw_value.trim_matches(['"', '\'']);
            if let Some(level) = parse_structured_level(value) {
                return Some(level);
            }
        }
    }

    for (marker, level) in [
        (r#""level":"error""#, StderrLevel::Error),
        (r#""level": "error""#, StderrLevel::Error),
        (r#""level":"fatal""#, StderrLevel::Error),
        (r#""level": "fatal""#, StderrLevel::Error),
        (r#""level":"warn""#, StderrLevel::Warn),
        (r#""level": "warn""#, StderrLevel::Warn),
        (r#""level":"warning""#, StderrLevel::Warn),
        (r#""level": "warning""#, StderrLevel::Warn),
        (r#""level":"info""#, StderrLevel::Debug),
        (r#""level": "info""#, StderrLevel::Debug),
        (r#""level":"debug""#, StderrLevel::Debug),
        (r#""level": "debug""#, StderrLevel::Debug),
        (r#""level":"trace""#, StderrLevel::Debug),
        (r#""level": "trace""#, StderrLevel::Debug),
    ] {
        if lower.contains(marker) {
            return Some(level);
        }
    }

    None
}

fn parse_structured_level(value: &str) -> Option<StderrLevel> {
    match value {
        "error" | "fatal" => Some(StderrLevel::Error),
        "warn" | "warning" => Some(StderrLevel::Warn),
        "info" | "debug" | "trace" => Some(StderrLevel::Debug),
        _ => None,
    }
}

fn is_error_stderr_line(trimmed: &str, lower: &str) -> bool {
    trimmed.starts_with("ERROR ")
        || trimmed.starts_with("FATAL ")
        || lower.starts_with("error:")
        || lower.starts_with("fatal:")
        || trimmed.contains(" ERROR ")
        || trimmed.contains(" FATAL ")
        || trimmed.contains(" ERROR:")
        || trimmed.contains(" FATAL:")
        || trimmed.contains("[ERROR]")
        || trimmed.contains("[FATAL]")
}

fn is_warn_stderr_line(trimmed: &str, lower: &str) -> bool {
    trimmed.starts_with("WARN ")
        || trimmed.starts_with("WARNING ")
        || lower.starts_with("warn:")
        || lower.starts_with("warning:")
        || trimmed.contains(" WARN ")
        || trimmed.contains(" WARNING ")
        || trimmed.contains(" WARN:")
        || trimmed.contains(" WARNING:")
        || trimmed.contains("[WARN]")
        || trimmed.contains("[WARNING]")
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use indoc::indoc;
    use serde_json::Value;
    use tokio::io::AsyncWriteExt as _;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Id, Level, Metadata, Subscriber};

    use super::super::NoopHostCallback;
    use super::{
        MAX_CANCELLED_IDS, MAX_STDERR_LINE_BYTES, OX_VERSION_ENV, PendingState, PluginConfig,
        PluginError, PluginTransport, RpcCall, StderrLevel, classify_stderr_level,
        forward_stderr_lines,
    };

    #[test]
    fn classify_stderr_level_maps_blank_debug_warn_and_error_lines() {
        let cases = [
            ("", None),
            ("   \t  ", None),
            (
                r#"time=2026-12-18T06:00:00Z level=INFO msg="GitHub MCP Server running on stdio""#,
                Some(StderrLevel::Debug),
            ),
            (
                "chrome-devtools-mcp v0.1.0 started",
                Some(StderrLevel::Debug),
            ),
            ("Usage: my-plugin [OPTIONS]", Some(StderrLevel::Debug)),
            ("Usage: plugin --log-level=error", Some(StderrLevel::Debug)),
            (
                r#"level=INFO msg="retrying after ERROR""#,
                Some(StderrLevel::Debug),
            ),
            (
                "WARN ox_plugin_mcp::bridge: slow tool response",
                Some(StderrLevel::Warn),
            ),
            (
                "2026-12-18T06:00:00Z  WARN ox_plugin_mcp::bridge: retrying",
                Some(StderrLevel::Warn),
            ),
            (
                "2026-12-18 06:00:00 WARN: retrying",
                Some(StderrLevel::Warn),
            ),
            ("[WARN] slow query", Some(StderrLevel::Warn)),
            (
                "time=2026-12-18T06:00:00Z level=WARN msg=retrying",
                Some(StderrLevel::Warn),
            ),
            (
                r#"{"level":"warning","msg":"deprecated"}"#,
                Some(StderrLevel::Warn),
            ),
            ("warning: deprecated flag", Some(StderrLevel::Warn)),
            ("Error: No such option: --unknown", Some(StderrLevel::Error)),
            ("error: failed to bind", Some(StderrLevel::Error)),
            ("fatal: not a git repository", Some(StderrLevel::Error)),
            ("[ERROR] connection refused", Some(StderrLevel::Error)),
            (
                "2026-12-18 06:00:00 ERROR: failed",
                Some(StderrLevel::Error),
            ),
            (
                "thread 'main' panicked at src/main.rs:12:5:",
                Some(StderrLevel::Error),
            ),
            (
                "time=2026-12-18T06:00:00Z level=ERROR msg=boom",
                Some(StderrLevel::Error),
            ),
            (
                r#"{"level":"fatal","msg":"crash"}"#,
                Some(StderrLevel::Error),
            ),
            (
                "2026-12-18T06:00:00Z ERROR ox_plugin_mcp::bridge: failed",
                Some(StderrLevel::Error),
            ),
        ];

        for (line, expected) in cases {
            assert_eq!(classify_stderr_level(line), expected, "line `{line}`");
        }
    }

    #[tokio::test]
    async fn forward_stderr_lines_routes_levels_and_skips_blank_lines() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: Arc::clone(&events),
        };
        let _guard = tracing::subscriber::set_default(subscriber);

        let input = indoc! {"

            time=2026-12-18T06:00:00Z level=INFO msg=ready
            WARN ox_plugin_mcp::bridge: retrying
            Error: No such option
        "};
        let (mut writer, reader) = tokio::io::duplex(512);
        writer
            .write_all(input.as_bytes())
            .await
            .expect("write mock stderr");
        drop(writer);

        forward_stderr_lines(reader, "mcp-plugin".to_owned()).await;

        assert_eq!(
            *events.lock().expect("lock events"),
            vec![
                RecordedEvent {
                    level: Some(Level::DEBUG),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("mcp-plugin".to_owned()),
                    stderr: Some("time=2026-12-18T06:00:00Z level=INFO msg=ready".to_owned()),
                },
                RecordedEvent {
                    level: Some(Level::WARN),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("mcp-plugin".to_owned()),
                    stderr: Some("WARN ox_plugin_mcp::bridge: retrying".to_owned()),
                },
                RecordedEvent {
                    level: Some(Level::ERROR),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("mcp-plugin".to_owned()),
                    stderr: Some("Error: No such option".to_owned()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn forward_stderr_lines_caps_oversized_lines_and_resumes_after_newline() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: Arc::clone(&events),
        };
        let _guard = tracing::subscriber::set_default(subscriber);

        let oversized = format!(
            "ERROR {}{}\nafter\n",
            "a".repeat(MAX_STDERR_LINE_BYTES - 6),
            "b".repeat(128)
        );
        let (mut writer, reader) = tokio::io::duplex(MAX_STDERR_LINE_BYTES * 2);
        let write_task = tokio::spawn(async move {
            writer
                .write_all(oversized.as_bytes())
                .await
                .expect("write oversized stderr");
        });

        forward_stderr_lines(reader, "noisy-plugin".to_owned()).await;
        write_task.await.expect("writer task");

        let recorded = events.lock().expect("lock events");
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].level, Some(Level::ERROR));
        assert_eq!(
            recorded[0].message.as_deref(),
            Some("plugin stderr (truncated)")
        );
        assert_eq!(
            recorded[0].stderr.as_deref().map(str::len),
            Some(MAX_STDERR_LINE_BYTES)
        );
        assert_eq!(recorded[1].level, Some(Level::DEBUG));
        assert_eq!(recorded[1].message.as_deref(), Some("plugin stderr"));
        assert_eq!(recorded[1].stderr.as_deref(), Some("after"));
    }

    #[tokio::test]
    async fn forward_stderr_lines_emits_debug_by_default_and_survives_invalid_utf8() {
        let replacement = char::REPLACEMENT_CHARACTER;
        let cases: [(&str, &[u8], [&str; 2]); 2] = [
            (
                "demo-plugin",
                b"first line\nsecond line\n",
                ["first line", "second line"],
            ),
            (
                "binary-plugin",
                b"bad \xff\xfe bytes\r\nvalid after bad\n",
                [
                    &format!("bad {replacement}{replacement} bytes"),
                    "valid after bad",
                ],
            ),
        ];

        for (plugin, input, expected_lines) in cases {
            let events = Arc::new(Mutex::new(Vec::new()));
            let subscriber = CaptureSubscriber {
                events: Arc::clone(&events),
            };
            let _guard = tracing::subscriber::set_default(subscriber);

            let (mut writer, reader) = tokio::io::duplex(256);
            writer.write_all(input).await.expect("write mock stderr");
            drop(writer);

            forward_stderr_lines(reader, plugin.to_owned()).await;

            let expected: Vec<RecordedEvent> = expected_lines
                .into_iter()
                .map(|line| RecordedEvent {
                    level: Some(Level::DEBUG),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some(plugin.to_owned()),
                    stderr: Some(line.to_owned()),
                })
                .collect();
            assert_eq!(
                *events.lock().expect("lock events"),
                expected,
                "plugin `{plugin}`"
            );
        }
    }

    #[tokio::test]
    async fn spawn_pipes_child_stderr_into_tracing() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: Arc::clone(&events),
        };
        let _guard = tracing::subscriber::set_default(subscriber);

        let config = PluginConfig {
            name: "stderr-child".to_owned(),
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                r"printf 'boom line 1\nboom line 2\n' >&2".to_owned(),
            ],
            enabled: None,
            timeout_ms: Some(2_000),
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let _transport = PluginTransport::spawn(&config, Arc::new(NoopHostCallback))
            .expect("spawn plugin transport");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if events.lock().expect("lock events").len() >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for piped plugin stderr events"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let captured = events.lock().expect("lock events").clone();
        assert_eq!(
            captured,
            vec![
                RecordedEvent {
                    level: Some(Level::DEBUG),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("stderr-child".to_owned()),
                    stderr: Some("boom line 1".to_owned()),
                },
                RecordedEvent {
                    level: Some(Level::DEBUG),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("stderr-child".to_owned()),
                    stderr: Some("boom line 2".to_owned()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn spawn_sets_ox_version_env_and_allows_config_override() {
        let cases = [
            ("default", BTreeMap::new(), env!("CARGO_PKG_VERSION")),
            (
                "config override",
                BTreeMap::from([(OX_VERSION_ENV.to_owned(), "9.9.9-custom".to_owned())]),
                "9.9.9-custom",
            ),
        ];

        for (label, env, expected) in cases {
            let events = Arc::new(Mutex::new(Vec::new()));
            let subscriber = CaptureSubscriber {
                events: Arc::clone(&events),
            };
            let _guard = tracing::subscriber::set_default(subscriber);

            let config = PluginConfig {
                name: "version-child".to_owned(),
                command: vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    r#"printf '%s\n' "$OX_VERSION" >&2"#.to_owned(),
                ],
                enabled: None,
                timeout_ms: Some(2_000),
                env,
                config: Value::Null,
            };

            let _transport = PluginTransport::spawn(&config, Arc::new(NoopHostCallback))
                .expect("spawn plugin transport");

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if !events.lock().expect("lock events").is_empty() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for OX_VERSION event ({label})"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let captured = events.lock().expect("lock events").clone();
            assert_eq!(
                captured[0].stderr.as_deref(),
                Some(expected),
                "OX_VERSION propagation case: {label}"
            );
        }
    }

    #[test]
    fn pending_state_bounds_cancelled_ids_and_evicts_oldest() {
        let mut state = PendingState::new();
        for id in 0..=(MAX_CANCELLED_IDS as u64) {
            state.record_cancelled(id);
        }

        assert_eq!(state.cancelled_ids.len(), MAX_CANCELLED_IDS);
        assert!(!state.take_cancelled(0));
        assert!(state.take_cancelled(1));
        assert!(state.take_cancelled(MAX_CANCELLED_IDS as u64));
    }

    #[tokio::test]
    async fn transport_reports_protocol_errors_for_malformed_jsonrpc() {
        let protocol_cases = [
            ("missing-id", r#"{"jsonrpc":"2.0","result":{}}"#),
            ("string-id", r#"{"jsonrpc":"2.0","id":"abc","result":{}}"#),
            ("missing-result", r#"{"jsonrpc":"2.0","id":1}"#),
        ];

        for (name, raw_line) in protocol_cases {
            let (client_io, peer_io) = tokio::io::duplex(1024);
            let (client_read, client_write) = tokio::io::split(client_io);
            let (peer_read, mut peer_write) = tokio::io::split(peer_io);
            let transport =
                PluginTransport::from_io(client_read, client_write, Arc::new(NoopHostCallback));

            let line = format!("{raw_line}\n");
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(peer_read);
                _ = ox_jsonrpc::read_line(&mut reader)
                    .await
                    .expect("read request");
                peer_write
                    .write_all(line.as_bytes())
                    .await
                    .expect("write raw");
                peer_write.flush().await.expect("flush raw");
            });

            let err = transport
                .send_request(RpcCall {
                    id: 1,
                    method: "initialize",
                    params: serde_json::json!({}),
                    timeout: Some(Duration::from_secs(2)),
                    cancel: None,
                })
                .await
                .expect_err(name);
            assert!(
                matches!(err, PluginError::Protocol(_)),
                "case `{name}` got unexpected {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn transport_rejects_requests_after_shutdown() {
        let (client_io, _peer_io) = tokio::io::duplex(1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let transport =
            PluginTransport::from_io(client_read, client_write, Arc::new(NoopHostCallback));

        transport.shutdown_child().await;

        let closed = transport
            .send_request(RpcCall {
                id: 1,
                method: "ping",
                params: serde_json::json!({}),
                timeout: Some(Duration::from_secs(1)),
                cancel: None,
            })
            .await
            .expect_err("closed transport should reject request");
        assert!(matches!(closed, PluginError::Closed));
    }

    #[tokio::test]
    async fn transport_fails_pending_request_on_writer_io_error() {
        let (client_read, _peer_write) = tokio::io::duplex(64);
        let (client_write, peer_read) = tokio::io::duplex(64);
        drop(peer_read);
        let transport =
            PluginTransport::from_io(client_read, client_write, Arc::new(NoopHostCallback));

        let io_err = transport
            .send_request(RpcCall {
                id: 1,
                method: "ping",
                params: serde_json::json!({}),
                timeout: Some(Duration::from_secs(1)),
                cancel: None,
            })
            .await
            .expect_err("broken pipe should fail request");
        assert!(
            matches!(io_err, PluginError::Io(_) | PluginError::Closed),
            "unexpected error: {io_err:?}"
        );
    }

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    struct RecordedEvent {
        level: Option<Level>,
        message: Option<String>,
        plugin: Option<String>,
        stderr: Option<String>,
    }

    #[derive(Default)]
    struct EventVisitor {
        event: RecordedEvent,
    }

    impl Visit for EventVisitor {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.record_field(field.name(), value.to_owned());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.record_field(field.name(), format!("{value:?}"));
        }
    }

    impl EventVisitor {
        fn record_field(&mut self, name: &str, value: String) {
            match name {
                "message" => self.event.message = Some(value),
                "plugin" => self.event.plugin = Some(value),
                "stderr" => self.event.stderr = Some(value),
                _ => {}
            }
        }
    }

    struct CaptureSubscriber {
        events: Arc<Mutex<Vec<RecordedEvent>>>,
    }

    impl Subscriber for CaptureSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = EventVisitor::default();
            visitor.event.level = Some(*event.metadata().level());
            event.record(&mut visitor);
            self.events
                .lock()
                .expect("lock captured events")
                .push(visitor.event);
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }
}
