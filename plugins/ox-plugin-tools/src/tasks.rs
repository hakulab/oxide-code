//! Background bash task store, `task/*` notification emitter, and deferred `bash_output` /
//! `bash_stop` tools.

mod runner;
mod tools;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use ox_jsonrpc::NotificationSender;
use ox_protocol::plugin::{
    METHOD_TASK_STARTED, TaskFinalState, TaskOutputStream, TaskStartedParams,
};
use ox_sys::process::ProcessGroupChild;
use ox_sys::sync::lock_unpoisoned;
use tokio::io::AsyncReadExt as _;
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::runner::{BackgroundTaskRun, emit_notification, emit_task_output, run_background_task};
pub(crate) use self::tools::{execute_output, execute_stop, output_spec, stop_spec};
use crate::bash::{MAX_SPILL_BYTES, StreamCapture, build_bash_command};
use crate::sandbox::DenialDetector;
use crate::{BoundedLogWriter, SandboxRuntime, ToolError, push_tail_bytes, sanitize_single_line};

/// Maximum retained tail bytes per output stream (`stdout` and `stderr`).
const TAIL_BUFFER_BYTES: usize = 64 * 1024;

/// Maximum number of finished tasks retained for `bash_output` queries.
const MAX_FINISHED_HISTORY: usize = 128;

/// Maximum time to wait for background tasks to finish terminating during plugin shutdown.
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of starting a background bash task.
#[derive(Debug, Clone)]
pub(crate) struct StartedTask {
    pub(crate) task_id: String,
    pub(crate) output_path: PathBuf,
    pub(crate) label: String,
}

/// Session scope applied when matching a background task by ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskSessionFilter<'a> {
    /// Matches only tasks whose owning session equals the given optional ID.
    Exact(Option<&'a str>),
    /// Matches any task regardless of owning session (used for host-initiated `task/cancel`).
    Any,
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
    pub(crate) sandbox: Option<Arc<SandboxRuntime>>,
    pub(crate) notifications: Option<NotificationSender>,
    pub(crate) cancel: CancellationToken,
}

/// Parameters for adopting an already-running foreground bash process as a background task.
pub(crate) struct AdoptTaskRequest<'a> {
    pub(crate) command: &'a str,
    pub(crate) description: Option<String>,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) session_id: Option<String>,
    pub(crate) agent_id: Option<String>,
    pub(crate) sandbox: Option<Arc<SandboxRuntime>>,
    pub(crate) notifications: Option<NotificationSender>,
    pub(crate) cancel: CancellationToken,
    pub(crate) child: ProcessGroupChild,
    pub(crate) stdout: Option<ChildStdout>,
    pub(crate) stderr: Option<ChildStderr>,
    pub(crate) stdout_capture: StreamCapture,
    pub(crate) stderr_capture: StreamCapture,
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
    max_concurrent_tasks: Option<usize>,
    running_count: usize,
    tasks: HashMap<String, Arc<TaskEntry>>,
    finished_order: VecDeque<String>,
    handles: HashMap<String, JoinHandle<()>>,
}

#[derive(Debug)]
struct TaskEntry {
    session_id: Option<String>,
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
        sandbox_hint: Option<String>,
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
    /// Creates an empty background task store with unbounded concurrency by default.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Creates an empty background task store with an optional concurrent task cap.
    #[cfg(test)]
    pub(crate) fn with_max_concurrent_tasks(max_concurrent_tasks: Option<usize>) -> Self {
        let store = Self::default();
        store.set_max_concurrent_tasks(max_concurrent_tasks);
        store
    }

    /// Updates the optional maximum number of concurrently running background bash tasks.
    pub(crate) fn set_max_concurrent_tasks(&self, max_concurrent_tasks: Option<usize>) {
        lock_unpoisoned(&self.inner).max_concurrent_tasks = max_concurrent_tasks;
    }

    /// Spawns a background shell command, pre-creates its spill log file, emits `task/started`,
    /// and starts monitoring its streams and exit status.
    pub(crate) async fn spawn(
        self: &Arc<Self>,
        req: SpawnTaskRequest<'_>,
    ) -> Result<StartedTask, ToolError> {
        let slot = self.reserve_slot()?;
        let task_id = format!("bash-{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);

        let tmp_log = create_task_log_file(&task_id).await?;
        if req.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut cmd = build_bash_command(
            req.command,
            req.cwd,
            req.session_id.as_deref(),
            req.sandbox.as_deref(),
        )?;
        let mut child = ProcessGroupChild::spawn(&mut cmd).map_err(ToolError::Io)?;
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();

        let (std_file, output_path) = tmp_log.keep().map_err(|err| ToolError::Io(err.error))?;
        let log_file = tokio::fs::File::from_std(std_file);
        let log_writer = Arc::new(AsyncMutex::new(BoundedLogWriter::new(
            log_file,
            MAX_SPILL_BYTES,
        )));

        let sandboxed = req.sandbox.is_some();
        Ok(self.register_process(
            slot,
            RegisterProcessParams {
                task_id,
                command: req.command,
                description: req.description,
                timeout_secs: req.timeout_secs,
                session_id: req.session_id,
                agent_id: req.agent_id,
                sandbox: req.sandbox,
                notifications: req.notifications,
                cancel: req.cancel,
                child,
                stdout,
                stderr,
                output_path,
                log_writer,
                stdout_tail: TailRingBuffer::new(TAIL_BUFFER_BYTES, sandboxed),
                stderr_tail: TailRingBuffer::new(TAIL_BUFFER_BYTES, sandboxed),
                log_capped: false,
                initial_stdout: String::new(),
                initial_stderr: String::new(),
            },
        ))
    }

    /// Adopts an already-running foreground shell process into the background task store using a
    /// pre-reserved slot, copying buffered foreground output into the task log and tail buffers.
    pub(crate) async fn adopt(
        self: &Arc<Self>,
        slot: ActiveSlotGuard<'_>,
        mut req: AdoptTaskRequest<'_>,
    ) -> Result<StartedTask, ToolError> {
        if req.cancel.is_cancelled() {
            req.child.terminate().await;
            return Err(ToolError::Cancelled);
        }

        let task_id = format!("bash-{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        let tmp_log = match create_task_log_file(&task_id).await {
            Ok(file) => file,
            Err(err) => {
                req.child.terminate().await;
                return Err(err);
            }
        };
        let (std_file, output_path) = match tmp_log.keep() {
            Ok(kept) => kept,
            Err(err) => {
                req.child.terminate().await;
                return Err(ToolError::Io(err.error));
            }
        };
        let log_file = tokio::fs::File::from_std(std_file);
        let log_writer = Arc::new(AsyncMutex::new(BoundedLogWriter::new(
            log_file,
            MAX_SPILL_BYTES,
        )));

        let sandboxed = req.sandbox.is_some();
        let mut stdout_tail = TailRingBuffer::new(
            TAIL_BUFFER_BYTES,
            sandboxed && req.stdout_capture.denial.is_none(),
        );
        let mut stderr_tail = TailRingBuffer::new(
            TAIL_BUFFER_BYTES,
            sandboxed && req.stderr_capture.denial.is_none(),
        );
        let mut log_capped = false;

        let initial_stdout = seed_stream_capture(
            &req.stdout_capture,
            &log_writer,
            &mut stdout_tail,
            &mut log_capped,
        )
        .await;
        let initial_stderr = seed_stream_capture(
            &req.stderr_capture,
            &log_writer,
            &mut stderr_tail,
            &mut log_capped,
        )
        .await;
        if let Some(denial) = req.stdout_capture.denial {
            stdout_tail.attach_denial(denial);
        }
        if let Some(denial) = req.stderr_capture.denial {
            stderr_tail.attach_denial(denial);
        }
        log_writer.lock().await.flush().await;

        if req.cancel.is_cancelled() {
            drop(log_writer);
            _ = tokio::fs::remove_file(&output_path).await;
            req.child.terminate().await;
            return Err(ToolError::Cancelled);
        }

        Ok(self.register_process(
            slot,
            RegisterProcessParams {
                task_id,
                command: req.command,
                description: req.description,
                timeout_secs: req.timeout_secs,
                session_id: req.session_id,
                agent_id: req.agent_id,
                sandbox: req.sandbox,
                notifications: req.notifications,
                cancel: req.cancel,
                child: req.child,
                stdout: req.stdout,
                stderr: req.stderr,
                output_path,
                log_writer,
                stdout_tail,
                stderr_tail,
                log_capped,
                initial_stdout,
                initial_stderr,
            },
        ))
    }

    fn register_process(
        self: &Arc<Self>,
        mut slot: ActiveSlotGuard<'_>,
        params: RegisterProcessParams<'_>,
    ) -> StartedTask {
        let RegisterProcessParams {
            task_id,
            command,
            description,
            timeout_secs,
            session_id,
            agent_id,
            sandbox,
            notifications,
            cancel,
            child,
            stdout,
            stderr,
            output_path,
            log_writer,
            stdout_tail,
            stderr_tail,
            log_capped,
            initial_stdout,
            initial_stderr,
        } = params;

        let label = build_task_label(command, description.as_deref());
        let (done_tx, done_rx) = watch::channel(false);

        let entry = Arc::new(TaskEntry {
            session_id: session_id.clone(),
            output_path: output_path.clone(),
            cancel,
            done_rx,
            state: StdMutex::new(TaskState {
                status: TaskRunStatus::Running,
                stdout_tail,
                stderr_tail,
                log_capped,
                started_at: Instant::now(),
                finished_at: None,
            }),
        });

        let started_params = TaskStartedParams {
            task_id: task_id.clone(),
            kind: "bash".to_owned(),
            label: label.clone(),
            description,
            output_path: Some(output_path.clone()),
            agent_id,
            session_id: session_id.clone(),
        };

        let run = BackgroundTaskRun {
            store: Arc::clone(self),
            task_id: task_id.clone(),
            session_id: session_id.clone(),
            entry: Arc::clone(&entry),
            child,
            stdout,
            stderr,
            log_writer,
            timeout_secs,
            sandbox,
            notifications: notifications.clone(),
            done_tx,
        };

        {
            let mut inner = lock_unpoisoned(&self.inner);
            inner.tasks.insert(task_id.clone(), entry);
            emit_notification(notifications.as_ref(), METHOD_TASK_STARTED, &started_params);
            if !initial_stdout.is_empty() {
                emit_task_output(
                    notifications.as_ref(),
                    &task_id,
                    session_id.as_deref(),
                    TaskOutputStream::Stdout,
                    initial_stdout,
                );
            }
            if !initial_stderr.is_empty() {
                emit_task_output(
                    notifications.as_ref(),
                    &task_id,
                    session_id.as_deref(),
                    TaskOutputStream::Stderr,
                    initial_stderr,
                );
            }
            let handle = tokio::spawn(run_background_task(run));
            inner.handles.insert(task_id.clone(), handle);
        }
        slot.disarm();

        StartedTask {
            task_id,
            output_path,
            label,
        }
    }

    /// Cancels a running background task matching `filter` and awaits process-group termination.
    pub(crate) async fn cancel_task(
        &self,
        task_id: &str,
        filter: TaskSessionFilter<'_>,
    ) -> CancelTaskOutcome {
        let Some(entry) = self.get_entry(task_id, filter) else {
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

    pub(crate) fn reserve_slot(&self) -> Result<ActiveSlotGuard<'_>, ToolError> {
        let mut inner = lock_unpoisoned(&self.inner);
        if let Some(limit) = inner.max_concurrent_tasks
            && inner.running_count >= limit
        {
            return Err(ToolError::PreconditionFailed(format!(
                "maximum concurrent background tasks ({limit}) reached. Stop an existing task with `bash_stop` before starting another"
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

    fn get_entry(&self, task_id: &str, filter: TaskSessionFilter<'_>) -> Option<Arc<TaskEntry>> {
        let inner = lock_unpoisoned(&self.inner);
        inner
            .tasks
            .get(task_id)
            .filter(|entry| entry.matches_session(filter))
            .cloned()
    }
}

struct RegisterProcessParams<'a> {
    task_id: String,
    command: &'a str,
    description: Option<String>,
    timeout_secs: Option<u64>,
    session_id: Option<String>,
    agent_id: Option<String>,
    sandbox: Option<Arc<SandboxRuntime>>,
    notifications: Option<NotificationSender>,
    cancel: CancellationToken,
    child: ProcessGroupChild,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    output_path: PathBuf,
    log_writer: Arc<AsyncMutex<BoundedLogWriter>>,
    stdout_tail: TailRingBuffer,
    stderr_tail: TailRingBuffer,
    log_capped: bool,
    initial_stdout: String,
    initial_stderr: String,
}

pub(crate) struct ActiveSlotGuard<'a> {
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

async fn seed_stream_capture(
    capture: &StreamCapture,
    log_writer: &Arc<AsyncMutex<BoundedLogWriter>>,
    tail: &mut TailRingBuffer,
    log_capped: &mut bool,
) -> String {
    if let Some(spill) = &capture.spill
        && let Ok(mut file) = tokio::fs::File::open(spill.path()).await
    {
        let mut buf = vec![0u8; 8192];
        while let Ok(n) = file.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            if log_writer.lock().await.write_chunk(slice).await {
                *log_capped = true;
            }
            tail.push(slice);
        }
        if spill.is_capped() {
            *log_capped = true;
        }
        return tail.to_lossy_string();
    }

    if !capture.bytes.is_empty() {
        if log_writer.lock().await.write_chunk(&capture.bytes).await {
            *log_capped = true;
        }
        tail.push(&capture.bytes);
        return tail.to_lossy_string();
    }

    String::new()
}

impl TaskEntry {
    fn matches_session(&self, filter: TaskSessionFilter<'_>) -> bool {
        match filter {
            TaskSessionFilter::Exact(session_id) => self.session_id.as_deref() == session_id,
            TaskSessionFilter::Any => true,
        }
    }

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
    denial: Option<DenialDetector>,
    max_bytes: usize,
    truncated: bool,
}

impl TailRingBuffer {
    fn new(max_bytes: usize, sandboxed: bool) -> Self {
        Self {
            buf: VecDeque::new(),
            denial: sandboxed.then(DenialDetector::default),
            max_bytes,
            truncated: false,
        }
    }

    fn attach_denial(&mut self, denial: DenialDetector) {
        self.denial = Some(denial);
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(denial) = &mut self.denial {
            denial.observe(data);
        }
        if push_tail_bytes(&mut self.buf, data, self.max_bytes) {
            self.truncated = true;
        }
    }

    fn saw_denial(&self) -> bool {
        self.denial.as_ref().is_some_and(DenialDetector::matched)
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
    .map_err(|err| ToolError::Io(std::io::Error::other(err)))?
    .map_err(ToolError::Io)?;

    Ok(tmp)
}

fn build_task_label(command: &str, description: Option<&str>) -> String {
    if let Some(desc) = description.and_then(sanitize_single_line) {
        return desc;
    }
    sanitize_single_line(command).unwrap_or_else(|| "bash".to_owned())
}

#[cfg(test)]
mod tests;
