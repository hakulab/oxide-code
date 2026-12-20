//! Background bash task store, `task/*` notification emitter, and deferred `bash_output` /
//! `bash_stop` tools.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use indoc::formatdoc;
use ox_jsonrpc::NotificationSender;
use ox_protocol::plugin::{
    METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED, TaskFinalState,
    TaskFinishedParams, TaskOutputParams, TaskOutputStream, TaskStartedParams, ToolDefinition,
};
use ox_sys::process::ProcessGroupChild;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::bash::{
    DRAIN_TIMEOUT, MAX_SPILL_BYTES, Termination, build_shell_command, format_signal_summary,
};
use crate::display::clamped_text_block;
use crate::{
    BoundedLogWriter, DisplayBlock, DisplayField, MAX_OUTPUT_BYTES, ToolContext, ToolDisplay,
    ToolError, ToolOutput, lock_unpoisoned, parse_args, sanitize_single_line,
};

/// Maximum number of concurrently running background bash tasks.
pub(crate) const MAX_CONCURRENT_TASKS: usize = 16;

/// Maximum retained tail bytes per output stream (`stdout` and `stderr`).
const TAIL_BUFFER_BYTES: usize = 64 * 1024;

/// Maximum number of finished tasks retained for `bash_output` queries.
const MAX_FINISHED_HISTORY: usize = 128;

/// Maximum wait duration accepted by `bash_output`'s `wait_secs` parameter.
const MAX_WAIT_SECS: u64 = 60;

/// Minimum interval between throttled `task/output` notifications per stream.
const OUTPUT_THROTTLE_INTERVAL: Duration = Duration::from_millis(100);

/// Byte threshold that flushes a `task/output` chunk immediately before the throttle timer fires.
const OUTPUT_THROTTLE_BYTES: usize = 4 * 1024;

/// Maximum time to wait for background tasks to finish terminating during plugin shutdown.
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of starting a background bash task.
#[derive(Debug, Clone)]
pub(crate) struct StartedTask {
    pub(crate) task_id: String,
    pub(crate) output_path: PathBuf,
    pub(crate) label: String,
}

/// Outcome of attempting to cancel a background task by ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelTaskOutcome {
    /// Active task was signaled and terminated.
    Cancelled,
    /// Task existed but had already reached a terminal state.
    AlreadyFinished(String),
    /// No task with the given ID exists in the store.
    NotFound,
}

/// Parameters for spawning a background bash task.
pub(crate) struct SpawnTaskRequest<'a> {
    pub(crate) command: &'a str,
    pub(crate) cwd: &'a Path,
    pub(crate) description: Option<String>,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) session_id: Option<String>,
    pub(crate) agent_id: Option<String>,
    pub(crate) notifications: Option<NotificationSender>,
    pub(crate) cancel: CancellationToken,
}

/// In-memory store managing background bash tasks, their process groups, tail buffers, and
/// `task/*` notification lifecycles.
#[derive(Debug, Default)]
pub(crate) struct BackgroundTaskStore {
    next_id: AtomicU64,
    inner: StdMutex<StoreInner>,
}

#[derive(Debug, Default)]
struct StoreInner {
    running_count: usize,
    tasks: HashMap<String, Arc<TaskEntry>>,
    finished_order: VecDeque<String>,
    handles: HashMap<String, JoinHandle<()>>,
}

#[derive(Debug)]
struct TaskEntry {
    output_path: PathBuf,
    cancel: CancellationToken,
    done_rx: watch::Receiver<bool>,
    state: StdMutex<TaskState>,
}

#[derive(Debug)]
struct TaskState {
    status: TaskRunStatus,
    stdout_tail: TailRingBuffer,
    stderr_tail: TailRingBuffer,
    log_capped: bool,
    started_at: Instant,
    finished_at: Option<Instant>,
}

#[derive(Debug, Clone)]
enum TaskRunStatus {
    Running,
    Finished {
        state: TaskFinalState,
        exit_code: Option<i32>,
        summary: String,
    },
}

#[derive(Debug)]
struct TaskSnapshot {
    status: TaskRunStatus,
    output_path: PathBuf,
    stdout: String,
    stdout_truncated: bool,
    stderr: String,
    stderr_truncated: bool,
    log_capped: bool,
    elapsed: Duration,
}

impl BackgroundTaskStore {
    /// Creates an empty background task store.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Spawns a background shell command, pre-creates its spill log file, emits `task/started`,
    /// and starts monitoring its streams and exit status.
    pub(crate) async fn spawn(
        self: &Arc<Self>,
        req: SpawnTaskRequest<'_>,
    ) -> Result<StartedTask, ToolError> {
        let mut slot = self.reserve_slot()?;
        let task_id = format!("bash-{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);

        let tmp_log = create_task_log_file(&task_id).await?;
        if req.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut cmd = build_shell_command(req.command, req.cwd, req.session_id.as_deref());
        let child = ProcessGroupChild::spawn(&mut cmd)?;

        let (std_file, output_path) = tmp_log.keep().map_err(|err| ToolError::Io(err.error))?;
        let log_file = tokio::fs::File::from_std(std_file);

        let label = build_task_label(req.command, req.description.as_deref());
        let (done_tx, done_rx) = watch::channel(false);

        let entry = Arc::new(TaskEntry {
            output_path: output_path.clone(),
            cancel: req.cancel,
            done_rx,
            state: StdMutex::new(TaskState {
                status: TaskRunStatus::Running,
                stdout_tail: TailRingBuffer::new(TAIL_BUFFER_BYTES),
                stderr_tail: TailRingBuffer::new(TAIL_BUFFER_BYTES),
                log_capped: false,
                started_at: Instant::now(),
                finished_at: None,
            }),
        });

        let started_params = TaskStartedParams {
            task_id: task_id.clone(),
            kind: "bash".to_owned(),
            label: label.clone(),
            description: req.description,
            output_path: Some(output_path.clone()),
            agent_id: req.agent_id,
        };

        let run = BackgroundTaskRun {
            store: Arc::clone(self),
            task_id: task_id.clone(),
            entry: Arc::clone(&entry),
            child,
            log_file,
            timeout_secs: req.timeout_secs,
            notifications: req.notifications.clone(),
            done_tx,
        };

        {
            let mut inner = lock_unpoisoned(&self.inner);
            inner.tasks.insert(task_id.clone(), entry);
            emit_notification(
                req.notifications.as_ref(),
                METHOD_TASK_STARTED,
                &started_params,
            );
            let handle = tokio::spawn(run_background_task(run));
            inner.handles.insert(task_id.clone(), handle);
        }
        slot.disarm();

        Ok(StartedTask {
            task_id,
            output_path,
            label,
        })
    }

    /// Cancels a running background task and waits for its process group to terminate.
    pub(crate) async fn cancel_task(&self, task_id: &str) -> CancelTaskOutcome {
        let entry = {
            let inner = lock_unpoisoned(&self.inner);
            inner.tasks.get(task_id).cloned()
        };

        let Some(entry) = entry else {
            return CancelTaskOutcome::NotFound;
        };

        let already_finished = {
            let state = lock_unpoisoned(&entry.state);
            match &state.status {
                TaskRunStatus::Running => None,
                TaskRunStatus::Finished { summary, .. } => Some(summary.clone()),
            }
        };
        if let Some(summary) = already_finished {
            return CancelTaskOutcome::AlreadyFinished(summary);
        }

        entry.cancel.cancel();
        let mut done_rx = entry.done_rx.clone();
        _ = done_rx.wait_for(|done| *done).await;

        let state = lock_unpoisoned(&entry.state);
        match &state.status {
            TaskRunStatus::Finished {
                state: TaskFinalState::Cancelled,
                ..
            }
            | TaskRunStatus::Running => CancelTaskOutcome::Cancelled,
            TaskRunStatus::Finished { summary, .. } => {
                CancelTaskOutcome::AlreadyFinished(summary.clone())
            }
        }
    }

    /// Signals cancellation to all currently running background tasks without blocking.
    pub(crate) fn cancel_all(&self) {
        let tokens: Vec<CancellationToken> = {
            let inner = lock_unpoisoned(&self.inner);
            inner
                .tasks
                .values()
                .map(|entry| entry.cancel.clone())
                .collect()
        };
        for token in tokens {
            token.cancel();
        }
    }

    /// Cancels all running background tasks and awaits their termination up to
    /// [`SHUTDOWN_WAIT_TIMEOUT`], aborting any stragglers so their process-group drop guards fire.
    pub(crate) async fn shutdown_all(&self) {
        self.cancel_all();

        let handles: Vec<JoinHandle<()>> = {
            let mut inner = lock_unpoisoned(&self.inner);
            inner.handles.drain().map(|(_, handle)| handle).collect()
        };

        if handles.is_empty() {
            return;
        }

        let abort_handles: Vec<_> = handles.iter().map(JoinHandle::abort_handle).collect();
        let join_res = tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, async move {
            for handle in handles {
                _ = handle.await;
            }
        })
        .await;

        if join_res.is_err() {
            for abort in abort_handles {
                abort.abort();
            }
        }
    }

    fn reserve_slot(&self) -> Result<ActiveSlotGuard<'_>, ToolError> {
        let mut inner = lock_unpoisoned(&self.inner);
        if inner.running_count >= MAX_CONCURRENT_TASKS {
            return Err(ToolError::PreconditionFailed(format!(
                "maximum concurrent background tasks ({MAX_CONCURRENT_TASKS}) reached. Stop an existing task with `bash_stop` before starting another"
            )));
        }
        inner.running_count += 1;
        Ok(ActiveSlotGuard {
            store: self,
            armed: true,
        })
    }

    fn mark_finished(&self, task_id: &str) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.running_count = inner.running_count.saturating_sub(1);
        _ = inner.handles.remove(task_id);
        inner.finished_order.push_back(task_id.to_owned());

        while inner.finished_order.len() > MAX_FINISHED_HISTORY {
            if let Some(oldest) = inner.finished_order.pop_front() {
                _ = inner.tasks.remove(&oldest);
            }
        }
    }

    fn get_entry(&self, task_id: &str) -> Option<Arc<TaskEntry>> {
        let inner = lock_unpoisoned(&self.inner);
        inner.tasks.get(task_id).cloned()
    }
}

struct ActiveSlotGuard<'a> {
    store: &'a BackgroundTaskStore,
    armed: bool,
}

impl ActiveSlotGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveSlotGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut inner = lock_unpoisoned(&self.store.inner);
            inner.running_count = inner.running_count.saturating_sub(1);
        }
    }
}

impl TaskEntry {
    fn snapshot(&self) -> TaskSnapshot {
        let state = lock_unpoisoned(&self.state);
        let elapsed = state
            .finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(state.started_at);
        TaskSnapshot {
            status: state.status.clone(),
            output_path: self.output_path.clone(),
            stdout: state.stdout_tail.to_lossy_string(),
            stdout_truncated: state.stdout_tail.truncated,
            stderr: state.stderr_tail.to_lossy_string(),
            stderr_truncated: state.stderr_tail.truncated,
            log_capped: state.log_capped,
            elapsed,
        }
    }
}

#[derive(Debug)]
struct TailRingBuffer {
    buf: VecDeque<u8>,
    max_bytes: usize,
    truncated: bool,
}

impl TailRingBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            max_bytes,
            truncated: false,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.max_bytes {
            if !self.buf.is_empty() || data.len() > self.max_bytes {
                self.truncated = true;
            }
            self.buf.clear();
            self.buf.extend(&data[data.len() - self.max_bytes..]);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.max_bytes);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.truncated = true;
        }
        self.buf.extend(data);
    }

    fn to_lossy_string(&self) -> String {
        let mut bytes = Vec::with_capacity(self.buf.len());
        let (first, second) = self.buf.as_slices();
        bytes.extend_from_slice(first);
        bytes.extend_from_slice(second);
        let mut slice = bytes.as_slice();
        if self.truncated {
            let skip = slice
                .iter()
                .take(3)
                .take_while(|&&b| (b & 0xC0) == 0x80)
                .count();
            slice = &slice[skip..];
        }
        String::from_utf8_lossy(slice).into_owned()
    }
}

async fn create_task_log_file(task_id: &str) -> Result<tempfile::NamedTempFile, ToolError> {
    let prefix = format!("ox-{task_id}-");
    let tmp = tokio::task::spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".log")
            .tempfile()
    })
    .await
    .map_err(|err| ToolError::Io(std::io::Error::other(err)))??;

    Ok(tmp)
}

fn build_task_label(command: &str, description: Option<&str>) -> String {
    if let Some(desc) = description.and_then(sanitize_single_line) {
        return desc;
    }
    sanitize_single_line(command).unwrap_or_else(|| "bash".to_owned())
}

struct BackgroundTaskRun {
    store: Arc<BackgroundTaskStore>,
    task_id: String,
    entry: Arc<TaskEntry>,
    child: ProcessGroupChild,
    log_file: tokio::fs::File,
    timeout_secs: Option<u64>,
    notifications: Option<NotificationSender>,
    done_tx: watch::Sender<bool>,
}

async fn run_background_task(run: BackgroundTaskRun) {
    let BackgroundTaskRun {
        store,
        task_id,
        entry,
        mut child,
        log_file,
        timeout_secs,
        notifications,
        done_tx,
    } = run;

    let stdout = child.take_stdout().expect("stdout piped");
    let stderr = child.take_stderr().expect("stderr piped");
    let log_writer = Arc::new(AsyncMutex::new(BoundedLogWriter::new(
        log_file,
        MAX_SPILL_BYTES,
    )));

    let mut readers = JoinSet::new();
    readers.spawn(read_background_stream(
        stdout,
        TaskOutputStream::Stdout,
        task_id.clone(),
        Arc::clone(&entry),
        Arc::clone(&log_writer),
        notifications.clone(),
    ));
    readers.spawn(read_background_stream(
        stderr,
        TaskOutputStream::Stderr,
        task_id.clone(),
        Arc::clone(&entry),
        Arc::clone(&log_writer),
        notifications.clone(),
    ));

    let termination = tokio::select! {
        biased;
        () = entry.cancel.cancelled() => Termination::Cancelled,
        () = async {
            if let Some(secs) = timeout_secs {
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
        }, if timeout_secs.is_some() => {
            Termination::TimedOut(timeout_secs.expect("timeout guard matched"))
        }
        status_res = async {
            drain_readers(&mut readers).await;
            child.wait().await
        } => {
            match status_res {
                Ok(status) => Termination::from_exit_status(status),
                Err(_) => Termination::Signaled(0),
            }
        }
    };
    if matches!(
        termination,
        Termination::Cancelled | Termination::TimedOut(_)
    ) {
        child.terminate().await;
        if tokio::time::timeout(DRAIN_TIMEOUT, drain_readers(&mut readers))
            .await
            .is_err()
        {
            readers.shutdown().await;
        }
    }

    _ = log_writer.lock().await.finish().await;

    let (final_state, exit_code, summary) = classify_termination(termination);
    {
        let mut state = lock_unpoisoned(&entry.state);
        state.status = TaskRunStatus::Finished {
            state: final_state,
            exit_code,
            summary: summary.clone(),
        };
        state.finished_at = Some(Instant::now());
    }

    store.mark_finished(&task_id);

    let finished_params = TaskFinishedParams {
        task_id,
        state: final_state,
        exit_code,
        summary: Some(summary),
    };
    emit_notification(
        notifications.as_ref(),
        METHOD_TASK_FINISHED,
        &finished_params,
    );

    _ = done_tx.send(true);
}

async fn drain_readers(readers: &mut JoinSet<()>) {
    while readers.join_next().await.is_some() {}
}

async fn read_background_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: TaskOutputStream,
    task_id: String,
    entry: Arc<TaskEntry>,
    log_writer: Arc<AsyncMutex<BoundedLogWriter>>,
    notifications: Option<NotificationSender>,
) {
    let mut chunk = vec![0u8; 8192];
    let mut pending = Vec::new();
    let mut flush_deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            read_res = reader.read(&mut chunk) => {
                match read_res {
                    Ok(0) | Err(_) => {
                        if let Some(text) = drain_pending_utf8(&mut pending, true) {
                            emit_task_output(notifications.as_ref(), &task_id, stream, text);
                        }
                        log_writer.lock().await.flush().await;
                        break;
                    }
                    Ok(n) => {
                        let slice = &chunk[..n];
                        let capped = log_writer.lock().await.write_chunk(slice).await;
                        {
                            let mut state = lock_unpoisoned(&entry.state);
                            match stream {
                                TaskOutputStream::Stdout => state.stdout_tail.push(slice),
                                TaskOutputStream::Stderr => state.stderr_tail.push(slice),
                            }
                            if capped {
                                state.log_capped = true;
                            }
                        }

                        pending.extend_from_slice(slice);
                        if pending.len() >= OUTPUT_THROTTLE_BYTES {
                            if let Some(text) = drain_pending_utf8(&mut pending, false) {
                                emit_task_output(notifications.as_ref(), &task_id, stream, text);
                            }
                            log_writer.lock().await.flush().await;
                            flush_deadline = if pending.is_empty() {
                                None
                            } else {
                                Some(tokio::time::Instant::now() + OUTPUT_THROTTLE_INTERVAL)
                            };
                        } else if flush_deadline.is_none() {
                            flush_deadline = Some(tokio::time::Instant::now() + OUTPUT_THROTTLE_INTERVAL);
                        }
                    }
                }
            }
            () = async {
                if let Some(deadline) = flush_deadline {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if flush_deadline.is_some() => {
                if let Some(text) = drain_pending_utf8(&mut pending, false) {
                    emit_task_output(notifications.as_ref(), &task_id, stream, text);
                }
                log_writer.lock().await.flush().await;
                flush_deadline = None;
            }
        }
    }
}

fn drain_pending_utf8(pending: &mut Vec<u8>, flush_all: bool) -> Option<String> {
    if pending.is_empty() {
        return None;
    }
    if flush_all {
        let text = String::from_utf8_lossy(pending).into_owned();
        pending.clear();
        return Some(text);
    }

    let total_len = pending.len();
    let mut consumed = 0;
    let mut output = String::new();

    for chunk in pending.utf8_chunks() {
        let valid = chunk.valid();
        let invalid = chunk.invalid();
        output.push_str(valid);
        consumed += valid.len();

        if invalid.is_empty() {
            continue;
        }

        let at_end = consumed + invalid.len() == total_len;
        let is_incomplete_prefix =
            matches!(std::str::from_utf8(invalid), Err(err) if err.error_len().is_none());
        if at_end && is_incomplete_prefix {
            break;
        }

        output.push(char::REPLACEMENT_CHARACTER);
        consumed += invalid.len();
    }

    if consumed == 0 {
        return None;
    }
    pending.drain(..consumed);
    Some(output)
}

fn emit_task_output(
    notifications: Option<&NotificationSender>,
    task_id: &str,
    stream: TaskOutputStream,
    chunk: String,
) {
    if chunk.is_empty() {
        return;
    }
    let params = TaskOutputParams {
        task_id: task_id.to_owned(),
        stream,
        chunk,
    };
    emit_notification(notifications, METHOD_TASK_OUTPUT, &params);
}

fn emit_notification<T: Serialize>(
    notifications: Option<&NotificationSender>,
    method: &str,
    payload: &T,
) {
    if let Some(sender) = notifications
        && let Ok(value) = serde_json::to_value(payload)
    {
        _ = sender.send(method, Some(value));
    }
}

fn classify_termination(termination: Termination) -> (TaskFinalState, Option<i32>, String) {
    match termination {
        Termination::Exited(0) => (TaskFinalState::Completed, Some(0), "exit 0".to_owned()),
        Termination::Exited(code) => (TaskFinalState::Failed, Some(code), format!("exit {code}")),
        Termination::Signaled(sig) => (TaskFinalState::Failed, None, format_signal_summary(sig)),
        Termination::TimedOut(secs) => (
            TaskFinalState::Failed,
            None,
            format!("timed out after {secs}s"),
        ),
        Termination::Cancelled => (TaskFinalState::Cancelled, None, "cancelled".to_owned()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashOutputArgs {
    task_id: String,
    tail_lines: Option<usize>,
    wait_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashStopArgs {
    task_id: String,
}

/// Returns the manifest definition for the deferred `bash_output` tool.
pub(crate) fn output_spec() -> ToolDefinition {
    ToolDefinition {
        name: "bash_output".to_owned(),
        description: "Read buffered tail output, status, exit code, and output_path for a background bash task.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Background task ID returned by `bash` with `run_in_background: true`."
                },
                "tail_lines": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum number of trailing lines to return per stream."
                },
                "wait_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_WAIT_SECS,
                    "description": "Optional seconds to wait for the task to finish before reading (defaults to 0, non-blocking)."
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        }),
        deferred: true,
        read_only: true,
        display_arg: Some("task_id".to_owned()),
    }
}

/// Returns the manifest definition for the deferred `bash_stop` tool.
pub(crate) fn stop_spec() -> ToolDefinition {
    ToolDefinition {
        name: "bash_stop".to_owned(),
        description: "Stop a running background bash task and terminate its process group."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Background task ID to stop."
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        }),
        deferred: true,
        read_only: false,
        display_arg: Some("task_id".to_owned()),
    }
}

/// Executes the `bash_output` tool.
pub(crate) async fn execute_output(
    ctx: &ToolContext,
    args: Value,
) -> Result<ToolOutput, ToolError> {
    let args: BashOutputArgs = parse_args(args)?;

    let task_id = args.task_id.trim();
    if task_id.is_empty() {
        return Err(ToolError::InvalidArgs("task_id must not be empty".into()));
    }
    if args.tail_lines == Some(0) {
        return Err(ToolError::InvalidArgs("tail_lines must be >= 1".into()));
    }
    if let Some(wait_secs) = args.wait_secs
        && wait_secs > MAX_WAIT_SECS
    {
        return Err(ToolError::InvalidArgs(format!(
            "wait_secs must be <= {MAX_WAIT_SECS}"
        )));
    }

    let Some(entry) = ctx.tasks.get_entry(task_id) else {
        return Err(ToolError::PreconditionFailed(format!(
            "unknown background task: {task_id}"
        )));
    };

    if let Some(wait_secs) = args.wait_secs
        && wait_secs > 0
    {
        let mut done_rx = entry.done_rx.clone();
        if !*done_rx.borrow() {
            tokio::select! {
                () = ctx.cancel.cancelled() => {}
                _ = tokio::time::timeout(Duration::from_secs(wait_secs), done_rx.wait_for(|done| *done)) => {}
            }
        }
    }

    let snapshot = entry.snapshot();
    Ok(format_task_output(task_id, &snapshot, args.tail_lines))
}

/// Executes the `bash_stop` tool.
pub(crate) async fn execute_stop(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: BashStopArgs = parse_args(args)?;

    let task_id = args.task_id.trim();
    if task_id.is_empty() {
        return Err(ToolError::InvalidArgs("task_id must not be empty".into()));
    }

    match ctx.tasks.cancel_task(task_id).await {
        CancelTaskOutcome::Cancelled => {
            let display = ToolDisplay::default()
                .with_summary(task_id.to_owned())
                .with_preview("stopped");
            Ok(
                ToolOutput::ok(format!("Stopped background task `{task_id}`."))
                    .with_display(display),
            )
        }
        CancelTaskOutcome::AlreadyFinished(summary) => {
            let display = ToolDisplay::default()
                .with_summary(task_id.to_owned())
                .with_preview(format!("already finished ({summary})"));
            Ok(ToolOutput::ok(format!(
                "Background task `{task_id}` already finished ({summary})."
            ))
            .with_display(display))
        }
        CancelTaskOutcome::NotFound => Err(ToolError::PreconditionFailed(format!(
            "unknown background task: {task_id}"
        ))),
    }
}

fn format_task_output(
    task_id: &str,
    snapshot: &TaskSnapshot,
    tail_lines: Option<usize>,
) -> ToolOutput {
    let (status_line, exit_code, preview) = match &snapshot.status {
        TaskRunStatus::Running => ("running".to_owned(), None, "running".to_owned()),
        TaskRunStatus::Finished {
            state,
            exit_code,
            summary,
        } => {
            let state_label = match state {
                TaskFinalState::Completed => "completed",
                TaskFinalState::Failed => "failed",
                TaskFinalState::Cancelled => "cancelled",
            };
            (
                format!("{state_label} ({summary})"),
                *exit_code,
                summary.clone(),
            )
        }
    };

    let (stdout_view, stdout_sliced) = slice_tail_lines(&snapshot.stdout, tail_lines);
    let (stderr_view, stderr_sliced) = slice_tail_lines(&snapshot.stderr, tail_lines);
    let stdout_truncated = snapshot.stdout_truncated || stdout_sliced;
    let stderr_truncated = snapshot.stderr_truncated || stderr_sliced;

    let path_str = snapshot.output_path.display().to_string();
    let elapsed_secs = snapshot.elapsed.as_secs();
    let mut header = formatdoc! {"
        task_id: {task_id}
        status: {status_line}"
    };
    if let Some(code) = exit_code {
        _ = write!(header, "\nexit_code: {code}");
    }
    _ = write!(
        header,
        "\nelapsed: {elapsed_secs}s\noutput_path: {path_str}"
    );

    let cap_note = if snapshot.log_capped {
        " (log capped at 10 MiB)"
    } else {
        ""
    };
    let truncation_footer = format!("\n\n[output truncated. Full log at {path_str}{cap_note}]");
    let content = format_bounded_task_content(
        &header,
        stdout_view,
        stderr_view,
        stdout_truncated,
        stderr_truncated,
        &truncation_footer,
        MAX_OUTPUT_BYTES,
    );

    let mut display = ToolDisplay::default()
        .with_summary(task_id.to_owned())
        .with_preview(preview);

    if !stdout_view.is_empty() {
        display = display.with_block(clamped_text_block(
            (!stderr_view.is_empty()).then(|| "stdout".to_owned()),
            stdout_view,
            false,
            stdout_truncated,
        ));
    }
    if !stderr_view.is_empty() {
        display = display.with_block(clamped_text_block(
            (!stdout_view.is_empty()).then(|| "stderr".to_owned()),
            stderr_view,
            true,
            stderr_truncated,
        ));
    }
    display = display.with_block(DisplayBlock::Fields {
        title: None,
        fields: vec![DisplayField {
            key: "output_path".to_owned(),
            value: path_str,
        }],
    });

    ToolOutput::ok(content).with_display(display)
}

fn format_bounded_task_content(
    header: &str,
    stdout_view: &str,
    stderr_view: &str,
    stdout_truncated: bool,
    stderr_truncated: bool,
    truncation_footer: &str,
    max_bytes: usize,
) -> String {
    let stdout_overhead = if stdout_view.is_empty() {
        0
    } else {
        "\n\nstdout:\n".len()
    };
    let stderr_overhead = if stderr_view.is_empty() {
        0
    } else {
        "\n\nstderr:\n".len()
    };
    let already_truncated = stdout_truncated || stderr_truncated;
    let raw_len = header.len()
        + stdout_overhead
        + stdout_view.len()
        + stderr_overhead
        + stderr_view.len()
        + if already_truncated {
            truncation_footer.len()
        } else {
            0
        };

    let mut content = String::from(header);
    if raw_len <= max_bytes {
        if !stdout_view.is_empty() {
            _ = write!(content, "\n\nstdout:\n{stdout_view}");
        }
        if !stderr_view.is_empty() {
            _ = write!(content, "\n\nstderr:\n{stderr_view}");
        }
        if already_truncated {
            content.push_str(truncation_footer);
        }
        return content;
    }

    let body_budget = max_bytes.saturating_sub(header.len() + truncation_footer.len());
    match (stdout_view.is_empty(), stderr_view.is_empty()) {
        (false, false) if body_budget >= stdout_overhead + stderr_overhead => {
            let content_budget = body_budget - stdout_overhead - stderr_overhead;
            let stderr_cap =
                (content_budget / 2).max(content_budget.saturating_sub(stdout_view.len()));
            let stderr_part = slice_utf8_tail(stderr_view, stderr_cap);
            let stdout_cap = content_budget.saturating_sub(stderr_part.len());
            let stdout_part = slice_utf8_tail(stdout_view, stdout_cap);
            _ = write!(
                content,
                "\n\nstdout:\n{stdout_part}\n\nstderr:\n{stderr_part}"
            );
        }
        (false, true) if body_budget >= stdout_overhead => {
            let stdout_part = slice_utf8_tail(stdout_view, body_budget - stdout_overhead);
            _ = write!(content, "\n\nstdout:\n{stdout_part}");
        }
        (true, false) if body_budget >= stderr_overhead => {
            let stderr_part = slice_utf8_tail(stderr_view, body_budget - stderr_overhead);
            _ = write!(content, "\n\nstderr:\n{stderr_part}");
        }
        _ => {}
    }

    content.push_str(truncation_footer);
    content
}

fn slice_utf8_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    &text[text.ceil_char_boundary(text.len().saturating_sub(max_bytes))..]
}

fn slice_tail_lines(text: &str, tail_lines: Option<usize>) -> (&str, bool) {
    let Some(limit) = tail_lines else {
        return (text, false);
    };
    let mut starts: Vec<usize> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        starts.push(offset);
        offset += line.len();
    }
    if starts.len() <= limit {
        return (text, false);
    }
    let start = starts[starts.len() - limit];
    (&text[start..], true)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::bash;

    const CLOSE_STDOUT: &str = include_str!("../tests/fixtures/close_stdout.sh");

    #[test]
    fn tail_ring_buffer_retains_latest_bytes_and_marks_truncation() {
        let mut exact = TailRingBuffer::new(4);
        exact.push(b"1234");
        assert!(!exact.truncated);
        assert_eq!(exact.to_lossy_string(), "1234");

        let mut ring = TailRingBuffer::new(8);
        ring.push(b"1234");
        assert!(!ring.truncated);
        assert_eq!(ring.to_lossy_string(), "1234");

        ring.push(b"567890");
        assert!(ring.truncated);
        assert_eq!(ring.to_lossy_string(), "34567890");

        ring.push(b"0123456789ab");
        assert!(ring.truncated);
        assert_eq!(ring.to_lossy_string(), "456789ab");

        let mut utf8_ring = TailRingBuffer::new(4);
        utf8_ring.push("café!".as_bytes());
        assert!(utf8_ring.truncated);
        assert_eq!(utf8_ring.to_lossy_string(), "fé!");

        let mut split_ring = TailRingBuffer::new(2);
        split_ring.push("é!".as_bytes());
        assert!(split_ring.truncated);
        assert_eq!(split_ring.to_lossy_string(), "!");
    }

    #[test]
    fn drain_pending_utf8_preserves_incomplete_multibyte_tail_until_complete() {
        let mut pending = b"caf\xC3".to_vec();
        assert_eq!(
            drain_pending_utf8(&mut pending, false).as_deref(),
            Some("caf")
        );
        assert_eq!(pending, vec![0xC3]);

        assert_eq!(drain_pending_utf8(&mut pending, false), None);

        pending.push(0xA9);
        assert_eq!(
            drain_pending_utf8(&mut pending, false).as_deref(),
            Some("é")
        );
        assert_eq!(pending, Vec::<u8>::new());

        let mut mixed = vec![0xFF, b'c', b'a', b'f', 0xC3];
        let expected_mixed = format!("{}caf", char::REPLACEMENT_CHARACTER);
        assert_eq!(
            drain_pending_utf8(&mut mixed, false).as_deref(),
            Some(expected_mixed.as_str())
        );
        assert_eq!(mixed, vec![0xC3]);

        mixed.push(0xA9);
        assert_eq!(drain_pending_utf8(&mut mixed, false).as_deref(), Some("é"));
        assert_eq!(mixed, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn spawn_with_cancelled_request_starts_no_process() {
        let dir = tempdir().expect("tempdir");
        let store = Arc::new(BackgroundTaskStore::new());
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err = store
            .spawn(SpawnTaskRequest {
                command: CLOSE_STDOUT,
                cwd: dir.path(),
                description: None,
                timeout_secs: None,
                session_id: None,
                agent_id: None,
                notifications: None,
                cancel,
            })
            .await
            .expect_err("reject cancelled spawn");

        assert!(matches!(err, ToolError::Cancelled));
        assert!(store.get_entry("bash-1").is_none());
    }

    #[tokio::test]
    async fn stopping_task_after_stdout_closes_frees_a_slot_at_capacity() {
        let dir = tempdir().expect("tempdir");
        let store = Arc::new(BackgroundTaskStore::new());
        let spawn = || {
            store.spawn(SpawnTaskRequest {
                command: CLOSE_STDOUT,
                cwd: dir.path(),
                description: None,
                timeout_secs: None,
                session_id: None,
                agent_id: None,
                notifications: None,
                cancel: CancellationToken::new(),
            })
        };

        let mut tasks = Vec::new();
        for _ in 0..MAX_CONCURRENT_TASKS {
            tasks.push(spawn().await.expect("spawn within cap"));
        }
        let err = spawn().await.expect_err("reject task at capacity");
        assert!(matches!(err, ToolError::PreconditionFailed(_)));

        let first = &tasks[0];
        tokio::time::timeout(Duration::from_secs(5), async {
            while !fs::read_to_string(&first.output_path)
                .expect("task log")
                .contains("ready")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("task signalled that stdout closed");
        let outcome = store.cancel_task(&first.task_id).await;
        assert_eq!(outcome, CancelTaskOutcome::Cancelled);

        tasks.push(spawn().await.expect("reuse cancelled task's slot"));
        store.shutdown_all().await;
        for task in tasks {
            _ = fs::remove_file(task.output_path);
        }
    }

    #[tokio::test]
    async fn bash_output_and_bash_stop_validate_args_and_unknown_tasks() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let invalid_cases = [
            (
                "output_empty_id",
                execute_output(&ctx, json!({ "task_id": "  " })).await,
            ),
            (
                "output_zero_tail",
                execute_output(&ctx, json!({ "task_id": "bash-1", "tail_lines": 0 })).await,
            ),
            (
                "output_excessive_wait",
                execute_output(&ctx, json!({ "task_id": "bash-1", "wait_secs": 61 })).await,
            ),
            (
                "stop_empty_id",
                execute_stop(&ctx, json!({ "task_id": "" })).await,
            ),
        ];
        for (label, res) in invalid_cases {
            let err = res.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }

        let missing_output = execute_output(&ctx, json!({ "task_id": "bash-999" }))
            .await
            .expect_err("unknown task output");
        assert!(matches!(missing_output, ToolError::PreconditionFailed(_)));

        let missing_stop = execute_stop(&ctx, json!({ "task_id": "bash-999" }))
            .await
            .expect_err("unknown task stop");
        assert!(matches!(missing_stop, ToolError::PreconditionFailed(_)));
    }

    #[tokio::test]
    async fn timeout_after_stdout_closes_reports_failure_and_preserves_output() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let started = bash::execute(
            &ctx,
            json!({
                "command": CLOSE_STDOUT,
                "run_in_background": true,
                "timeout_secs": 1,
                "description": "short timeout"
            }),
        )
        .await
        .expect("start background bash");
        assert!(!started.is_error);
        let task_id = started
            .content
            .split('`')
            .nth(1)
            .expect("task id in summary")
            .to_owned();

        let output = execute_output(&ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
            .await
            .expect("wait for timeout");
        assert!(
            output
                .content
                .contains("status: failed (timed out after 1s)")
        );
        assert!(output.content.contains("stdout:\nearly\n"));

        if let Some(entry) = ctx.tasks.get_entry(&task_id) {
            _ = fs::remove_file(&entry.output_path);
        }
    }

    #[tokio::test]
    async fn cancelling_spawn_context_cancels_background_bash_task() {
        let dir = tempdir().expect("tempdir");
        let cancel = CancellationToken::new();
        let start_ctx = ToolContext::new(dir.path()).with_cancel(cancel.clone());
        let inspect_ctx = start_ctx.clone().with_cancel(CancellationToken::new());

        let started = bash::execute(
            &start_ctx,
            json!({
                "command": CLOSE_STDOUT,
                "run_in_background": true
            }),
        )
        .await
        .expect("start background bash");
        assert!(!started.is_error);
        let task_id = started
            .content
            .split('`')
            .nth(1)
            .expect("task id in summary")
            .to_owned();

        cancel.cancel();

        let output = execute_output(&inspect_ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
            .await
            .expect("wait for cancellation");
        assert!(
            output.content.contains("status: cancelled"),
            "expected cancelled status, got: {}",
            output.content
        );

        if let Some(entry) = inspect_ctx.tasks.get_entry(&task_id) {
            _ = fs::remove_file(&entry.output_path);
        }
    }

    #[test]
    fn format_task_output_preserves_newest_stdout_stderr_and_spill_footer_when_stdout_is_huge() {
        let mut stdout = String::from("oldest-marker\n");
        stdout.push_str(&"a".repeat(MAX_OUTPUT_BYTES));
        stdout.push_str("\nnewest-marker\n");

        let snapshot = TaskSnapshot {
            status: TaskRunStatus::Finished {
                state: TaskFinalState::Failed,
                exit_code: Some(1),
                summary: "exit 1".to_owned(),
            },
            elapsed: Duration::from_secs(2),
            output_path: PathBuf::from("/tmp/ox-bg-test.log"),
            stdout,
            stdout_truncated: true,
            stderr: "important error detail\n".to_owned(),
            stderr_truncated: false,
            log_capped: false,
        };

        let out = format_task_output("bash-1", &snapshot, None);
        assert!(out.content.len() <= MAX_OUTPUT_BYTES);
        assert!(!out.content.contains("oldest-marker"));
        assert!(out.content.contains("newest-marker"));
        assert!(out.content.contains("stderr:\nimportant error detail"));
        assert!(!out.content.contains("... [output truncated]"));
        assert!(!out.content.contains("... [stderr truncated]"));
        assert!(
            out.content
                .ends_with("\n\n[output truncated. Full log at /tmp/ox-bg-test.log]")
        );

        let stdout_only_snapshot = TaskSnapshot {
            stderr: String::new(),
            ..snapshot
        };
        let stdout_only = format_task_output("bash-1", &stdout_only_snapshot, None);
        assert!(stdout_only.content.len() <= MAX_OUTPUT_BYTES);
        assert!(!stdout_only.content.contains("oldest-marker"));
        assert!(stdout_only.content.contains("newest-marker"));
    }
}
