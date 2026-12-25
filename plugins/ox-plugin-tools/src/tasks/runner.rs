//! Background bash process runner, stream readers, and `task/*` notification helpers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ox_jsonrpc::NotificationSender;
use ox_protocol::plugin::{
    METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, TaskFinalState, TaskFinishedParams, TaskOutputParams,
    TaskOutputStream,
};
use ox_sys::process::ProcessGroupChild;
use ox_sys::sync::lock_unpoisoned;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinSet;

use super::{BackgroundTaskStore, TaskEntry, TaskRunStatus};
use crate::bash::{DRAIN_TIMEOUT, Termination, format_signal_summary};
use crate::{BoundedLogWriter, SandboxRuntime};

/// Minimum interval between throttled `task/output` notifications per stream.
const OUTPUT_THROTTLE_INTERVAL: Duration = Duration::from_millis(100);

/// Byte threshold that flushes a `task/output` chunk immediately before the throttle timer fires.
const OUTPUT_THROTTLE_BYTES: usize = 4 * 1024;

pub(super) struct BackgroundTaskRun {
    pub(super) store: Arc<BackgroundTaskStore>,
    pub(super) task_id: String,
    pub(super) session_id: Option<String>,
    pub(super) entry: Arc<TaskEntry>,
    pub(super) child: ProcessGroupChild,
    pub(super) stdout: Option<ChildStdout>,
    pub(super) stderr: Option<ChildStderr>,
    pub(super) log_writer: Arc<AsyncMutex<BoundedLogWriter>>,
    pub(super) timeout_secs: Option<u64>,
    pub(super) sandbox: Option<Arc<SandboxRuntime>>,
    pub(super) notifications: Option<NotificationSender>,
    pub(super) done_tx: watch::Sender<bool>,
}

pub(super) async fn run_background_task(run: BackgroundTaskRun) {
    let BackgroundTaskRun {
        store,
        task_id,
        session_id,
        entry,
        mut child,
        stdout,
        stderr,
        log_writer,
        timeout_secs,
        sandbox,
        notifications,
        done_tx,
    } = run;

    let mut readers = spawn_stream_readers(
        stdout,
        stderr,
        &task_id,
        session_id.as_deref(),
        &entry,
        &log_writer,
        notifications.as_ref(),
    );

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

    let sandbox_hint =
        finish_log_with_sandbox_hint(termination, sandbox.as_deref(), &entry, &log_writer).await;

    let (final_state, exit_code, summary) = classify_termination(termination);
    let notification_summary = match &sandbox_hint {
        Some(hint) => format!("{summary} [sandbox: {hint}]"),
        None => summary.clone(),
    };
    {
        let mut state = lock_unpoisoned(&entry.state);
        state.status = TaskRunStatus::Finished {
            state: final_state,
            exit_code,
            summary,
            sandbox_hint,
        };
        state.finished_at = Some(Instant::now());
    }

    store.mark_finished(&task_id);

    let finished_params = TaskFinishedParams {
        task_id,
        state: final_state,
        exit_code,
        summary: Some(notification_summary),
        session_id,
    };
    emit_notification(
        notifications.as_ref(),
        METHOD_TASK_FINISHED,
        &finished_params,
    );

    _ = done_tx.send(true);
}

fn spawn_stream_readers(
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    task_id: &str,
    session_id: Option<&str>,
    entry: &Arc<TaskEntry>,
    log_writer: &Arc<AsyncMutex<BoundedLogWriter>>,
    notifications: Option<&NotificationSender>,
) -> JoinSet<()> {
    let mut readers = JoinSet::new();
    if let Some(stdout) = stdout {
        readers.spawn(read_background_stream(
            stdout,
            TaskOutputStream::Stdout,
            task_id.to_owned(),
            session_id.map(ToOwned::to_owned),
            Arc::clone(entry),
            Arc::clone(log_writer),
            notifications.cloned(),
        ));
    }
    if let Some(stderr) = stderr {
        readers.spawn(read_background_stream(
            stderr,
            TaskOutputStream::Stderr,
            task_id.to_owned(),
            session_id.map(ToOwned::to_owned),
            Arc::clone(entry),
            Arc::clone(log_writer),
            notifications.cloned(),
        ));
    }
    readers
}

async fn read_background_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: TaskOutputStream,
    task_id: String,
    session_id: Option<String>,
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
                            emit_task_output(
                                notifications.as_ref(),
                                &task_id,
                                session_id.as_deref(),
                                stream,
                                text,
                            );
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
                                emit_task_output(
                                    notifications.as_ref(),
                                    &task_id,
                                    session_id.as_deref(),
                                    stream,
                                    text,
                                );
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
                    emit_task_output(
                        notifications.as_ref(),
                        &task_id,
                        session_id.as_deref(),
                        stream,
                        text,
                    );
                }
                log_writer.lock().await.flush().await;
                flush_deadline = None;
            }
        }
    }
}

async fn drain_readers(readers: &mut JoinSet<()>) {
    while readers.join_next().await.is_some() {}
}

async fn finish_log_with_sandbox_hint(
    termination: Termination,
    sandbox: Option<&SandboxRuntime>,
    entry: &TaskEntry,
    log_writer: &AsyncMutex<BoundedLogWriter>,
) -> Option<String> {
    let sandbox_hint = sandbox
        .filter(|_| termination.exited_unsuccessfully())
        .and_then(|runtime| {
            let denied = {
                let state = lock_unpoisoned(&entry.state);
                state.stdout_tail.saw_denial() || state.stderr_tail.saw_denial()
            };
            denied.then(|| runtime.bash_denial_hint())
        });

    let mut writer = log_writer.lock().await;
    if let Some(hint) = &sandbox_hint {
        let footer = format!("\n[sandbox: {hint}]\n");
        _ = writer.write_chunk_if_fits(footer.as_bytes()).await;
    }
    _ = writer.finish().await;
    sandbox_hint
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

pub(super) fn drain_pending_utf8(pending: &mut Vec<u8>, flush_all: bool) -> Option<String> {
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

pub(super) fn emit_task_output(
    notifications: Option<&NotificationSender>,
    task_id: &str,
    session_id: Option<&str>,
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
        session_id: session_id.map(ToOwned::to_owned),
    };
    emit_notification(notifications, METHOD_TASK_OUTPUT, &params);
}

pub(super) fn emit_notification<T: Serialize>(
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
