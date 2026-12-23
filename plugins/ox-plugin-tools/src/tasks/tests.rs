use std::fs;
use std::sync::Arc;

use serde_json::json;
use tempfile::tempdir;

use super::runner::drain_pending_utf8;
use super::tools::format_task_output;
use super::*;
use crate::bash;
use crate::test_support::display_field;
use crate::{MAX_OUTPUT_BYTES, ToolContext};

const CLOSE_STDOUT: &str = include_str!("../../tests/fixtures/close_stdout.sh");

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
            sandbox: None,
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
            sandbox: None,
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
    let task_id = display_field(&started, "task_id");
    let output_path = display_field(&started, "output_path");

    let output = execute_output(&ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
        .await
        .expect("wait for timeout");
    fs::remove_file(output_path).expect("remove background log");

    assert!(
        output
            .content
            .contains("status: failed (timed out after 1s)")
    );
    assert!(output.content.contains("stdout:\nearly\n"));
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
