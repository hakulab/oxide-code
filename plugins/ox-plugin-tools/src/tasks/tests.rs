use std::fs;
use std::path::Path;
use std::sync::Arc;

use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use serde_json::json;
use tempfile::tempdir;

use super::runner::drain_pending_utf8;
use super::tools::{format_task_output, slice_tail_lines};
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
    assert!(store.get_entry("bash-1", TaskSessionFilter::Any).is_none());
}

#[tokio::test]
async fn adopt_with_cancelled_request_terminates_child_and_registers_no_task() {
    let dir = tempdir().expect("tempdir");
    let store = Arc::new(BackgroundTaskStore::new());
    let slot = store.reserve_slot().expect("reserve slot");
    let mut cmd = build_bash_command("printf ready; exec sleep 60", dir.path(), None, None)
        .expect("build cmd");
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
    let mut stdout = child.take_stdout().expect("stdout");
    let stderr = child.take_stderr();

    let mut ready = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(5), stdout.read_exact(&mut ready))
        .await
        .expect("child startup timed out")
        .expect("read ready");
    assert_eq!(&ready, b"ready");

    let cancel = CancellationToken::new();
    cancel.cancel();

    let err = store
        .adopt(
            slot,
            AdoptTaskRequest {
                command: "printf ready; exec sleep 60",
                description: None,
                timeout_secs: None,
                session_id: None,
                agent_id: None,
                sandbox: None,
                notifications: None,
                cancel,
                child,
                stdout: None,
                stderr,
                stdout_capture: StreamCapture::default(),
                stderr_capture: StreamCapture::default(),
            },
        )
        .await
        .expect_err("reject cancelled adopt");

    assert!(matches!(err, ToolError::Cancelled));
    assert!(store.get_entry("bash-1", TaskSessionFilter::Any).is_none());

    let mut eof = Vec::new();
    let n = tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut eof))
        .await
        .expect("terminated child should close stdout")
        .expect("read eof");
    assert_eq!(n, 0);
}

#[tokio::test]
async fn cancelling_parent_token_after_adopt_terminates_adopted_task() {
    let dir = tempdir().expect("tempdir");
    let ctx = ToolContext::new(dir.path());
    let slot = ctx.tasks.reserve_slot().expect("reserve slot");
    let mut cmd = build_bash_command("printf ready; exec sleep 60", dir.path(), None, None)
        .expect("build cmd");
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    let parent_cancel = CancellationToken::new();

    let started = ctx
        .tasks
        .adopt(
            slot,
            AdoptTaskRequest {
                command: "printf ready; exec sleep 60",
                description: None,
                timeout_secs: None,
                session_id: None,
                agent_id: None,
                sandbox: None,
                notifications: None,
                cancel: parent_cancel.child_token(),
                child,
                stdout,
                stderr,
                stdout_capture: StreamCapture::default(),
                stderr_capture: StreamCapture::default(),
            },
        )
        .await
        .expect("adopt live process");

    parent_cancel.cancel();

    let output = execute_output(&ctx, json!({ "task_id": started.task_id, "wait_secs": 5 }))
        .await
        .expect("read cancelled task output");
    assert!(
        output.content.contains("status: cancelled"),
        "expected cancelled status, got: {}",
        output.content
    );
    _ = fs::remove_file(&started.output_path);
}

#[test]
fn default_task_store_allows_unbounded_concurrent_slots() {
    let store = BackgroundTaskStore::new();
    let mut slots = Vec::new();
    for _ in 0..32 {
        slots.push(store.reserve_slot().expect("unbounded slot reservation"));
    }
    drop(slots);
}

#[tokio::test]
async fn stopping_task_after_stdout_closes_frees_a_slot_at_capacity() {
    const TEST_CAP: usize = 3;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(BackgroundTaskStore::new());
    store.set_max_concurrent_tasks(Some(TEST_CAP));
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
    for _ in 0..TEST_CAP {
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
    let outcome = store
        .cancel_task(&first.task_id, TaskSessionFilter::Any)
        .await;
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
async fn bash_output_and_bash_stop_isolate_tasks_by_session() {
    let dir = tempdir().expect("tempdir");
    let shared_store = Arc::new(BackgroundTaskStore::new());
    let mut session_a = ToolContext::new(dir.path()).with_session_id("session-a");
    session_a.tasks = Arc::clone(&shared_store);
    let mut session_b = ToolContext::new(dir.path()).with_session_id("session-b");
    session_b.tasks = Arc::clone(&shared_store);
    let mut no_session = ToolContext::new(dir.path());
    no_session.tasks = Arc::clone(&shared_store);

    let started = bash::execute(
        &session_a,
        json!({
            "command": CLOSE_STDOUT,
            "run_in_background": true
        }),
    )
    .await
    .expect("start background bash in session-a");
    let task_id = display_field(&started, "task_id").to_owned();
    let output_path = display_field(&started, "output_path").to_owned();
    let expected_err = format!("unknown background task: {task_id}");

    for (label, other_ctx) in [
        ("different_session", &session_b),
        ("no_session", &no_session),
    ] {
        let out_err = execute_output(other_ctx, json!({ "task_id": task_id }))
            .await
            .expect_err(label);
        assert!(
            matches!(out_err, ToolError::PreconditionFailed(ref msg) if msg == &expected_err),
            "case `{label}`: expected unknown task error from bash_output, got {out_err:?}"
        );

        let stop_err = execute_stop(other_ctx, json!({ "task_id": task_id }))
            .await
            .expect_err(label);
        assert!(
            matches!(stop_err, ToolError::PreconditionFailed(ref msg) if msg == &expected_err),
            "case `{label}`: expected unknown task error from bash_stop, got {stop_err:?}"
        );
    }

    assert_eq!(
        shared_store
            .cancel_task(&task_id, TaskSessionFilter::Exact(Some("session-b")))
            .await,
        CancelTaskOutcome::NotFound
    );

    let own_out = execute_output(&session_a, json!({ "task_id": task_id }))
        .await
        .expect("same-session bash_output succeeds");
    assert!(own_out.content.contains("status: running"));

    let stopped = execute_stop(&session_a, json!({ "task_id": task_id }))
        .await
        .expect("same-session bash_stop succeeds");
    assert!(stopped.content.contains("Stopped background task"));

    let host_started = bash::execute(
        &session_a,
        json!({
            "command": CLOSE_STDOUT,
            "run_in_background": true
        }),
    )
    .await
    .expect("start second background bash in session-a");
    let host_task_id = display_field(&host_started, "task_id").to_owned();
    let host_output_path = display_field(&host_started, "output_path").to_owned();

    assert_eq!(
        shared_store
            .cancel_task(&host_task_id, TaskSessionFilter::Any)
            .await,
        CancelTaskOutcome::Cancelled
    );

    _ = fs::remove_file(output_path);
    _ = fs::remove_file(host_output_path);
}

#[test]
fn slice_tail_lines_handles_trailing_newlines_and_boundaries() {
    let cases = [
        ("none", "a\nb\nc\n", None, ("a\nb\nc\n", false)),
        ("empty", "", Some(1), ("", false)),
        ("single_trailing_nl", "a\n", Some(1), ("a\n", false)),
        ("single_no_nl", "a", Some(1), ("a", false)),
        ("trailing_nl_last_1", "a\nb\nc\n", Some(1), ("c\n", true)),
        ("trailing_nl_last_2", "a\nb\nc\n", Some(2), ("b\nc\n", true)),
        (
            "trailing_nl_exact",
            "a\nb\nc\n",
            Some(3),
            ("a\nb\nc\n", false),
        ),
        (
            "trailing_nl_over",
            "a\nb\nc\n",
            Some(5),
            ("a\nb\nc\n", false),
        ),
        ("no_nl_last_1", "a\nb\nc", Some(1), ("c", true)),
        ("no_nl_last_2", "a\nb\nc", Some(2), ("b\nc", true)),
        ("no_nl_exact", "a\nb\nc", Some(3), ("a\nb\nc", false)),
        ("blank_trailing_line", "a\nb\n\n", Some(1), ("\n", true)),
        ("blank_trailing_2", "a\nb\n\n", Some(2), ("b\n\n", true)),
        ("blank_middle_line", "a\n\nb", Some(2), ("\nb", true)),
    ];

    for (label, text, limit, expected) in cases {
        assert_eq!(slice_tail_lines(text, limit), expected, "case `{label}`");
    }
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

    if let Some(entry) = inspect_ctx
        .tasks
        .get_entry(&task_id, TaskSessionFilter::Any)
    {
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
    let ctx = ToolContext::new(dir.path()).with_session_id("session-adopted-1");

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

#[tokio::test]
async fn adopt_propagates_evicted_foreground_denial_detector() {
    let dir = crate::test_support::bash_fixture_dir();
    let runtime = sample_sandbox_runtime(dir.path());
    let ctx = ToolContext::new(dir.path());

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
        Some(runtime),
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
}

#[tokio::test]
async fn adopt_propagates_denial_pattern_split_across_handoff_boundary() {
    let dir = crate::test_support::bash_fixture_dir();
    let runtime = sample_sandbox_runtime(dir.path());
    let ctx = ToolContext::new(dir.path());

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

fn sample_sandbox_runtime(root: &Path) -> Arc<SandboxRuntime> {
    let canonical_root = fs::canonicalize(root).expect("canonical root");
    Arc::new(SandboxRuntime::new(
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
    ))
}

async fn run_adopted_task(
    ctx: &ToolContext,
    command: &str,
    initial_stderr: &[u8],
    sandbox: Option<Arc<SandboxRuntime>>,
) -> (crate::ToolOutput, String) {
    let mut stderr_capture = StreamCapture::default();
    stderr_capture.bytes.extend_from_slice(initial_stderr);
    run_adopted_task_with_capture(ctx, command, stderr_capture, sandbox).await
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
                session_id: ctx.session_id.clone(),
                agent_id: None,
                sandbox,
                notifications: None,
                cancel: ctx.cancel.child_token(),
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
