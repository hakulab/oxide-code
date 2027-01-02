//! Low-level NDJSON JSON-RPC 2.0 transport for plugin subprocesses and async streams.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ox_jsonrpc::{CANCEL_REQUEST_METHOD, InFlightRequests, LineReader, RpcError};
use ox_protocol::plugin::{
    HOST_METHOD_ASK_PERMISSION, HOST_METHOD_SELECT, METHOD_TASK_DETACH, TaskDetachParams,
};
use ox_sys::process::{ProcessGroupChild, TERM_GRACE_PERIOD};
use ox_sys::sync::lock_unpoisoned;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use tokio::process::Command;
use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{HostCallback, PluginConfig, PluginError};
use crate::{cancelled_or_pending, sleep_or_pending};

const MAX_CANCELLED_IDS: usize = 1024;
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const MAX_STDERR_TAIL_LINES: usize = 10;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const TASK_DETACH_TIMEOUT: Duration = Duration::from_secs(5);
const OX_VERSION_ENV: &str = "OX_VERSION";

type WriterTx = Arc<StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>;
type StderrTail = Arc<StdMutex<VecDeque<String>>>;

#[derive(Clone, Copy)]
pub(super) struct RpcDetach<'a> {
    pub(super) token: &'a CancellationToken,
    pub(super) next_id: &'a AtomicU64,
}

pub(super) struct RpcCall<'a> {
    pub(super) id: u64,
    pub(super) method: &'a str,
    pub(super) params: Value,
    pub(super) timeout: Option<Duration>,
    pub(super) cancel: Option<&'a CancellationToken>,
    pub(super) detach: Option<RpcDetach<'a>>,
}

pub(super) struct SendFailure {
    pub(super) error: PluginError,
    /// `true` once the request frame has been queued to the writer task and may have reached the
    /// plugin process.
    pub(super) sent: bool,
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

pub(super) struct AbortOnDrop(pub(super) JoinHandle<()>);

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

pub(super) struct PluginTransport {
    plugin_name: Option<String>,
    child: TokioMutex<Option<ProcessGroupChild>>,
    stderr_tail: StderrTail,
    stderr_task: TokioMutex<Option<AbortOnDrop>>,
    writer_tx: WriterTx,
    pending: Arc<StdMutex<PendingState>>,
    interactive_pause_rx: watch::Receiver<usize>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl Drop for PluginTransport {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
        _ = self.stderr_task.get_mut().take();
        *lock_unpoisoned(&self.writer_tx) = None;
    }
}

impl PluginTransport {
    pub(super) fn spawn(
        config: &PluginConfig,
        workdir: Option<&Path>,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError> {
        let (program, args) = config
            .command
            .split_first()
            .ok_or(PluginError::EmptyCommand)?;

        let effective_workdir = workdir.filter(|dir| dir.is_dir());
        let resolved_program = if effective_workdir.is_some() {
            anchor_relative_program(program)
        } else {
            PathBuf::from(program)
        };
        let mut command = Command::new(&resolved_program);
        command
            .args(args)
            .env(OX_VERSION_ENV, env!("CARGO_PKG_VERSION"))
            .envs(&config.env);
        if let Some(dir) = effective_workdir {
            command.current_dir(dir);
        }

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
        let stderr_tail = Arc::new(StdMutex::new(VecDeque::with_capacity(
            MAX_STDERR_TAIL_LINES,
        )));
        let stderr_task = AbortOnDrop(tokio::spawn(forward_stderr_lines(
            stderr,
            plugin_name.clone(),
            Arc::clone(&stderr_tail),
        )));

        Ok(Self::from_parts(
            Some(plugin_name),
            Some(child),
            stderr_tail,
            Some(stderr_task),
            stdout,
            stdin,
            callback,
        ))
    }

    pub(super) fn from_io<R, W>(reader: R, writer: W, callback: Arc<dyn HostCallback>) -> Self
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        Self::from_parts(
            None,
            None,
            Arc::new(StdMutex::new(VecDeque::new())),
            None,
            reader,
            writer,
            callback,
        )
    }

    fn from_parts<R, W>(
        plugin_name: Option<String>,
        child: Option<ProcessGroupChild>,
        stderr_tail: StderrTail,
        stderr_task: Option<AbortOnDrop>,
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
        let (interactive_pause_tx, interactive_pause_rx) = watch::channel(0usize);
        let interactive_pause_tx = Arc::new(interactive_pause_tx);

        let writer_task = tokio::spawn(run_writer(Box::pin(writer), rx, Arc::clone(&pending)));
        let reader_task = tokio::spawn(run_reader(
            Box::pin(reader),
            callback,
            Arc::clone(&writer_tx),
            Arc::clone(&pending),
            interactive_pause_tx,
        ));

        Self {
            plugin_name,
            child: TokioMutex::new(child),
            stderr_tail,
            stderr_task: TokioMutex::new(stderr_task),
            writer_tx,
            pending,
            interactive_pause_rx,
            reader_task,
            writer_task,
        }
    }

    pub(super) fn plugin_name(&self) -> Option<&str> {
        self.plugin_name.as_deref()
    }

    pub(super) fn stderr_tail(&self) -> Option<String> {
        let guard = lock_unpoisoned(&self.stderr_tail);
        if guard.is_empty() {
            return None;
        }
        Some(guard.iter().cloned().collect::<Vec<_>>().join("\n"))
    }

    pub(super) fn is_closed(&self) -> bool {
        lock_unpoisoned(&self.pending).closed
    }

    pub(super) async fn send_request(&self, call: RpcCall<'_>) -> Result<Value, PluginError> {
        self.send_request_tracked(call)
            .await
            .map_err(|failure| failure.error)
    }

    pub(super) async fn send_request_tracked(
        &self,
        call: RpcCall<'_>,
    ) -> Result<Value, SendFailure> {
        if call.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(SendFailure {
                error: PluginError::Cancelled,
                sent: false,
            });
        }

        let request = ox_jsonrpc::Request::new(call.id, call.method, call.params);
        let bytes = frame_message(&request).map_err(|err| SendFailure {
            error: PluginError::Serialize(err),
            sent: false,
        })?;

        let (tx, rx) = oneshot::channel();
        {
            let mut state = lock_unpoisoned(&self.pending);
            if state.closed {
                return Err(SendFailure {
                    error: PluginError::Closed,
                    sent: false,
                });
            }
            _ = state.requests.insert(call.id, tx);
        }

        let mut guard = PendingGuard::new(call.id, &self.pending, &self.writer_tx);
        if !enqueue_bytes(&self.writer_tx, bytes) {
            guard.disarm();
            _ = lock_unpoisoned(&self.pending).requests.remove(&call.id);
            return Err(SendFailure {
                error: PluginError::Closed,
                sent: false,
            });
        }

        let mut rx = rx;
        let mut detach_sent = false;
        let detach_token = call.detach.map(|d| d.token);
        let pausable = !matches!(call.method, "initialize" | "shutdown");
        let timeout = wait_request_timeout(
            call.timeout,
            pausable.then(|| self.interactive_pause_rx.clone()),
        );
        tokio::pin!(timeout);
        let outcome = loop {
            tokio::select! {
                biased;
                () = cancelled_or_pending(call.cancel) => {
                    guard.cancel_now();
                    break Err(PluginError::Cancelled);
                }
                res = &mut rx => {
                    guard.disarm();
                    break match res {
                        Ok(outcome) => outcome,
                        Err(_) => Err(PluginError::Closed),
                    };
                }
                () = cancelled_or_pending(detach_token), if !detach_sent && call.detach.is_some() => {
                    detach_sent = true;
                    if let Some(detach) = call.detach {
                        let detach_id = detach.next_id.fetch_add(1, Ordering::Relaxed);
                        self.spawn_detach_request(detach_id, call.id);
                    }
                }
                elapsed = &mut timeout => {
                    guard.cancel_now();
                    let timeout_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                    break Err(PluginError::Timeout(timeout_ms));
                }
            }
        };
        outcome.map_err(|error| SendFailure { error, sent: true })
    }

    fn spawn_detach_request(&self, detach_req_id: u64, target_req_id: u64) {
        let Ok(params) = serde_json::to_value(TaskDetachParams {
            request_id: json!(target_req_id),
        }) else {
            return;
        };
        let request = ox_jsonrpc::Request::new(detach_req_id, METHOD_TASK_DETACH, params);
        let Ok(bytes) = frame_message(&request) else {
            return;
        };

        let (tx, rx) = oneshot::channel();
        {
            let mut state = lock_unpoisoned(&self.pending);
            if state.closed {
                return;
            }
            _ = state.requests.insert(detach_req_id, tx);
        }

        if !enqueue_bytes(&self.writer_tx, bytes) {
            _ = lock_unpoisoned(&self.pending)
                .requests
                .remove(&detach_req_id);
            return;
        }

        let pending = Arc::clone(&self.pending);
        let writer_tx = Arc::clone(&self.writer_tx);
        tokio::spawn(async move {
            let mut guard = PendingGuard::new(detach_req_id, &pending, &writer_tx);
            if tokio::time::timeout(TASK_DETACH_TIMEOUT, rx).await.is_ok() {
                guard.disarm();
            } else {
                guard.cancel_now();
            }
        });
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

    pub(super) async fn shutdown_child(&self) -> Option<ExitStatus> {
        fail_all_pending(&self.pending, PluginError::Closed);
        *lock_unpoisoned(&self.writer_tx) = None;
        let mut child_guard = self.child.lock().await;
        let exit_status = if let Some(mut child) = child_guard.take() {
            match tokio::time::timeout(TERM_GRACE_PERIOD, child.wait()).await {
                Ok(Ok(status)) => Some(status),
                Ok(Err(_)) => None,
                Err(_) => {
                    tracing::warn!(
                        plugin = self.plugin_name.as_deref().unwrap_or("unknown"),
                        grace_ms = u64::try_from(TERM_GRACE_PERIOD.as_millis()).unwrap_or(u64::MAX),
                        "plugin did not exit within shutdown grace period, escalating to forced termination"
                    );
                    child.terminate().await;
                    None
                }
            }
        } else {
            None
        };
        drop(child_guard);
        if let Some(task) = self.stderr_task.lock().await.take() {
            task.drain_or_abort(STDERR_DRAIN_TIMEOUT).await;
        }
        exit_status
    }
}

fn anchor_relative_program(program: &str) -> PathBuf {
    let program_path = Path::new(program);
    if !program_path.is_absolute() && program.contains(std::path::is_separator) {
        return std::env::current_dir()
            .map_or_else(|_| program_path.to_path_buf(), |cwd| cwd.join(program_path));
    }
    program_path.to_path_buf()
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
            let mut state = lock_unpoisoned(self.pending);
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

async fn wait_request_timeout(
    timeout: Option<Duration>,
    pause_rx: Option<watch::Receiver<usize>>,
) -> Duration {
    let Some(mut pause_rx) = pause_rx else {
        return sleep_or_pending(timeout).await;
    };
    let Some(budget) = timeout else {
        return std::future::pending().await;
    };
    let mut remaining = budget;
    loop {
        if *pause_rx.borrow_and_update() > 0 {
            if pause_rx.changed().await.is_err() {
                tokio::time::sleep(remaining).await;
                return budget;
            }
            continue;
        }

        let started = tokio::time::Instant::now();
        let sleep = tokio::time::sleep(remaining);
        tokio::select! {
            () = sleep => return budget,
            changed = pause_rx.changed() => {
                remaining = remaining.saturating_sub(started.elapsed());
                if changed.is_err() {
                    tokio::time::sleep(remaining).await;
                    return budget;
                }
            }
        }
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
    interactive_pause_tx: Arc<watch::Sender<usize>>,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = LineReader::new(stdout);
    let in_flight_callbacks = InFlightRequests::new();
    let disconnect_token = CancellationToken::new();
    let _disconnect_guard = disconnect_token.clone().drop_guard();

    loop {
        let line = match reader.read_line().await {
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
            dispatch_host_message(
                &callback,
                &writer_tx,
                &in_flight_callbacks,
                &disconnect_token,
                &interactive_pause_tx,
                &req_method,
                msg,
            )
            .await;
            continue;
        }

        if let Err(err) = dispatch_response(&pending, msg) {
            fail_all_pending(&pending, err);
            break;
        }
    }

    disconnect_token.cancel();
    callback.handle_disconnect().await;
}

async fn dispatch_host_message(
    callback: &Arc<dyn HostCallback>,
    writer_tx: &WriterTx,
    in_flight_callbacks: &InFlightRequests,
    disconnect_token: &CancellationToken,
    interactive_pause_tx: &Arc<watch::Sender<usize>>,
    method: &str,
    mut msg: Value,
) {
    let params = msg.get_mut("params").map_or(Value::Null, Value::take);
    let Some(req_id) = msg.get_mut("id").map(Value::take) else {
        if method == CANCEL_REQUEST_METHOD {
            _ = in_flight_callbacks.cancel_from_params(params);
            return;
        }
        callback.handle_notification(method, params).await;
        return;
    };

    let cancel = disconnect_token.child_token();
    let guard = in_flight_callbacks.track(&req_id, cancel.clone());
    let pause_guard = matches!(method, HOST_METHOD_SELECT | HOST_METHOD_ASK_PERMISSION)
        .then(|| InteractivePauseGuard::acquire(interactive_pause_tx));

    let callback = Arc::clone(callback);
    let writer_tx = Arc::clone(writer_tx);
    let method = method.to_owned();
    _ = tokio::spawn(async move {
        let _guard = guard;
        let _pause_guard = pause_guard;
        let reply = match callback
            .handle_request_cancellable(&method, params, cancel)
            .await
        {
            Ok(result) => ox_jsonrpc::Response::ok(req_id, result),
            Err(error) => ox_jsonrpc::Response::err(req_id, error),
        };
        if let Ok(bytes) = frame_message(&reply) {
            _ = enqueue_bytes(&writer_tx, bytes);
        }
    });
}

struct InteractivePauseGuard {
    tx: Arc<watch::Sender<usize>>,
}

impl InteractivePauseGuard {
    fn acquire(tx: &Arc<watch::Sender<usize>>) -> Self {
        tx.send_modify(|count| *count += 1);
        Self { tx: Arc::clone(tx) }
    }
}

impl Drop for InteractivePauseGuard {
    fn drop(&mut self) {
        self.tx
            .send_modify(|count| *count = count.saturating_sub(1));
    }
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
        let mut state = lock_unpoisoned(pending);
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
        let mut state = lock_unpoisoned(pending);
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
    let guard = lock_unpoisoned(writer_tx);
    guard.as_ref().is_some_and(|tx| tx.send(bytes).is_ok())
}

fn send_cancel_notification(writer_tx: &StdMutex<Option<mpsc::UnboundedSender<Vec<u8>>>>, id: u64) {
    let notification = ox_jsonrpc::Notification::cancel_request(id);
    if let Ok(bytes) = frame_message(&notification) {
        _ = enqueue_bytes(writer_tx, bytes);
    }
}

fn frame_message<T: Serialize + ?Sized>(payload: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    Ok(bytes)
}

async fn forward_stderr_lines<R>(stderr: R, name: String, tail: StderrTail)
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
                    log_stderr_line(&name, &line, Some(MAX_STDERR_LINE_BYTES), &tail);
                    if let Err(err) = discard_until_newline(&mut reader).await {
                        tracing::debug!(
                            plugin = %name,
                            error = %err,
                            "failed draining oversized plugin stderr line"
                        );
                        break;
                    }
                } else {
                    log_stderr_line(&name, &line, None, &tail);
                }
            }

            Err(err) => {
                tracing::debug!(plugin = %name, error = %err, "failed reading plugin stderr");
                break;
            }
        }
    }
}

fn log_stderr_line(
    plugin: &str,
    line: &str,
    truncated_max_bytes: Option<usize>,
    tail: &StderrTail,
) {
    if line.trim().is_empty() {
        return;
    }

    {
        let mut guard = lock_unpoisoned(tail);
        if guard.len() >= MAX_STDERR_TAIL_LINES {
            _ = guard.pop_front();
        }
        guard.push_back(line.to_owned());
    }

    if let Some(max_bytes) = truncated_max_bytes {
        tracing::info!(
            plugin = %plugin,
            stderr = %line,
            max_bytes,
            "plugin stderr (truncated)"
        );
    } else {
        tracing::info!(plugin = %plugin, stderr = %line, "plugin stderr");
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

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::fmt::{self, Write as _};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use ox_jsonrpc::{LineReader, Notification, REQUEST_CANCELLED, Request, Response};
    use ox_protocol::plugin::{
        HOST_METHOD_ASK_PERMISSION, HOST_METHOD_LIST_COMMANDS, HOST_METHOD_SELECT,
    };
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{AsyncWriteExt as _, BufReader};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Id, Level, Metadata, Subscriber};

    use super::super::{HostCallback, NoopHostCallback, PluginClient, RpcError};
    use super::{
        MAX_CANCELLED_IDS, MAX_STDERR_LINE_BYTES, MAX_STDERR_TAIL_LINES, OX_VERSION_ENV,
        PendingState, PluginConfig, PluginError, PluginTransport, RpcCall, anchor_relative_program,
        forward_stderr_lines,
    };
    use crate::test_support::ensure_global_tracing_enabled;

    #[tokio::test]
    async fn forward_stderr_lines_logs_info_skips_blank_lines_and_bounds_tail() {
        let (subscriber, events, _notify) = CaptureSubscriber::new();
        let _guard = tracing::subscriber::set_default(subscriber);

        let mut input = String::from("\n   \t  \n");
        for idx in 1..=(MAX_STDERR_TAIL_LINES + 2) {
            _ = writeln!(input, "line {idx}");
        }
        let (mut writer, reader) = tokio::io::duplex(1024);
        writer
            .write_all(input.as_bytes())
            .await
            .expect("write mock stderr");
        drop(writer);

        let tail = Arc::new(Mutex::new(VecDeque::new()));
        forward_stderr_lines(reader, "mcp-plugin".to_owned(), Arc::clone(&tail)).await;

        let recorded = events.lock().expect("lock events");
        assert_eq!(recorded.len(), MAX_STDERR_TAIL_LINES + 2);
        assert!(recorded.iter().all(|event| {
            event.level == Some(Level::INFO)
                && event.message.as_deref() == Some("plugin stderr")
                && event.plugin.as_deref() == Some("mcp-plugin")
        }));
        assert_eq!(recorded[0].stderr.as_deref(), Some("line 1"));

        let captured_tail: Vec<String> = tail.lock().expect("lock tail").iter().cloned().collect();
        let expected_tail: Vec<String> = (3..=(MAX_STDERR_TAIL_LINES + 2))
            .map(|idx| format!("line {idx}"))
            .collect();
        assert_eq!(captured_tail, expected_tail);
    }

    #[tokio::test]
    async fn forward_stderr_lines_caps_oversized_lines_and_resumes_after_newline() {
        let (subscriber, events, _notify) = CaptureSubscriber::new();
        let _guard = tracing::subscriber::set_default(subscriber);

        let prefix = "a".repeat(MAX_STDERR_LINE_BYTES - 6);
        let suffix = "b".repeat(128);
        let oversized = format!("ERROR {prefix}{suffix}\nafter\n");
        let (mut writer, reader) = tokio::io::duplex(MAX_STDERR_LINE_BYTES * 2);
        let write_task = tokio::spawn(async move {
            writer
                .write_all(oversized.as_bytes())
                .await
                .expect("write oversized stderr");
        });

        let tail = Arc::new(Mutex::new(VecDeque::new()));
        forward_stderr_lines(reader, "noisy-plugin".to_owned(), Arc::clone(&tail)).await;
        write_task.await.expect("writer task");

        let recorded = events.lock().expect("lock events");
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].level, Some(Level::INFO));
        assert_eq!(
            recorded[0].message.as_deref(),
            Some("plugin stderr (truncated)")
        );
        assert_eq!(
            recorded[0].stderr.as_deref().map(str::len),
            Some(MAX_STDERR_LINE_BYTES)
        );
        assert_eq!(recorded[1].level, Some(Level::INFO));
        assert_eq!(recorded[1].message.as_deref(), Some("plugin stderr"));
        assert_eq!(recorded[1].stderr.as_deref(), Some("after"));
    }

    #[tokio::test]
    async fn forward_stderr_lines_emits_info_and_survives_invalid_utf8() {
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
            let (subscriber, events, _notify) = CaptureSubscriber::new();
            let _guard = tracing::subscriber::set_default(subscriber);

            let (mut writer, reader) = tokio::io::duplex(256);
            writer.write_all(input).await.expect("write mock stderr");
            drop(writer);

            let tail = Arc::new(Mutex::new(VecDeque::new()));
            forward_stderr_lines(reader, plugin.to_owned(), tail).await;

            let expected: Vec<RecordedEvent> = expected_lines
                .into_iter()
                .map(|line| RecordedEvent {
                    level: Some(Level::INFO),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some(plugin.to_owned()),
                    stderr: Some(line.to_owned()),
                    stderr_tail: None,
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
        let (subscriber, events, notify) = CaptureSubscriber::new();
        let _guard = tracing::subscriber::set_default(subscriber);

        let config = PluginConfig {
            name: "stderr-child".to_owned(),
            command: stderr_plugin("lines"),
            enabled: None,
            timeout_ms: Some(2_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let _transport = PluginTransport::spawn(&config, None, Arc::new(NoopHostCallback))
            .expect("spawn plugin transport");

        wait_for_captured_events(&events, &notify, 2, "piped plugin stderr events").await;

        let captured = events.lock().expect("lock events").clone();
        assert_eq!(
            captured,
            vec![
                RecordedEvent {
                    level: Some(Level::INFO),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("stderr-child".to_owned()),
                    stderr: Some("boom line 1".to_owned()),
                    stderr_tail: None,
                },
                RecordedEvent {
                    level: Some(Level::INFO),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("stderr-child".to_owned()),
                    stderr: Some("boom line 2".to_owned()),
                    stderr_tail: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn spawn_failure_logs_error_with_captured_stderr_tail() {
        let (subscriber, events, _notify) = CaptureSubscriber::new();
        let _guard = tracing::subscriber::set_default(subscriber);

        let config = PluginConfig {
            name: "crashing-plugin".to_owned(),
            command: stderr_plugin("crash"),
            enabled: None,
            timeout_ms: Some(2_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let err = PluginClient::spawn(&config, None, Arc::new(NoopHostCallback), None)
            .await
            .expect_err("crashing plugin should fail initialize");
        assert!(matches!(err, PluginError::Closed | PluginError::Io(_)));

        let captured = events.lock().expect("lock events");
        let failure = captured
            .iter()
            .find(|event| event.level == Some(Level::ERROR))
            .expect("expected ERROR event on startup failure");
        assert_eq!(failure.plugin.as_deref(), Some("crashing-plugin"));
        assert_eq!(
            failure.stderr_tail.as_deref(),
            Some("fatal startup detail 1\nfatal startup detail 2")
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
            let (subscriber, events, notify) = CaptureSubscriber::new();
            let _guard = tracing::subscriber::set_default(subscriber);

            let config = PluginConfig {
                name: "version-child".to_owned(),
                command: stderr_plugin("version"),
                enabled: None,
                timeout_ms: Some(2_000),
                startup_timeout_ms: None,
                env,
                config: Value::Null,
            };

            let _transport = PluginTransport::spawn(&config, None, Arc::new(NoopHostCallback))
                .expect("spawn plugin transport");

            wait_for_captured_events(&events, &notify, 1, &format!("OX_VERSION event ({label})"))
                .await;

            let captured = events.lock().expect("lock events").clone();
            assert_eq!(
                captured[0].stderr.as_deref(),
                Some(expected),
                "OX_VERSION propagation case: {label}"
            );
        }
    }

    #[test]
    fn anchor_relative_program_resolves_only_relative_paths_with_separators() {
        let cwd = std::env::current_dir().expect("current dir");

        assert_eq!(
            anchor_relative_program("./bin/my-plugin"),
            cwd.join("./bin/my-plugin")
        );
        assert_eq!(
            anchor_relative_program("ox-plugin-tools"),
            Path::new("ox-plugin-tools")
        );
        assert_eq!(
            anchor_relative_program("/usr/local/bin/plugin"),
            Path::new("/usr/local/bin/plugin")
        );
    }

    #[tokio::test]
    async fn spawn_in_dir_sets_child_workdir_preserves_across_reload_and_falls_back_when_missing() {
        let dir = TempDir::new().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize workdir");
        let pwd_log = dir.path().join("pwd.log");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join("mock_plugin.sh");

        let config = PluginConfig {
            name: "sh-pwd".to_owned(),
            command: vec![
                "sh".to_owned(),
                fixture.display().to_string(),
                "pwd".to_owned(),
                pwd_log.display().to_string(),
            ],
            enabled: None,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let client =
            PluginClient::spawn(&config, Some(dir.path()), Arc::new(NoopHostCallback), None)
                .await
                .expect("spawn with workdir");
        client.reload().await.expect("reload preserves workdir");
        client.shutdown().await.expect("shutdown");

        let recorded: Vec<String> = std::fs::read_to_string(&pwd_log)
            .expect("read pwd log")
            .lines()
            .map(str::to_owned)
            .collect();
        let expected = canonical.display().to_string();
        assert_eq!(recorded, vec![expected.clone(), expected]);

        // A nonexistent workdir falls back cleanly to inheriting the host working directory.
        let fallback_log = dir.path().join("fallback.log");
        let fallback_cfg = PluginConfig {
            command: vec![
                "sh".to_owned(),
                fixture.display().to_string(),
                "pwd".to_owned(),
                fallback_log.display().to_string(),
            ],
            ..config
        };
        let missing_dir = dir.path().join("does-not-exist");
        let fallback_client = PluginClient::spawn(
            &fallback_cfg,
            Some(&missing_dir),
            Arc::new(NoopHostCallback),
            None,
        )
        .await
        .expect("spawn falls back when dir is missing");
        fallback_client.shutdown().await.expect("shutdown fallback");

        let host_cwd = std::fs::canonicalize(std::env::current_dir().expect("host cwd"))
            .expect("canonical host cwd");
        assert_eq!(
            std::fs::read_to_string(&fallback_log)
                .expect("read fallback log")
                .trim(),
            host_cwd.display().to_string()
        );
    }

    fn stderr_plugin(mode: &str) -> Vec<String> {
        let script = match mode {
            "lines" => r"printf 'boom line 1\nboom line 2\n' >&2",
            "crash" => r"printf 'fatal startup detail 1\nfatal startup detail 2\n' >&2; exit 2",
            "version" => r#"printf '%s\n' "$OX_VERSION" >&2"#,
            other => panic!("unknown stderr_plugin mode: {other}"),
        };
        vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()]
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
                    detach: None,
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
                detach: None,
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
                detach: None,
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
        stderr_tail: Option<String>,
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
                "stderr_tail" => self.event.stderr_tail = Some(value),
                _ => {}
            }
        }
    }

    struct CaptureSubscriber {
        events: Arc<Mutex<Vec<RecordedEvent>>>,
        notify: Arc<Notify>,
    }

    impl CaptureSubscriber {
        fn new() -> (Self, Arc<Mutex<Vec<RecordedEvent>>>, Arc<Notify>) {
            ensure_global_tracing_enabled();
            let events = Arc::new(Mutex::new(Vec::new()));
            let notify = Arc::new(Notify::new());
            (
                Self {
                    events: Arc::clone(&events),
                    notify: Arc::clone(&notify),
                },
                events,
                notify,
            )
        }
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
            self.notify.notify_waiters();
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    async fn wait_for_captured_events(
        events: &Mutex<Vec<RecordedEvent>>,
        notify: &Notify,
        min_count: usize,
        label: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if events.lock().expect("lock events").len() >= min_count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
    }

    #[tokio::test]
    async fn plugin_cancel_request_cancels_in_flight_host_callback() {
        struct CancellableCallback {
            started: Arc<Notify>,
            cancelled: Arc<AtomicBool>,
        }

        #[async_trait]
        impl HostCallback for CancellableCallback {
            async fn handle_request(
                &self,
                method: &str,
                _params: Value,
            ) -> Result<Value, RpcError> {
                Err(RpcError::method_not_found(method))
            }

            async fn handle_request_cancellable(
                &self,
                _method: &str,
                _params: Value,
                cancel: CancellationToken,
            ) -> Result<Value, RpcError> {
                self.started.notify_one();
                cancel.cancelled().await;
                self.cancelled.store(true, Ordering::SeqCst);
                Err(RpcError::request_cancelled("callback cancelled"))
            }
        }

        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        let callback = Arc::new(CancellableCallback {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        });

        let (host_io, plugin_io) = tokio::io::duplex(4096);
        let (host_read, host_write) = tokio::io::split(host_io);
        let (plugin_read, mut plugin_write) = tokio::io::split(plugin_io);
        let _transport = PluginTransport::from_io(host_read, host_write, callback);
        let mut plugin_lines = BufReader::new(plugin_read);

        ox_jsonrpc::write_message(
            &mut plugin_write,
            &Request::new("guard-1", "host/complete", json!({ "prompt": "hi" })),
        )
        .await
        .expect("write callback request");

        started.notified().await;

        ox_jsonrpc::write_message(&mut plugin_write, &Notification::cancel_request("guard-1"))
            .await
            .expect("write $/cancelRequest");

        let reply_line = tokio::time::timeout(
            Duration::from_secs(2),
            ox_jsonrpc::read_line(&mut plugin_lines),
        )
        .await
        .expect("read reply within timeout")
        .expect("read line ok")
        .expect("expected reply line");
        let resp: Response = serde_json::from_str(&reply_line).expect("parse response");
        assert_eq!(resp.id, json!("guard-1"));
        assert_eq!(
            resp.error.as_ref().map(|err| err.code),
            Some(REQUEST_CANCELLED)
        );
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_transport_cancels_in_flight_host_callback() {
        struct BlockingCallback {
            started: Arc<Notify>,
            cancelled: Arc<Notify>,
        }

        #[async_trait]
        impl HostCallback for BlockingCallback {
            async fn handle_request(
                &self,
                method: &str,
                _params: Value,
            ) -> Result<Value, RpcError> {
                Err(RpcError::method_not_found(method))
            }

            async fn handle_request_cancellable(
                &self,
                _method: &str,
                _params: Value,
                cancel: CancellationToken,
            ) -> Result<Value, RpcError> {
                self.started.notify_one();
                cancel.cancelled().await;
                self.cancelled.notify_one();
                Err(RpcError::request_cancelled("transport dropped"))
            }
        }

        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let callback = Arc::new(BlockingCallback {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        });

        let (host_io, plugin_io) = tokio::io::duplex(4096);
        let (host_read, host_write) = tokio::io::split(host_io);
        let (_plugin_read, mut plugin_write) = tokio::io::split(plugin_io);
        let transport = PluginTransport::from_io(host_read, host_write, callback);

        ox_jsonrpc::write_message(
            &mut plugin_write,
            &Request::new("guard-drop", "host/complete", json!({ "prompt": "hi" })),
        )
        .await
        .expect("write callback request");

        started.notified().await;
        drop(transport);

        tokio::time::timeout(Duration::from_secs(2), cancelled.notified())
            .await
            .expect("dropping transport should cancel in-flight callback");
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_host_callback_pauses_and_resumes_request_timeout() {
        for method in [HOST_METHOD_SELECT, HOST_METHOD_ASK_PERMISSION] {
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let callback = Arc::new(GatedHostCallback {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            });

            let (host_io, plugin_io) = tokio::io::duplex(4096);
            let (host_read, host_write) = tokio::io::split(host_io);
            let (plugin_read, mut plugin_write) = tokio::io::split(plugin_io);
            let transport = PluginTransport::from_io(host_read, host_write, callback);

            let req_task = tokio::spawn(async move {
                let res = transport
                    .send_request(RpcCall {
                        id: 1,
                        method: "command/invoke",
                        params: json!({ "name": "palette" }),
                        timeout: Some(Duration::from_millis(80)),
                        cancel: None,
                        detach: None,
                    })
                    .await;
                (res, transport)
            });

            let mut plugin_reader = LineReader::new(plugin_read);
            let incoming = plugin_reader
                .read_line()
                .await
                .expect("read host request")
                .expect("request line");
            assert!(incoming.contains("command/invoke"));

            ox_jsonrpc::write_message(
                &mut plugin_write,
                &Request::new("cb-1", method, json!({ "title": "Pick" })),
            )
            .await
            .expect("write interactive callback");

            started.notified().await;

            // Advance well past the 80ms RPC timeout while the interactive callback awaits input.
            tokio::time::advance(Duration::from_secs(5)).await;
            tokio::task::yield_now().await;
            assert!(
                !req_task.is_finished(),
                "timeout should remain paused while `{method}` awaits input"
            );

            // Release the interactive callback and verify the plugin receives its reply and can
            // still complete the outer request within the remaining budget.
            release.notify_one();
            let cb_reply = plugin_reader
                .read_line()
                .await
                .expect("read callback reply")
                .expect("reply line");
            assert!(cb_reply.contains("cb-1"));

            ox_jsonrpc::write_message(
                &mut plugin_write,
                &Response::ok(
                    json!(1),
                    json!({ "content": "/compact", "mode": "command" }),
                ),
            )
            .await
            .expect("write outer response");

            let (res, _transport) = req_task.await.expect("join request task");
            assert_eq!(
                res.expect("request should succeed after pause"),
                json!({ "content": "/compact", "mode": "command" }),
                "method `{method}`"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_host_callback_resumes_timeout_when_plugin_stalls_after_reply() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let callback = Arc::new(GatedHostCallback {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });

        let (host_io, plugin_io) = tokio::io::duplex(4096);
        let (host_read, host_write) = tokio::io::split(host_io);
        let (plugin_read, mut plugin_write) = tokio::io::split(plugin_io);
        let transport = PluginTransport::from_io(host_read, host_write, callback);

        let req_task = tokio::spawn(async move {
            let res = transport
                .send_request(RpcCall {
                    id: 1,
                    method: "command/invoke",
                    params: json!({ "name": "palette" }),
                    timeout: Some(Duration::from_millis(60)),
                    cancel: None,
                    detach: None,
                })
                .await;
            (res, transport)
        });

        let mut plugin_reader = LineReader::new(plugin_read);
        _ = plugin_reader.read_line().await.expect("read request");

        ox_jsonrpc::write_message(
            &mut plugin_write,
            &Request::new("cb-1", HOST_METHOD_SELECT, json!({ "title": "Pick" })),
        )
        .await
        .expect("write interactive callback");

        started.notified().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(!req_task.is_finished());

        release.notify_one();
        _ = plugin_reader
            .read_line()
            .await
            .expect("read callback reply");

        // Omit the outer response so the resumed timeout fires.
        tokio::time::advance(Duration::from_millis(80)).await;
        let (res, _transport) = req_task.await.expect("join request task");
        assert!(matches!(res, Err(PluginError::Timeout(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn non_interactive_callbacks_and_lifecycle_methods_do_not_pause_timeout() {
        for (label, rpc_method, cb_method) in [
            (
                "non-interactive callback",
                "command/invoke",
                HOST_METHOD_LIST_COMMANDS,
            ),
            ("shutdown lifecycle", "shutdown", HOST_METHOD_SELECT),
        ] {
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let callback = Arc::new(GatedHostCallback {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            });

            let (host_io, plugin_io) = tokio::io::duplex(4096);
            let (host_read, host_write) = tokio::io::split(host_io);
            let (plugin_read, mut plugin_write) = tokio::io::split(plugin_io);
            let transport = PluginTransport::from_io(host_read, host_write, callback);

            let req_task = tokio::spawn(async move {
                let res = transport
                    .send_request(RpcCall {
                        id: 1,
                        method: rpc_method,
                        params: json!({}),
                        timeout: Some(Duration::from_millis(60)),
                        cancel: None,
                        detach: None,
                    })
                    .await;
                (res, transport)
            });

            let mut plugin_reader = LineReader::new(plugin_read);
            _ = plugin_reader.read_line().await.expect("read request");

            ox_jsonrpc::write_message(
                &mut plugin_write,
                &Request::new("cb-1", cb_method, json!({})),
            )
            .await
            .expect("write callback");

            started.notified().await;
            tokio::time::advance(Duration::from_millis(100)).await;
            let (res, _transport) = req_task.await.expect("join request task");
            release.notify_one();
            assert!(
                matches!(res, Err(PluginError::Timeout(_))),
                "{label}: timeout should not pause"
            );
        }
    }

    struct GatedHostCallback {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl HostCallback for GatedHostCallback {
        async fn handle_request(&self, _method: &str, _params: Value) -> Result<Value, RpcError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(json!({ "selected_id": "cmd:compact", "cancelled": false }))
        }
    }
}
