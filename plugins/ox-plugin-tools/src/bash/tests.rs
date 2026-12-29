use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indoc::indoc;
use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

use super::capture::{AbortReadersGuard, SpillFile};
use super::output::{build_tool_output, format_bounded_output};
use super::*;
use crate::test_support::{
    WaitForRelease, bash_fixture_dir, display_field, format_snapshot_matrix, format_tool_output,
    wait_for_release_command,
};
use crate::{
    DisplayBlock, MAX_OUTPUT_BYTES, SandboxRuntime, TRUNCATION_NOTICE, ToolContext, ToolError,
};

#[tokio::test]
async fn bash_spills_oversized_stdout_to_temp_file() {
    let dir = bash_fixture_dir();
    let ctx = ToolContext::new(dir.path());

    let out = execute(&ctx, json!({ "command": "sh command.sh large-stdout" }))
        .await
        .expect("oversized stdout");
    assert!(!out.is_error);
    assert!(out.content.contains(TRUNCATION_NOTICE));
    let spill_path = display_field(&out, "stdout log");
    assert!(out.content.contains(spill_path));
    let spilled = fs::read(spill_path).expect("read spill file");
    assert_eq!(spilled.len(), 80_000);
    fs::remove_file(spill_path).expect("remove spill file");
}

#[tokio::test]
async fn bash_spills_oversized_stderr_with_tail_truncation() {
    let dir = bash_fixture_dir();
    let ctx = ToolContext::new(dir.path());

    let out = execute(&ctx, json!({ "command": "sh command.sh large-stderr" }))
        .await
        .expect("oversized stderr");
    assert!(out.is_error);
    assert!(out.content.contains("... [stderr truncated]\n"));
    assert!(out.content.contains("TAIL_MARKER"));
    assert!(out.content.contains("[exit status: 1]"));
    let spill_path = display_field(&out, "stderr log");
    assert!(out.content.contains(spill_path));
    let spilled = fs::read(spill_path).expect("read spill file");
    assert_eq!(spilled.len(), 80_000 + "TAIL_MARKER".len());
    fs::remove_file(spill_path).expect("remove spill file");
}

#[test]
fn format_bounded_output_allocates_budget_and_appends_footers() {
    let cases = [
        (
            "fits_within_budget",
            "ok\n",
            "",
            false,
            Termination::Exited(0),
            None,
            64,
            "ok\n",
        ),
        (
            "stdout_head_truncated",
            "abcdefghij",
            "",
            false,
            Termination::Exited(0),
            Some("[spill]"),
            12,
            indoc! {"
                abcd
                ... [output truncated]
                [spill]"
            },
        ),
        (
            "stderr_tail_truncated",
            "",
            "prefix-TAIL",
            true,
            Termination::Exited(2),
            None,
            29,
            indoc! {"
                stderr:
                ... [stderr truncated]
                TAIL
                [exit status: 2]"
            },
        ),
        (
            "both_streams_preserve_short_stderr",
            "12345678901234567890",
            "err",
            false,
            Termination::Exited(1),
            None,
            50,
            indoc! {"
                stdout:
                1234567890123
                ... [output truncated]
                stderr:
                err
                [exit status: 1]"
            },
        ),
        (
            "signaled_unnamed",
            "",
            "",
            false,
            Termination::Signaled(30),
            None,
            64,
            "[terminated by signal 30]",
        ),
        (
            "signaled_unknown",
            "",
            "",
            false,
            Termination::Signaled(0),
            None,
            64,
            "[terminated by signal]",
        ),
    ];

    for (name, stdout, stderr, stderr_truncated, term, spill, max_bytes, expected) in cases {
        assert_eq!(
            format_bounded_output(
                stdout,
                stderr,
                stderr_truncated,
                term,
                spill,
                None,
                max_bytes,
            ),
            expected,
            "case `{name}`"
        );
    }
}

#[test]
fn format_bounded_output_preserves_sandbox_hint_after_status_under_truncation() {
    let actual = format_bounded_output(
        "12345678901234567890",
        "err",
        false,
        Termination::Exited(1),
        Some("[spill]"),
        Some("[sandbox: hint]"),
        70,
    );
    assert_eq!(
        actual,
        indoc! {"
            stdout:
            123456789
            ... [output truncated]
            stderr:
            err
            [spill]
            [exit status: 1]
            [sandbox: hint]"
        }
    );
}

#[tokio::test]
async fn bash_reports_signal_terminated_command() {
    let dir = bash_fixture_dir();
    let ctx = ToolContext::new(dir.path());

    let out = execute(&ctx, json!({ "command": "exec sh command.sh signal" }))
        .await
        .expect("signaled command");
    assert!(out.is_error);
    assert_eq!(out.content, "before\n[terminated by signal 9 (SIGKILL)]");
}

#[tokio::test]
async fn bash_preserves_early_closed_stream_output_on_timeout() {
    let dir = bash_fixture_dir();
    let ctx = ToolContext::new(dir.path());

    let timed_out = execute(
        &ctx,
        json!({
            "command": include_str!("../../tests/fixtures/close_stdout.sh"),
            "timeout_secs": 1
        }),
    )
    .await
    .expect("timed out with early-closed stdout");
    assert!(timed_out.is_error);
    assert_eq!(
        timed_out.content,
        indoc! {"
            stdout:
            early

            stderr:
            ready
            [timed out after 1s]"
        }
    );
}

#[tokio::test]
async fn bash_handles_timeout_and_pre_cancellation() {
    let dir = bash_fixture_dir();
    let ctx = ToolContext::new(dir.path());

    let timed_out = execute(&ctx, json!({ "command": "sleep 10", "timeout_secs": 1 }))
        .await
        .expect("timed out");
    assert!(timed_out.is_error);
    assert!(timed_out.content.contains("[timed out after 1s]"));

    let cancel = CancellationToken::new();
    cancel.cancel();
    let pre_cancelled = execute(
        &ctx.clone().with_cancel(cancel),
        json!({ "command": "sh command.sh stdout" }),
    )
    .await
    .expect("pre-cancelled");
    assert!(pre_cancelled.is_error);
    assert_eq!(pre_cancelled.content, "[cancelled]");
}

#[tokio::test]
async fn abort_readers_guard_aborts_readers_when_dropped_armed_and_preserves_when_disarmed() {
    let h1 = tokio::spawn(std::future::pending::<()>());
    let h2 = tokio::spawn(std::future::pending::<()>());
    {
        let _guard = AbortReadersGuard::new(h1.abort_handle(), h2.abort_handle());
    }
    let (stdout, stderr) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(h1, h2) })
            .await
            .expect("both readers must terminate when the guard drops");
    assert!(stdout.expect_err("stdout aborted").is_cancelled());
    assert!(stderr.expect_err("stderr aborted").is_cancelled());

    let (tx1, rx1) = tokio::sync::oneshot::channel::<()>();
    let (tx2, rx2) = tokio::sync::oneshot::channel::<()>();
    let h3 = tokio::spawn(async move { _ = rx1.await });
    let h4 = tokio::spawn(async move { _ = rx2.await });
    {
        let mut guard = AbortReadersGuard::new(h3.abort_handle(), h4.abort_handle());
        guard.disarm();
    }
    _ = tx1.send(());
    _ = tx2.send(());
    h3.await.expect("h3 completed after disarm");
    h4.await.expect("h4 completed after disarm");
}

#[test]
fn cancelled_bash_drops_spill_files_instead_of_leaking() {
    let tmp = tempfile::Builder::new()
        .prefix("ox-bash-")
        .suffix(".log")
        .tempfile()
        .expect("create spill tempfile");
    let spill_path = tmp.path().to_path_buf();
    assert!(spill_path.exists());

    let stdout_capture = StreamCapture {
        bytes: b"partial output\n".to_vec(),
        truncated: true,
        spill: Some(SpillFile {
            path: tmp.into_temp_path(),
            capped: false,
        }),
        denial: None,
    };

    let output = build_tool_output(
        "long-running",
        stdout_capture,
        StreamCapture::default(),
        Termination::Cancelled,
        None,
    );
    assert!(output.is_error);
    assert!(!spill_path.exists(), "cancelled spill file must be deleted");
    assert_eq!(output.content, "partial output\n[cancelled]");
}

#[tokio::test]
async fn bash_rejects_invalid_args() {
    let dir = tempdir().expect("tempdir");
    let ctx = ToolContext::new(dir.path());

    let cases = [
        (
            "zero timeout",
            json!({ "command": "echo hi", "timeout_secs": 0 }),
        ),
        ("missing command", json!({})),
        (
            "unknown field",
            json!({ "command": "echo hi", "extra": true }),
        ),
    ];
    for (label, args) in cases {
        let err = execute(&ctx, args).await.expect_err(label);
        assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
    }
}

#[tokio::test]
async fn bash_contract_snapshot() {
    let dir = bash_fixture_dir();
    let ctx = ToolContext::new(dir.path());

    let stdout_only = execute(&ctx, json!({ "command": "sh command.sh stdout" }))
        .await
        .expect("stdout only");

    let stdout_stderr_nonzero = execute(&ctx, json!({ "command": "sh command.sh mixed-failure" }))
        .await
        .expect("stdout stderr nonzero");

    let stderr_only_nonzero = execute(&ctx, json!({ "command": "sh command.sh stderr-failure" }))
        .await
        .expect("stderr only nonzero");

    insta::assert_snapshot!(format_snapshot_matrix([
        ("stdout_only", format_tool_output(&stdout_only)),
        (
            "stdout_stderr_nonzero",
            format_tool_output(&stdout_stderr_nonzero),
        ),
        (
            "stderr_only_nonzero",
            format_tool_output(&stderr_only_nonzero),
        ),
    ]));
}

#[tokio::test]
async fn bash_exposes_ox_session_id_only_when_present() {
    let dir = bash_fixture_dir();
    let cmd = json!({ "command": "sh command.sh session" });

    let with_session = execute(
        &ToolContext::new(dir.path()).with_session_id("session-42"),
        cmd.clone(),
    )
    .await
    .expect("bash with session_id");
    assert!(!with_session.is_error);
    assert_eq!(with_session.content, "session-42");

    let without_session = execute(&ToolContext::new(dir.path()), cmd)
        .await
        .expect("bash without session_id");
    assert!(!without_session.is_error);
    assert_eq!(without_session.content, "unset");

    let bg_ctx = ToolContext::new(dir.path()).with_session_id("session-42");
    let started = execute(
        &bg_ctx,
        json!({
            "command": "sh command.sh session",
            "run_in_background": true
        }),
    )
    .await
    .expect("background bash with session_id");
    assert!(!started.is_error);
    let task_id = display_field(&started, "task_id");
    let output_path = display_field(&started, "output_path");
    let bg_output =
        crate::tasks::execute_output(&bg_ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
            .await
            .expect("wait for background bash");
    fs::remove_file(output_path).expect("remove background log");
    assert!(!bg_output.is_error);
    assert!(
        bg_output.content.contains("session-42"),
        "expected OX_SESSION_ID in background output, got: {}",
        bg_output.content
    );
}

#[tokio::test]
async fn bash_manual_detach_adopts_running_process_and_preserves_buffered_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ready = dir.path().join("ready");
    let release = dir.path().join("release");
    let detach = CancellationToken::new();
    let ctx = ToolContext::new(dir.path()).with_detach(detach.clone());

    let ready_wait = ready.clone();
    let detach_trigger = detach.clone();
    tokio::spawn(async move {
        wait_for_marker(&ready_wait).await;
        detach_trigger.cancel();
    });

    let script = wait_for_release_command(
        &release,
        &WaitForRelease {
            before_stdout: Some("before-detach"),
            ready: Some(&ready),
            after_stdout: Some("after-detach"),
            ..WaitForRelease::default()
        },
    );
    let promoted = execute(&ctx, json!({ "command": script }))
        .await
        .expect("detached bash");

    assert!(!promoted.is_error, "unexpected error: {}", promoted.content);
    assert!(
        promoted
            .content
            .contains("Moved bash command to background task"),
        "unexpected content: {}",
        promoted.content
    );
    let task_id = display_field(&promoted, "task_id");
    let output_path = display_field(&promoted, "output_path");

    fs::write(&release, "go\n").expect("write release marker");
    let bg_output =
        crate::tasks::execute_output(&ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
            .await
            .expect("wait for adopted bash task");
    let log_contents = fs::read_to_string(output_path).expect("read adopted log");
    fs::remove_file(output_path).expect("remove adopted log");

    assert!(!bg_output.is_error);
    assert!(
        bg_output.content.contains("before-detach"),
        "missing pre-detach stdout: {}",
        bg_output.content
    );
    assert!(
        bg_output.content.contains("after-detach"),
        "missing post-detach stdout: {}",
        bg_output.content
    );
    assert!(log_contents.contains("before-detach"));
    assert!(log_contents.contains("after-detach"));
}

#[tokio::test]
async fn bash_manual_detach_adopts_stderr_and_spilled_stdout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ready = dir.path().join("ready");
    let release = dir.path().join("release");
    let payload = dir.path().join("payload.txt");
    let mut big = String::with_capacity(140 * 1024);
    big.push_str("SPILL_HEAD_MARKER\n");
    for _ in 0..2048 {
        big.push_str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n");
    }
    big.push_str("SPILL_TAIL_MARKER\n");
    fs::write(&payload, &big).expect("write payload");

    let detach = CancellationToken::new();
    let ctx = ToolContext::new(dir.path()).with_detach(detach.clone());

    let ready_wait = ready.clone();
    let detach_trigger = detach.clone();
    tokio::spawn(async move {
        wait_for_marker(&ready_wait).await;
        detach_trigger.cancel();
    });

    let script = wait_for_release_command(
        &release,
        &WaitForRelease {
            before_file: Some(&payload),
            before_stderr: Some("err-before"),
            ready: Some(&ready),
            after_stdout: Some("after-out"),
            after_stderr: Some("err-after"),
            ..WaitForRelease::default()
        },
    );
    let promoted = execute(&ctx, json!({ "command": script }))
        .await
        .expect("detached bash with spill + stderr");
    assert!(!promoted.is_error, "unexpected error: {}", promoted.content);
    let task_id = display_field(&promoted, "task_id");
    let output_path = display_field(&promoted, "output_path");

    fs::write(&release, "go\n").expect("write release marker");
    let bg_output =
        crate::tasks::execute_output(&ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
            .await
            .expect("wait for adopted bash task");
    let log_contents = fs::read_to_string(output_path).expect("read adopted log");
    fs::remove_file(output_path).expect("remove adopted log");

    assert!(!bg_output.is_error);
    assert!(log_contents.contains("SPILL_HEAD_MARKER"));
    assert!(log_contents.contains("SPILL_TAIL_MARKER"));
    assert!(log_contents.contains("after-out"));
    assert!(log_contents.contains("err-before"));
    assert!(log_contents.contains("err-after"));
    assert!(bg_output.content.contains("after-out"));
    assert!(bg_output.content.contains("err-before"));
    assert!(bg_output.content.contains("err-after"));
}

#[tokio::test]
async fn bash_default_timeout_auto_promotes_while_explicit_timeout_hard_kills() {
    let dir = tempfile::tempdir().expect("tempdir");
    let release = dir.path().join("release");
    let ctx = ToolContext::new(dir.path());

    let script = wait_for_release_command(
        &release,
        &WaitForRelease {
            before_stdout: Some("early"),
            after_stdout: Some("late"),
            ..WaitForRelease::default()
        },
    );
    let promoted = execute_with_default_timeout(
        &ctx,
        json!({ "command": script }),
        Duration::from_millis(80),
    )
    .await
    .expect("auto-promoted bash");

    assert!(!promoted.is_error, "unexpected error: {}", promoted.content);
    assert!(
        promoted.content.contains("moved to background task"),
        "expected auto-promote message, got: {}",
        promoted.content
    );
    let task_id = display_field(&promoted, "task_id");
    let output_path = display_field(&promoted, "output_path");

    fs::write(&release, "go\n").expect("write release marker");
    let bg_output =
        crate::tasks::execute_output(&ctx, json!({ "task_id": task_id, "wait_secs": 5 }))
            .await
            .expect("wait for auto-promoted bash task");
    fs::remove_file(output_path).expect("remove auto-promoted log");

    assert!(!bg_output.is_error);
    assert!(bg_output.content.contains("early"));
    assert!(bg_output.content.contains("late"));

    let timed_out = execute(
        &ctx,
        json!({
            "command": "sleep 5",
            "timeout_secs": 1
        }),
    )
    .await
    .expect("explicit timeout bash");
    assert!(timed_out.is_error);
    assert!(
        timed_out.content.contains("timed out after 1s"),
        "expected hard timeout error, got: {}",
        timed_out.content
    );
}

#[tokio::test]
async fn bash_default_timeout_hard_kills_when_background_slots_exhausted() {
    const TEST_CAP: usize = 2;

    let dir = tempfile::tempdir().expect("tempdir");
    let ctx = ToolContext::new(dir.path());
    ctx.tasks.set_max_concurrent_tasks(Some(TEST_CAP));
    let mut slots = Vec::new();
    for _ in 0..TEST_CAP {
        slots.push(ctx.tasks.reserve_slot().expect("reserve background slot"));
    }

    let timed_out = execute_with_default_timeout(
        &ctx,
        json!({ "command": "sleep 5" }),
        Duration::from_millis(80),
    )
    .await
    .expect("hard-killed when slots full");

    drop(slots);
    assert!(timed_out.is_error);
    assert!(
        timed_out.content.contains("timed out after"),
        "expected hard timeout fallback, got: {}",
        timed_out.content
    );
}

#[test]
fn build_tool_output_attaches_sandbox_hint_only_for_failed_sandboxed_permission_errors() {
    let runtime = SandboxRuntime::new(
        SandboxSpec {
            workdir: PathBuf::from("/workspace"),
            writable_roots: vec![PathBuf::from("/workspace"), PathBuf::from("/tmp")],
            read_only_subpaths: Vec::new(),
            deny_read_paths: Vec::new(),
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        },
        None,
    );

    let failed = build_tool_output(
        "touch /outside/file",
        StreamCapture::default(),
        StreamCapture {
            bytes: b"touch: /outside/file: Operation not permitted\n".to_vec(),
            truncated: false,
            spill: None,
            denial: None,
        },
        Termination::Exited(1),
        Some(&runtime),
    );
    assert!(failed.is_error);
    assert!(
        failed.content.contains("[sandbox: Command ran inside the "),
        "expected sandbox footer in content: {}",
        failed.content
    );
    assert!(
        failed.content.contains("[sandbox].writable_paths"),
        "expected writable_paths guidance in content: {}",
        failed.content
    );
    let sandbox_field = display_field(&failed, "sandbox");
    assert!(sandbox_field.contains("[sandbox].writable_paths"));
    assert!(sandbox_field.contains("sandbox: false"));

    let truncated = build_tool_output(
        "noisy-write",
        StreamCapture {
            bytes: vec![b'a'; MAX_OUTPUT_BYTES + 128],
            truncated: true,
            spill: None,
            denial: None,
        },
        StreamCapture {
            bytes: b"Permission denied\n".to_vec(),
            truncated: false,
            spill: None,
            denial: None,
        },
        Termination::Exited(1),
        Some(&runtime),
    );
    assert!(
        truncated
            .content
            .ends_with(&format!("[sandbox: {sandbox_field}]")),
        "sandbox hint must survive MAX_OUTPUT_BYTES truncation: {}",
        truncated.content
    );

    let unsandboxed = build_tool_output(
        "touch /outside/file",
        StreamCapture::default(),
        StreamCapture {
            bytes: b"Permission denied\n".to_vec(),
            truncated: false,
            spill: None,
            denial: None,
        },
        Termination::Exited(1),
        None,
    );
    assert!(!unsandboxed.content.contains("[sandbox:"));
    assert!(
        !unsandboxed
            .display
            .as_ref()
            .expect("display")
            .blocks
            .iter()
            .any(|block| matches!(block, DisplayBlock::Fields { .. })),
        "unsandboxed failure must not add sandbox display field"
    );

    let succeeded = build_tool_output(
        "echo Permission denied",
        StreamCapture {
            bytes: b"Permission denied\n".to_vec(),
            truncated: false,
            spill: None,
            denial: None,
        },
        StreamCapture::default(),
        Termination::Exited(0),
        Some(&runtime),
    );
    assert!(!succeeded.is_error);
    assert!(!succeeded.content.contains("[sandbox:"));
}

#[tokio::test]
async fn foreground_readers_stream_denial_detector_past_tail_window() {
    let dir = bash_fixture_dir();
    let canonical_root = fs::canonicalize(dir.path()).expect("canonical root");
    let runtime = SandboxRuntime::new(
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
    );

    let mut cmd = build_bash_command(
        "printf 'Permission ' >&2; sh command.sh permission-denied",
        dir.path(),
        None,
        None,
    )
    .expect("build cmd");
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn child");
    let mut readers = super::capture::ForegroundReaders::spawn(&mut child, true);
    let status = readers.wait_for_exit(&mut child).await.expect("wait exit");
    let (stdout_capture, mut stderr_capture) = readers.take_captures().expect("take captures");
    assert!(
        stderr_capture.truncated,
        "fixture stderr should exceed MAX_OUTPUT_BYTES"
    );
    assert!(
        !String::from_utf8_lossy(&stderr_capture.bytes).contains("Permission denied"),
        "denial line should have rolled out of 64 KiB tail window"
    );
    // Drop spill file before build_tool_output so no temp log is left in /tmp.
    stderr_capture.spill = None;

    let output = build_tool_output(
        "sh command.sh permission-denied",
        stdout_capture,
        stderr_capture,
        Termination::from_exit_status(status),
        Some(&runtime),
    );
    assert!(output.is_error);
    assert!(
        output.content.contains("[sandbox: Command ran inside the "),
        "foreground streaming detector should preserve sandbox hint past 64 KiB: {}",
        output.content
    );
}

async fn wait_for_marker(path: &Path) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for marker {}", path.display()));
}
