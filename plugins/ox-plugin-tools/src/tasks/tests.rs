use std::fs;
use std::sync::Arc;

use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use serde_json::json;
use tempfile::tempdir;

use super::runner::drain_pending_utf8;
use super::tools::format_task_output;
use super::*;
use crate::bash;
use crate::test_support::display_field;
use crate::{DisplayBlock, MAX_OUTPUT_BYTES, SandboxRuntime, ToolContext};

const CLOSE_STDOUT: &str = include_str!("../../tests/fixtures/close_stdout.sh");

#[test]
fn tail_ring_buffer_retains_latest_bytes_and_marks_truncation() {
    let mut exact = TailRingBuffer::new(4, false);
    exact.push(b"1234");
    assert!(!exact.truncated);
    assert_eq!(exact.to_lossy_string(), "1234");

    let mut ring = TailRingBuffer::new(8, false);
    ring.push(b"1234");
    assert!(!ring.truncated);
    assert_eq!(ring.to_lossy_string(), "1234");

    ring.push(b"567890");
    assert!(ring.truncated);
    assert_eq!(ring.to_lossy_string(), "34567890");

    ring.push(b"0123456789ab");
    assert!(ring.truncated);
    assert_eq!(ring.to_lossy_string(), "456789ab");

    let mut utf8_ring = TailRingBuffer::new(4, false);
    utf8_ring.push("café!".as_bytes());
    assert!(utf8_ring.truncated);
    assert_eq!(utf8_ring.to_lossy_string(), "fé!");

    let mut split_ring = TailRingBuffer::new(2, false);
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

    let mut snapshot = TaskSnapshot {
        status: TaskRunStatus::Finished {
            state: TaskFinalState::Failed,
            exit_code: Some(1),
            summary: "exit 1".to_owned(),
            sandbox_hint: None,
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

    let TaskRunStatus::Finished { sandbox_hint, .. } = &mut snapshot.status else {
        unreachable!()
    };
    *sandbox_hint = Some("Command ran inside the sandbox.".to_owned());
    let sandbox_out = format_task_output("bash-1", &snapshot, None);
    assert!(sandbox_out.content.len() <= MAX_OUTPUT_BYTES);
    assert!(
        sandbox_out
            .content
            .ends_with("\n\n[sandbox: Command ran inside the sandbox.]"),
        "sandbox hint must survive truncation: {}",
        sandbox_out.content
    );
    assert_eq!(
        display_field(&sandbox_out, "sandbox"),
        "Command ran inside the sandbox."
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

#[tokio::test]
async fn background_task_surfaces_sandbox_denial_hint_only_for_sandboxed_permission_errors() {
    let dir = crate::test_support::bash_fixture_dir();
    let canonical_root = fs::canonicalize(dir.path()).expect("canonical root");
    let runtime = Arc::new(SandboxRuntime::new(
        SandboxSpec {
            workdir: canonical_root.clone(),
            writable_roots: vec![canonical_root],
            read_only_subpaths: Vec::new(),
            deny_read_paths: Vec::new(),
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        },
        None,
    ));
    let ctx = ToolContext::new(dir.path());

    let (denied_out, denied_log) = run_adopted_task(
        &ctx,
        "sh command.sh permission-denied",
        b"Permission ",
        Some(Arc::clone(&runtime)),
    )
    .await;
    assert!(
        denied_out
            .content
            .contains("[sandbox: Command ran inside the "),
        "expected sandbox hint in bash_output content: {}",
        denied_out.content
    );
    assert!(
        denied_out.content.contains("[sandbox].writable_paths"),
        "expected writable_paths guidance in bash_output: {}",
        denied_out.content
    );
    assert!(!denied_out.content.contains("Permission denied"));
    assert!(denied_log.contains("Permission denied"));
    let sandbox_field = display_field(&denied_out, "sandbox");
    assert!(sandbox_field.contains("[sandbox].writable_paths"));
    assert!(sandbox_field.contains("sandbox: false"));
    assert!(
        denied_log.contains("[sandbox: Command ran inside the "),
        "expected sandbox hint in background task log: {denied_log}"
    );

    for (command, seed, sandbox) in [
        ("sh command.sh stderr-failure", "", Some(runtime)),
        ("sh command.sh permission-denied", "Permission ", None),
    ] {
        let (out, log) = run_adopted_task(&ctx, command, seed.as_bytes(), sandbox).await;
        assert!(
            !out.content.contains("[sandbox:"),
            "{command}: unexpected hint"
        );
        assert!(!log.contains("[sandbox:"), "{command}: unexpected log hint");
        let has_sandbox_field = out.display.as_ref().is_some_and(|display| {
            display.blocks.iter().any(|block| {
                matches!(
                    block,
                    DisplayBlock::Fields { fields, .. }
                        if fields.iter().any(|field| field.key == "sandbox")
                )
            })
        });
        assert!(!has_sandbox_field, "{command}: unexpected sandbox field");
    }
}

async fn run_adopted_task(
    ctx: &ToolContext,
    command: &str,
    initial_stderr: &[u8],
    sandbox: Option<Arc<SandboxRuntime>>,
) -> (crate::ToolOutput, String) {
    let slot = ctx.tasks.reserve_slot().expect("reserve slot");
    let mut cmd = build_bash_command(command, &ctx.cwd, None, None).expect("build cmd");
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    let mut stderr_capture = StreamCapture::default();
    stderr_capture.bytes.extend_from_slice(initial_stderr);
    let started = ctx
        .tasks
        .adopt(
            slot,
            AdoptTaskRequest {
                command,
                description: None,
                timeout_secs: None,
                session_id: Some("session-adopted-1".to_owned()),
                agent_id: None,
                sandbox,
                notifications: None,
                child,
                stdout,
                stderr,
                stdout_capture: StreamCapture::default(),
                stderr_capture,
            },
        )
        .await
        .expect("adopt task");
    let output = execute_output(ctx, json!({ "task_id": started.task_id, "wait_secs": 5 }))
        .await
        .expect("read task output");
    assert!(output.content.contains("status: failed"), "{command}");
    let log = fs::read_to_string(&started.output_path).expect("read task log");
    _ = fs::remove_file(&started.output_path);
    (output, log)
}

#[tokio::test]
async fn adopt_propagates_foreground_denial_detector_across_eviction_and_split_boundary() {
    let dir = crate::test_support::bash_fixture_dir();
    let canonical_root = fs::canonicalize(dir.path()).expect("canonical root");
    let runtime = Arc::new(SandboxRuntime::new(
        SandboxSpec {
            workdir: canonical_root.clone(),
            writable_roots: vec![canonical_root],
            read_only_subpaths: Vec::new(),
            deny_read_paths: Vec::new(),
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        },
        None,
    ));
    let ctx = ToolContext::new(dir.path());

    // Case 1: Pre-handoff denial already evicted past TAIL_BUFFER_BYTES before adopt().
    let mut evicted_detector = crate::sandbox::DenialDetector::default();
    evicted_detector.observe(b"Permission denied\n");
    evicted_detector.observe(&vec![b'x'; TAIL_BUFFER_BYTES + 1024]);
    let mut evicted_capture = StreamCapture::default();
    evicted_capture.bytes = vec![b'x'; 256];
    evicted_capture.denial = Some(evicted_detector);

    let (evicted_out, evicted_log) = run_adopted_task_with_capture(
        &ctx,
        "sh command.sh stderr-failure",
        evicted_capture,
        Some(Arc::clone(&runtime)),
    )
    .await;
    assert!(
        evicted_out
            .content
            .contains("[sandbox: Command ran inside the "),
        "evicted pre-handoff denial should propagate via detector: {}",
        evicted_out.content
    );
    assert!(evicted_log.contains("[sandbox: Command ran inside the "));

    // Case 2: Denial pattern split across the foreground / background handoff boundary.
    let mut split_detector = crate::sandbox::DenialDetector::default();
    split_detector.observe(b"Permission ");
    let mut split_capture = StreamCapture::default();
    split_capture.denial = Some(split_detector);

    let (split_out, split_log) = run_adopted_task_with_capture(
        &ctx,
        "printf 'denied\\n' >&2; exit 1",
        split_capture,
        Some(runtime),
    )
    .await;
    assert!(
        split_out
            .content
            .contains("[sandbox: Command ran inside the "),
        "pattern split across adopt() handoff should match via detector overlap: {}",
        split_out.content
    );
    assert!(split_log.contains("[sandbox: Command ran inside the "));
}

async fn run_adopted_task_with_capture(
    ctx: &ToolContext,
    command: &str,
    stderr_capture: StreamCapture,
    sandbox: Option<Arc<SandboxRuntime>>,
) -> (crate::ToolOutput, String) {
    let slot = ctx.tasks.reserve_slot().expect("reserve slot");
    let mut cmd = build_bash_command(command, &ctx.cwd, None, None).expect("build cmd");
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    let started = ctx
        .tasks
        .adopt(
            slot,
            AdoptTaskRequest {
                command,
                description: None,
                timeout_secs: None,
                session_id: None,
                agent_id: None,
                sandbox,
                notifications: None,
                child,
                stdout,
                stderr,
                stdout_capture: StreamCapture::default(),
                stderr_capture,
            },
        )
        .await
        .expect("adopt task");
    let output = execute_output(ctx, json!({ "task_id": started.task_id, "wait_secs": 5 }))
        .await
        .expect("read task output");
    assert!(output.content.contains("status: failed"), "{command}");
    let log = fs::read_to_string(&started.output_path).expect("read task log");
    _ = fs::remove_file(&started.output_path);
    (output, log)
}
