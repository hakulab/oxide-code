use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{
    NoopHostCallback, PluginClient, PluginError, ToolCallOptions, register_plugin_tools,
};
use ox_core::test_support::{
    GrandchildMode, assert_process_exits, grandchild_command, wait_for_pid_file,
};
use ox_core::tools::{ToolOutput, ToolRegistry};
use ox_jsonrpc::{
    INVALID_PARAMS, METHOD_NOT_FOUND, Notification, PARSE_ERROR, Request, Response, read_line,
    write_message,
};
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_protocol::plugin::{
    METHOD_TASK_CANCEL, METHOD_TASK_DETACH, METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT,
    METHOD_TASK_STARTED, TaskCancelResult, TaskDetachResult, TaskFinalState, TaskFinishedParams,
    TaskOutputParams, TaskOutputStream, TaskStartedParams, ToolCallResult,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufRead, AsyncWriteExt as _, BufReader};
use tokio_util::sync::CancellationToken;

use super::serve;
use crate::test_support::{
    WaitForRelease, bash_fixture_dir, cleanup_file_changes, wait_for_release_command,
};

#[tokio::test]
async fn initialize_round_trip_and_cross_call_file_tracker_with_per_request_cwd() {
    let (client, server_task) = connect_client().await;

    assert_manifest_contract(&client.manifest());

    let dir_a = tempdir().expect("dir_a");
    let dir_b = tempdir().expect("dir_b");
    fs::write(dir_a.path().join("note.txt"), "hello world\n").expect("write note");
    fs::write(dir_b.path().join("other.txt"), "from b\n").expect("write other");

    let pre_edit = client
        .call_tool(
            "edit",
            json!({
                "path": "note.txt",
                "edits": [{ "old_text": "world", "new_text": "rust" }]
            }),
            ToolCallOptions::default().with_cwd(dir_a.path()),
        )
        .await
        .expect("edit call");
    assert!(pre_edit.is_error);
    assert!(pre_edit.content.contains("must be read"));

    let read_a = client
        .call_tool(
            "read",
            json!({ "path": "note.txt" }),
            ToolCallOptions::default().with_cwd(dir_a.path()),
        )
        .await
        .expect("read dir_a");
    assert!(!read_a.is_error);
    assert_eq!(read_a.content, "1\thello world");

    let edit_a = client
        .call_tool(
            "edit",
            json!({
                "path": "note.txt",
                "edits": [{ "old_text": "world", "new_text": "rust" }]
            }),
            ToolCallOptions::default().with_cwd(dir_a.path()),
        )
        .await
        .expect("edit dir_a");
    cleanup_file_changes(&edit_a.file_changes);
    assert!(!edit_a.is_error);
    assert_eq!(
        fs::read_to_string(dir_a.path().join("note.txt")).expect("read edited"),
        "hello rust\n"
    );

    let read_b = client
        .call_tool(
            "read",
            json!({ "path": "other.txt" }),
            ToolCallOptions::default().with_cwd(dir_b.path()),
        )
        .await
        .expect("read dir_b");
    assert!(!read_b.is_error);
    assert_eq!(read_b.content, "1\tfrom b");

    let glob_a = client
        .call_tool(
            "glob",
            json!({ "pattern": "*.txt" }),
            ToolCallOptions::default().with_cwd(dir_a.path()),
        )
        .await
        .expect("glob dir_a");
    assert!(!glob_a.is_error);
    assert_eq!(glob_a.content, "note.txt");

    let grep_a = client
        .call_tool(
            "grep",
            json!({ "pattern": "rust" }),
            ToolCallOptions::default().with_cwd(dir_a.path()),
        )
        .await
        .expect("grep dir_a");
    assert!(!grep_a.is_error);
    assert_eq!(grep_a.content, "note.txt:1:hello rust");

    let err = client
        .call_tool("nonexistent", json!({}), ToolCallOptions::default())
        .await
        .expect_err("unknown tool");
    assert!(matches!(
        err,
        PluginError::Rpc {
            code: INVALID_PARAMS,
            ..
        }
    ));

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn reading_a_file_only_authorizes_changes_in_the_same_session() {
    let (client, server_task) = connect_client().await;
    let dir = tempdir().expect("tempdir");
    let file = dir.path().join("shared.txt");
    fs::write(&file, "initial\n").expect("write shared");
    let options = ToolCallOptions::default().with_cwd(dir.path());
    let session_a = options.with_session_id("session-a");
    let session_b = options.with_session_id("session-b");

    let read_a = client
        .call_tool("read", json!({ "path": "shared.txt" }), session_a)
        .await
        .expect("read in session-a");
    assert!(!read_a.is_error);

    let overwrite = json!({ "path": "shared.txt", "content": "replaced\n" });
    for other in [session_b, options] {
        let result = client
            .call_tool("write", overwrite.clone(), other)
            .await
            .expect("write call");
        assert!(
            result.is_error && result.content.contains("must be read"),
            "unexpected write result for {:?}: {result:?}",
            other.session_id
        );
    }
    assert_eq!(fs::read_to_string(&file).expect("read"), "initial\n");

    let read_b = client
        .call_tool("read", json!({ "path": "shared.txt" }), session_b)
        .await
        .expect("read in session-b");
    assert!(!read_b.is_error);

    let edit = client
        .call_tool(
            "edit",
            json!({
                "path": "shared.txt",
                "edits": [{ "old_text": "initial", "new_text": "updated" }]
            }),
            session_a,
        )
        .await
        .expect("edit in session-a");
    cleanup_file_changes(&edit.file_changes);
    assert!(!edit.is_error);

    let stale = client
        .call_tool("write", overwrite.clone(), session_b)
        .await
        .expect("write after another session's edit");
    assert!(stale.is_error && stale.content.contains("modified"));
    assert_eq!(fs::read_to_string(&file).expect("read"), "updated\n");

    let write = client
        .call_tool("write", overwrite, session_a)
        .await
        .expect("write after edit in session-a");
    cleanup_file_changes(&write.file_changes);
    assert!(!write.is_error);
    assert_eq!(fs::read_to_string(&file).expect("read"), "replaced\n");

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn concurrent_read_completes_during_slow_bash_and_cancel_reaps_sigterm_trapping_grandchild() {
    let (client, server_task) = connect_client().await;
    let client = Arc::new(client);

    let dir = bash_fixture_dir();
    fs::write(dir.path().join("fast.txt"), "quick\n").expect("write fast");
    let trapped_pid_file = dir.path().join("trapped.pid");

    let script = grandchild_command(&trapped_pid_file, GrandchildMode::Trapped);

    let cancel = CancellationToken::new();
    let bash_client = Arc::clone(&client);
    let bash_cwd = dir.path().to_path_buf();
    let bash_cancel = cancel.clone();
    let bash_task = tokio::spawn(async move {
        bash_client
            .call_tool(
                "bash",
                json!({ "command": script }),
                ToolCallOptions::default()
                    .with_cwd(&bash_cwd)
                    .with_cancel(&bash_cancel),
            )
            .await
    });

    let trapped_pid = wait_for_pid_file(&trapped_pid_file).await;

    let fast_read = tokio::time::timeout(
        Duration::from_secs(2),
        client.call_tool(
            "read",
            json!({ "path": "fast.txt" }),
            ToolCallOptions::default().with_cwd(dir.path()),
        ),
    )
    .await
    .expect("read should not block on slow bash")
    .expect("read ok");
    assert_eq!(fast_read.content, "1\tquick");

    cancel.cancel();
    let bash_err = bash_task
        .await
        .expect("join bash")
        .expect_err("bash should be cancelled");
    assert!(matches!(bash_err, PluginError::Cancelled));
    assert_process_exits(
        trapped_pid,
        "$/cancelRequest should kill SIGTERM-ignoring grandchild",
    )
    .await;

    let follow_up = client
        .call_tool(
            "bash",
            json!({ "command": "printf 'still-alive'" }),
            ToolCallOptions::default().with_cwd(dir.path()),
        )
        .await
        .expect("follow-up bash");
    assert!(!follow_up.is_error);
    assert_eq!(follow_up.content, "still-alive");

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn failed_search_calls_attach_summary_only_display() {
    let (client, server_task) = connect_client().await;
    let dir = tempdir().expect("tempdir");
    let options = ToolCallOptions::default().with_cwd(dir.path());

    let cases = [
        (
            "grep_pattern_and_path",
            "grep",
            json!({ "pattern": "needle", "path": "missing/dir" }),
            "I/O error: missing/dir: ",
            Some("needle in missing/dir"),
        ),
        (
            "glob_pattern_and_path",
            "glob",
            json!({ "pattern": "*.rs", "path": "missing/dir" }),
            "I/O error: missing/dir: ",
            Some("*.rs in missing/dir"),
        ),
        (
            "grep_pattern_equals_path",
            "grep",
            json!({ "pattern": "missing/file.rs", "path": "missing/file.rs" }),
            "I/O error: missing/file.rs: ",
            Some("missing/file.rs in missing/file.rs"),
        ),
        (
            "grep_pattern_ends_with_in_path",
            "grep",
            json!({ "pattern": "foo in missing/dir", "path": "missing/dir" }),
            "I/O error: missing/dir: ",
            Some("foo in missing/dir in missing/dir"),
        ),
        (
            "grep_dot_path",
            "grep",
            json!({ "pattern": "[unclosed", "path": "." }),
            "invalid arguments: ",
            Some("[unclosed"),
        ),
        (
            "grep_dot_slash_path",
            "grep",
            json!({ "pattern": "[unclosed", "path": "./" }),
            "invalid arguments: ",
            Some("[unclosed"),
        ),
        (
            "grep_omitted_path",
            "grep",
            json!({ "pattern": "[unclosed" }),
            "invalid arguments: ",
            Some("[unclosed"),
        ),
        (
            "grep_blank_path",
            "grep",
            json!({ "pattern": "needle", "path": "   " }),
            "invalid arguments: ",
            Some("needle"),
        ),
        (
            "grep_padded_dot_path",
            "grep",
            json!({ "pattern": "needle", "path": " . " }),
            "I/O error:  . : ",
            Some("needle in ."),
        ),
        (
            "grep_blank_pattern",
            "grep",
            json!({ "pattern": "   ", "path": "missing/dir" }),
            "I/O error: missing/dir: ",
            None,
        ),
        (
            "read_missing_file",
            "read",
            json!({ "path": "missing/file.rs" }),
            "I/O error: missing/file.rs: ",
            None,
        ),
    ];

    for (label, tool_name, args, expected_content_prefix, expected_summary) in cases {
        let result = client
            .call_tool(tool_name, args, options)
            .await
            .unwrap_or_else(|err| panic!("case `{label}`: tool/call failed: {err:?}"));

        assert_error_tool_result(label, result, expected_content_prefix, expected_summary);
    }

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn wire_protocol_returns_standard_rpc_errors() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let mut client_lines = BufReader::new(client_read);

    let server_task = tokio::spawn(serve(server_read, server_write));

    client_write
        .write_all(b"not-json\n")
        .await
        .expect("write bad json");
    let parse_err: Response = serde_json::from_str(
        &read_line(&mut client_lines)
            .await
            .expect("read")
            .expect("line"),
    )
    .expect("parse resp");
    assert_eq!(parse_err.error.as_ref().map(|e| e.code), Some(PARSE_ERROR));

    let cases = [
        (
            "unknown_method",
            Request::new("req-unknown", "unknown/method", json!({})),
            METHOD_NOT_FOUND,
        ),
        (
            "invalid_tool_call_params",
            Request::new("req-bad-params", "tool/call", json!({ "wrong": true })),
            INVALID_PARAMS,
        ),
        (
            "invalid_task_cancel_params",
            Request::new("req-bad-cancel", METHOD_TASK_CANCEL, json!({})),
            INVALID_PARAMS,
        ),
    ];

    for (name, req, expected_code) in cases {
        write_message(&mut client_write, &req)
            .await
            .expect("write request");
        let resp: Response = serde_json::from_str(
            &read_line(&mut client_lines)
                .await
                .expect("read")
                .expect("line"),
        )
        .expect("parse resp");
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(expected_code),
            "case `{name}`"
        );
    }

    drop(client_lines);
    drop(client_write);
    server_task.await.expect("join").expect("server eof ok");
}

#[tokio::test]
async fn background_bash_emits_task_notifications_writes_output_path_and_reads_via_bash_output() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let mut client_lines = BufReader::new(client_read);
    let server_task = tokio::spawn(serve(server_read, server_write));

    let dir = bash_fixture_dir();
    write_message(
        &mut client_write,
        &Request::new(
            "req-bg",
            "tool/call",
            json!({
                "name": "bash",
                "arguments": {
                    "command": "sh command.sh streams",
                    "run_in_background": true,
                    "description": "emit sample streams"
                },
                "cwd": dir.path(),
                "session_id": "session-bg-1",
                "agent_id": "root",
            }),
        ),
    )
    .await
    .expect("write background bash");

    let run = collect_background_run(&mut client_lines, "req-bg").await;
    assert!(!run.call_result.is_error);
    assert!(run.call_result.content.contains(&run.started.task_id));
    assert_eq!(run.started.kind, "bash");
    assert_eq!(run.started.label, "emit sample streams");
    assert_eq!(
        run.started.description.as_deref(),
        Some("emit sample streams")
    );
    assert_eq!(run.started.session_id.as_deref(), Some("session-bg-1"));
    assert_eq!(run.started.agent_id.as_deref(), Some("root"));
    let output_path = run.started.output_path.expect("output_path present");
    assert!(
        run.call_result
            .content
            .contains(&output_path.display().to_string())
    );
    assert_eq!(run.stdout, "line1\nline2\n");
    assert_eq!(run.stderr, "err1\n");
    assert_ne!(run.output_session_ids.len(), 0);
    assert!(
        run.output_session_ids
            .iter()
            .all(|session_id| session_id.as_deref() == Some("session-bg-1"))
    );
    assert_eq!(run.finished.task_id, run.started.task_id);
    assert_eq!(run.finished.session_id.as_deref(), Some("session-bg-1"));
    assert_eq!(run.finished.state, TaskFinalState::Completed);
    assert_eq!(run.finished.exit_code, Some(0));

    let log_contents = fs::read_to_string(&output_path).expect("read output_path log");
    assert!(log_contents.contains("line1\nline2\n"));
    assert!(log_contents.contains("err1\n"));

    write_message(
        &mut client_write,
        &Request::new(
            "req-out",
            "tool/call",
            json!({
                "name": "bash_output",
                "arguments": { "task_id": run.started.task_id, "tail_lines": 1 },
                "cwd": dir.path(),
                "session_id": "session-bg-1",
            }),
        ),
    )
    .await
    .expect("write bash_output");

    let WireFrame::Response(out_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected response to bash_output");
    };
    let out_result: ToolCallResult =
        serde_json::from_value(out_resp.into_result().expect("bash_output ok"))
            .expect("parse bash_output result");
    assert!(!out_result.is_error);
    assert!(out_result.content.contains("status: completed (exit 0)"));
    assert!(out_result.content.contains("exit_code: 0"));
    assert!(out_result.content.contains("line2\n"));
    assert!(!out_result.content.contains("line1\n"));
    assert!(out_result.content.contains("err1\n"));

    write_message(
        &mut client_write,
        &Request::new("req-sd", "shutdown", json!({})),
    )
    .await
    .expect("write shutdown");
    _ = read_wire_frame(&mut client_lines).await;
    server_task.await.expect("join").expect("server ok");
    _ = fs::remove_file(output_path);
}

#[tokio::test]
async fn background_bash_stop_task_cancel_and_shutdown_terminate_process_groups() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let mut client_lines = BufReader::new(client_read);
    let server_task = tokio::spawn(serve(server_read, server_write));

    let dir = tempdir().expect("tempdir");
    let mut log_paths = Vec::new();

    let pid_file_a = dir.path().join("a.pid");
    let task_a = start_trapped_bg(
        "req-a",
        &pid_file_a,
        dir.path(),
        &mut client_write,
        &mut client_lines,
    )
    .await;
    let pid_a = wait_for_pid_file(&pid_file_a).await;
    log_paths.extend(task_a.output_path.clone());

    send_rpc(
        &mut client_write,
        "req-stop-a",
        "tool/call",
        json!({ "name": "bash_stop", "arguments": { "task_id": task_a.task_id }, "cwd": dir.path() }),
    )
    .await;
    let (stop_val, finished_a) = await_response_and_finished(&mut client_lines, "req-stop-a").await;
    let stop_output: ToolCallResult = serde_json::from_value(stop_val).expect("parse stop result");
    assert!(!stop_output.is_error);
    assert_eq!(finished_a.state, TaskFinalState::Cancelled);
    assert_process_exits(pid_a, "bash_stop should reap grandchild").await;

    let pid_file_b = dir.path().join("b.pid");
    let task_b = start_trapped_bg(
        "req-b",
        &pid_file_b,
        dir.path(),
        &mut client_write,
        &mut client_lines,
    )
    .await;
    let pid_b = wait_for_pid_file(&pid_file_b).await;
    log_paths.extend(task_b.output_path.clone());

    send_rpc(
        &mut client_write,
        "req-cancel-b",
        METHOD_TASK_CANCEL,
        json!({ "task_id": task_b.task_id }),
    )
    .await;
    let (cancel_val, finished_b) =
        await_response_and_finished(&mut client_lines, "req-cancel-b").await;
    let cancel_reply: TaskCancelResult =
        serde_json::from_value(cancel_val).expect("parse TaskCancelResult");
    assert_eq!(cancel_reply, TaskCancelResult { cancelled: true });
    assert_eq!(finished_b.state, TaskFinalState::Cancelled);
    assert_process_exits(pid_b, "task/cancel should reap grandchild").await;

    send_rpc(
        &mut client_write,
        "req-cancel-b-again",
        METHOD_TASK_CANCEL,
        json!({ "task_id": task_b.task_id }),
    )
    .await;
    let WireFrame::Response(again_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected response to second task/cancel");
    };
    let second_cancel: TaskCancelResult =
        serde_json::from_value(again_resp.into_result().expect("second cancel ok"))
            .expect("parse second cancel");
    assert_eq!(second_cancel, TaskCancelResult { cancelled: false });

    let pid_file_c = dir.path().join("c.pid");
    let task_c = start_trapped_bg(
        "req-c",
        &pid_file_c,
        dir.path(),
        &mut client_write,
        &mut client_lines,
    )
    .await;
    let pid_c = wait_for_pid_file(&pid_file_c).await;
    log_paths.extend(task_c.output_path.clone());

    send_rpc(&mut client_write, "req-sd", "shutdown", json!({})).await;
    let (_shutdown_val, finished_c) =
        await_response_and_finished(&mut client_lines, "req-sd").await;
    assert_eq!(finished_c.state, TaskFinalState::Cancelled);
    assert_process_exits(
        pid_c,
        "shutdown must reap live background task before replying",
    )
    .await;
    server_task.await.expect("join").expect("server ok");

    for path in log_paths {
        _ = fs::remove_file(path);
    }
}

#[tokio::test]
async fn task_cancel_and_background_tools_enforce_session_isolation() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let mut client_lines = BufReader::new(client_read);
    let server_task = tokio::spawn(serve(server_read, server_write));

    let dir = tempdir().expect("tempdir");
    let pid_file_a = dir.path().join("iso-a.pid");
    let task_a = start_trapped_bg_for_session(
        "req-iso-a",
        &pid_file_a,
        dir.path(),
        Some("session-a"),
        &mut client_write,
        &mut client_lines,
    )
    .await;
    let pid_a = wait_for_pid_file(&pid_file_a).await;

    send_rpc(
        &mut client_write,
        "req-cross-out",
        "tool/call",
        json!({
            "name": "bash_output",
            "arguments": { "task_id": task_a.task_id },
            "cwd": dir.path(),
            "session_id": "session-b",
        }),
    )
    .await;
    let WireFrame::Response(cross_out_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected response to cross-session bash_output");
    };
    let cross_out: ToolCallResult =
        serde_json::from_value(cross_out_resp.into_result().expect("bash_output ok"))
            .expect("parse bash_output");
    assert!(cross_out.is_error);
    let task_id = &task_a.task_id;
    assert_eq!(
        cross_out.content,
        format!("unknown background task: {task_id}")
    );

    send_rpc(
        &mut client_write,
        "req-cross-cancel",
        METHOD_TASK_CANCEL,
        json!({ "task_id": task_a.task_id, "session_id": "session-b" }),
    )
    .await;
    let WireFrame::Response(cross_cancel_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected response to cross-session task/cancel");
    };
    let cross_cancel: TaskCancelResult =
        serde_json::from_value(cross_cancel_resp.into_result().expect("task/cancel ok"))
            .expect("parse TaskCancelResult");
    assert_eq!(cross_cancel, TaskCancelResult { cancelled: false });

    cancel_task_and_assert_reaped(
        "req-own-cancel",
        json!({ "task_id": task_a.task_id, "session_id": "session-a" }),
        pid_a,
        "matching-session task/cancel should reap grandchild",
        &mut client_write,
        &mut client_lines,
    )
    .await;

    let pid_file_b = dir.path().join("iso-b.pid");
    let task_b = start_trapped_bg_for_session(
        "req-iso-b",
        &pid_file_b,
        dir.path(),
        Some("session-a"),
        &mut client_write,
        &mut client_lines,
    )
    .await;
    let pid_b = wait_for_pid_file(&pid_file_b).await;

    cancel_task_and_assert_reaped(
        "req-host-cancel",
        json!({ "task_id": task_b.task_id }),
        pid_b,
        "session-agnostic task/cancel should reap grandchild",
        &mut client_write,
        &mut client_lines,
    )
    .await;

    send_rpc(&mut client_write, "req-sd-iso", "shutdown", json!({})).await;
    _ = read_wire_frame(&mut client_lines).await;
    server_task.await.expect("join").expect("server ok");
    for path in [task_a.output_path, task_b.output_path]
        .into_iter()
        .flatten()
    {
        _ = fs::remove_file(path);
    }
}

#[tokio::test]
async fn shutdown_reaps_in_flight_bash_process_group() {
    let (client, server_task) = connect_client().await;
    let client = Arc::new(client);

    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("child's shutdown.pid");
    let script = grandchild_command(&pid_file, GrandchildMode::Trapped);

    let bash_client = Arc::clone(&client);
    let bash_cwd = dir.path().to_path_buf();
    let bash_task = tokio::spawn(async move {
        bash_client
            .call_tool(
                "bash",
                json!({ "command": script }),
                ToolCallOptions::default().with_cwd(&bash_cwd),
            )
            .await
    });

    let grandchild_pid = wait_for_pid_file(&pid_file).await;

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
    _ = bash_task.await;

    assert_process_exits(
        grandchild_pid,
        "shutdown should reap in-flight bash process group",
    )
    .await;
}

#[tokio::test]
async fn plugin_client_detaches_live_bash() {
    let (client, server_task) = connect_client().await;
    let client = Arc::new(client);

    let mut registry = ToolRegistry::new();
    register_plugin_tools(&mut registry, &client);
    assert!(
        registry
            .get("bash")
            .expect("registered bash tool")
            .supports_background()
    );
    assert!(
        !registry
            .get("read")
            .expect("registered read tool")
            .supports_background()
    );

    let dir = tempdir().expect("tempdir");
    let ready = dir.path().join("ready");
    let release = dir.path().join("release");
    let script = wait_for_release_command(
        &release,
        &WaitForRelease {
            before_stdout: Some("pre-detach"),
            ready: Some(&ready),
            after_stdout: Some("post-detach"),
            ..WaitForRelease::default()
        },
    );

    let detach = CancellationToken::new();
    let bash_client = Arc::clone(&client);
    let bash_cwd = dir.path().to_path_buf();
    let bash_detach = detach.clone();
    let bash_task = tokio::spawn(async move {
        bash_client
            .call_tool(
                "bash",
                json!({ "command": script }),
                ToolCallOptions::default()
                    .with_cwd(&bash_cwd)
                    .with_detach(&bash_detach),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bash script should reach ready marker");

    detach.cancel();
    let promoted = bash_task
        .await
        .expect("join bash")
        .expect("detached bash result");
    assert!(!promoted.is_error, "unexpected error: {}", promoted.content);
    assert!(
        promoted
            .content
            .contains("Moved bash command to background task"),
        "unexpected content: {}",
        promoted.content
    );

    let display: ToolDisplay =
        serde_json::from_value(promoted.display.expect("detached bash display"))
            .expect("parse ToolDisplay");
    let find_field = |key: &str| {
        display
            .blocks
            .iter()
            .find_map(|block| match block {
                DisplayBlock::Fields { fields, .. } => fields
                    .iter()
                    .find(|field| field.key == key)
                    .map(|field| field.value.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing display field: {key}"))
    };
    let task_id = find_field("task_id");
    let output_path = find_field("output_path");

    fs::write(&release, "go\n").expect("write release marker");
    let bg_output = client
        .call_tool(
            "bash_output",
            json!({ "task_id": task_id, "wait_secs": 5 }),
            ToolCallOptions::default().with_cwd(dir.path()),
        )
        .await
        .expect("bash_output");
    fs::remove_file(output_path).expect("remove log");
    assert!(!bg_output.is_error);
    assert!(bg_output.content.contains("pre-detach"));
    assert!(bg_output.content.contains("post-detach"));

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn task_detach_returns_false_for_completed_or_unknown_request_id() {
    let dir = tempdir().expect("tempdir");
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let raw_server = tokio::spawn(serve(server_read, server_write));
    let mut client_lines = BufReader::new(client_read);

    send_rpc(&mut client_write, "init", "initialize", json!({})).await;
    let WireFrame::Response(init_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected initialize response");
    };
    init_resp.into_result().expect("initialize ok");

    send_rpc(
        &mut client_write,
        "req-fast",
        "tool/call",
        json!({ "name": "bash", "arguments": { "command": "printf 'done'" }, "cwd": dir.path() }),
    )
    .await;
    let WireFrame::Response(fast_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected fast tool/call response");
    };
    fast_resp.into_result().expect("fast bash ok");

    for (rpc_id, target_id) in [
        ("detach-completed", json!("req-fast")),
        ("detach-unknown", json!("req-nonexistent")),
    ] {
        send_rpc(
            &mut client_write,
            rpc_id,
            METHOD_TASK_DETACH,
            json!({ "request_id": target_id }),
        )
        .await;
        let WireFrame::Response(resp) = read_wire_frame(&mut client_lines).await else {
            panic!("expected task/detach response for {rpc_id}");
        };
        let parsed: TaskDetachResult =
            serde_json::from_value(resp.into_result().expect("task/detach ok"))
                .expect("parse TaskDetachResult");
        assert_eq!(parsed, TaskDetachResult { detached: false });
    }

    send_rpc(&mut client_write, "sd", "shutdown", json!({})).await;
    let WireFrame::Response(sd_resp) = read_wire_frame(&mut client_lines).await else {
        panic!("expected shutdown response");
    };
    sd_resp.into_result().expect("shutdown ok");
    raw_server
        .await
        .expect("join raw server")
        .expect("server ok");
}

#[tokio::test]
async fn initialize_with_sandbox_enforces_file_tool_boundaries() {
    let fx = create_sandbox_fixture();
    let (client, server_task) = connect_client_with_config(json!({ "sandbox": fx.spec })).await;
    let opts = ToolCallOptions::default().with_cwd(&fx.workdir);

    let read_ok = client
        .call_tool("read", json!({ "path": "hello.txt" }), opts)
        .await
        .expect("read ok");
    assert!(!read_ok.is_error);
    let read_denied = client
        .call_tool(
            "read",
            json!({ "path": fx.secrets.join("id_ed25519").display().to_string() }),
            opts,
        )
        .await
        .expect("read denied");
    assert!(read_denied.is_error);
    assert!(read_denied.content.contains("deny_read_paths"));

    let write_ok = client
        .call_tool(
            "write",
            json!({ "path": "created.txt", "content": "ok\n" }),
            opts,
        )
        .await
        .expect("write ok");
    cleanup_file_changes(&write_ok.file_changes);
    assert!(!write_ok.is_error);
    let write_outside = client
        .call_tool(
            "write",
            json!({
                "path": fx.outside.join("nope.txt").display().to_string(),
                "content": "nope",
            }),
            opts,
        )
        .await
        .expect("write outside");
    assert!(write_outside.is_error);
    assert!(write_outside.content.contains("writable_roots"));
    let write_ro = client
        .call_tool(
            "write",
            json!({ "path": ".git/hooks/new-hook", "content": "evil" }),
            opts,
        )
        .await
        .expect("write ro");
    assert!(write_ro.is_error);
    assert!(write_ro.content.contains("read_only_subpaths"));

    let read_hook = client
        .call_tool("read", json!({ "path": ".git/hooks/pre-commit" }), opts)
        .await
        .expect("read hook");
    assert!(!read_hook.is_error);
    let edit_ro = client
        .call_tool(
            "edit",
            json!({
                "path": ".git/hooks/pre-commit",
                "edits": [{ "old_text": "hook", "new_text": "evil" }]
            }),
            opts,
        )
        .await
        .expect("edit ro");
    assert!(edit_ro.is_error);
    assert!(edit_ro.content.contains("read_only_subpaths"));

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join server").expect("server ok");
}

#[tokio::test]
async fn initialize_with_sandbox_enforces_search_tool_boundaries() {
    let fx = create_sandbox_fixture();
    let (client, server_task) = connect_client_with_config(json!({ "sandbox": fx.spec })).await;
    let opts = ToolCallOptions::default().with_cwd(&fx.workdir);

    let glob_res = client
        .call_tool("glob", json!({ "pattern": "*.txt" }), opts)
        .await
        .expect("glob");
    assert!(!glob_res.is_error);
    assert!(glob_res.content.contains("hello.txt"));
    assert!(!glob_res.content.contains("token.txt"));

    let grep_res = client
        .call_tool("grep", json!({ "pattern": "needle" }), opts)
        .await
        .expect("grep");
    assert!(!grep_res.is_error);
    assert!(grep_res.content.contains("hello.txt"));
    assert!(!grep_res.content.contains("token.txt"));

    let glob_denied = client
        .call_tool(
            "glob",
            json!({ "pattern": "*", "path": fx.secrets.display().to_string() }),
            opts,
        )
        .await
        .expect("glob denied");
    assert!(glob_denied.is_error);
    assert!(glob_denied.content.contains("deny_read_paths"));

    for target in [&fx.secrets, &fx.secrets.join("id_ed25519")] {
        let grep_denied = client
            .call_tool(
                "grep",
                json!({ "pattern": "SECRET", "path": target.display().to_string() }),
                opts,
            )
            .await
            .expect("grep denied");
        assert!(grep_denied.is_error);
        assert!(grep_denied.content.contains("deny_read_paths"));
    }

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join server").expect("server ok");
}

#[tokio::test]
async fn initialize_with_sandbox_enforces_bash_and_escape_hatch() {
    let fx = create_sandbox_fixture();
    let (client, server_task) = connect_client_with_config(json!({ "sandbox": fx.spec })).await;
    let opts = ToolCallOptions::default().with_cwd(&fx.workdir);

    let missing_reason = client
        .call_tool(
            "bash",
            json!({ "command": "printf ok", "sandbox": false }),
            opts,
        )
        .await
        .expect("bash missing reason");
    assert!(missing_reason.is_error);
    assert!(missing_reason.content.contains("reason"));

    let blank_reason = client
        .call_tool(
            "bash",
            json!({ "command": "printf ok", "sandbox": false, "reason": "   " }),
            opts,
        )
        .await
        .expect("bash blank reason");
    assert!(blank_reason.is_error);
    assert!(blank_reason.content.contains("reason"));

    let escaped_file = fx.outside.join("escaped.txt");
    let unsandboxed = client
        .call_tool(
            "bash",
            json!({
                "command": format!("printf escaped > '{}'", escaped_file.display()),
                "sandbox": false,
                "reason": "integration test verifying escape hatch",
            }),
            opts,
        )
        .await
        .expect("bash unsandboxed");
    assert!(
        !unsandboxed.is_error,
        "unsandboxed bash failed: {unsandboxed:?}"
    );
    assert_eq!(
        fs::read_to_string(&escaped_file).expect("read escaped"),
        "escaped"
    );

    if matches!(
        ox_sys::sandbox::probe_backend().backend,
        ox_sys::sandbox::SandboxBackend::Seatbelt
    ) {
        let allowed_file = fx.workdir.join("allowed-by-os.txt");
        let allowed = client
            .call_tool(
                "bash",
                json!({
                    "command": format!("printf inside > '{}'", allowed_file.display()),
                }),
                opts,
            )
            .await
            .expect("bash sandboxed inside workdir");
        assert!(
            !allowed.is_error,
            "sandboxed bash inside workdir failed: {allowed:?}"
        );
        assert_eq!(
            fs::read_to_string(&allowed_file).expect("read allowed"),
            "inside"
        );

        let blocked_file = fx.outside.join("blocked-by-os.txt");
        let sandboxed = client
            .call_tool(
                "bash",
                json!({
                    "command": format!("printf nope > '{}'", blocked_file.display()),
                }),
                opts,
            )
            .await
            .expect("bash sandboxed");
        assert!(
            sandboxed.is_error,
            "sandboxed bash must block outside write"
        );
        assert!(
            sandboxed.content.contains("[sandbox:"),
            "foreground sandboxed permission failure must include sandbox hint: {}",
            sandboxed.content
        );
        assert!(!blocked_file.exists());
    }

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join server").expect("server ok");
}

#[tokio::test]
async fn initialize_with_sandbox_enforces_background_bash_and_escape_hatch() {
    let fx = create_sandbox_fixture();
    let (client, server_task) = connect_client_with_config(json!({ "sandbox": fx.spec })).await;
    let opts = ToolCallOptions::default().with_cwd(&fx.workdir);

    let bg_escaped = fx.outside.join("bg-escaped.txt");
    let start_unsandboxed = client
        .call_tool(
            "bash",
            json!({
                "command": format!("printf bg-ok > '{}'", bg_escaped.display()),
                "run_in_background": true,
                "sandbox": false,
                "reason": "background escape hatch test",
            }),
            opts,
        )
        .await
        .expect("start background unsandboxed bash");
    assert!(!start_unsandboxed.is_error);
    let task_id = extract_display_field(&start_unsandboxed, "task_id");
    let unsandboxed_log = extract_display_field(&start_unsandboxed, "output_path");
    let out = client
        .call_tool(
            "bash_output",
            json!({ "task_id": task_id, "wait_secs": 5 }),
            opts,
        )
        .await
        .expect("poll unsandboxed background task");
    assert!(!out.is_error);
    assert!(out.content.contains("status: completed"));
    assert_eq!(
        fs::read_to_string(&bg_escaped).expect("read bg escaped"),
        "bg-ok"
    );
    _ = fs::remove_file(&unsandboxed_log);

    if matches!(
        ox_sys::sandbox::probe_backend().backend,
        ox_sys::sandbox::SandboxBackend::Seatbelt
    ) {
        let bg_blocked = fx.outside.join("bg-blocked.txt");
        let start_sandboxed = client
            .call_tool(
                "bash",
                json!({
                    "command": format!("printf nope > '{}'", bg_blocked.display()),
                    "run_in_background": true,
                }),
                opts,
            )
            .await
            .expect("start background sandboxed bash");
        assert!(!start_sandboxed.is_error);
        let task_id = extract_display_field(&start_sandboxed, "task_id");
        let sandboxed_log = extract_display_field(&start_sandboxed, "output_path");
        let out = client
            .call_tool(
                "bash_output",
                json!({ "task_id": task_id, "wait_secs": 5 }),
                opts,
            )
            .await
            .expect("poll sandboxed background task");
        assert!(!out.is_error);
        assert!(out.content.contains("status: failed"));
        assert!(
            out.content.contains("[sandbox].writable_paths"),
            "{}",
            out.content
        );
        assert!(!bg_blocked.exists());
        _ = fs::remove_file(&sandboxed_log);
    }

    client.shutdown().await.expect("shutdown");
    server_task.await.expect("join server").expect("server ok");
}

#[tokio::test]
async fn task_finished_summary_includes_sandbox_hint_only_for_sandboxed_permission_failures() {
    let fx = create_sandbox_fixture();
    let (client_in, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_out) = tokio::io::duplex(64 * 1024);

    let server_task = tokio::spawn(crate::serve(server_in, server_out));
    let mut writer = client_in;
    let mut reader = BufReader::new(client_out);

    send_rpc(
        &mut writer,
        "init-sandbox",
        "initialize",
        json!({
            "protocol_version": 1,
            "config": { "sandbox": fx.spec },
        }),
    )
    .await;
    assert!(matches!(
        read_wire_frame(&mut reader).await,
        WireFrame::Response(_)
    ));

    let unsandboxed_summary = run_wire_bg_bash(
        &mut writer,
        &mut reader,
        "bg-unsandboxed-perm",
        &fx.workdir,
        json!({
            "command": "printf 'Permission denied\\n' >&2; exit 1",
            "run_in_background": true,
            "sandbox": false,
            "reason": "verify unsandboxed permission failure omits sandbox hint",
        }),
    )
    .await;
    assert!(
        !unsandboxed_summary.contains("[sandbox:"),
        "unsandboxed failure should not include sandbox hint: {unsandboxed_summary}"
    );

    if matches!(
        ox_sys::sandbox::probe_backend().backend,
        ox_sys::sandbox::SandboxBackend::Seatbelt
    ) {
        let bg_blocked = fx.outside.join("bg-wire-blocked.txt");
        let denied_summary = run_wire_bg_bash(
            &mut writer,
            &mut reader,
            "bg-sandboxed-perm",
            &fx.workdir,
            json!({
                "command": format!("printf nope > '{}'", bg_blocked.display()),
                "run_in_background": true,
            }),
        )
        .await;
        assert!(
            denied_summary.contains("[sandbox: Command ran inside the "),
            "sandboxed permission failure should include sandbox hint: {denied_summary}"
        );

        let other_summary = run_wire_bg_bash(
            &mut writer,
            &mut reader,
            "bg-sandboxed-other",
            &fx.workdir,
            json!({
                "command": "printf 'ordinary failure\\n' >&2; exit 2",
                "run_in_background": true,
            }),
        )
        .await;
        assert!(
            !other_summary.contains("[sandbox:"),
            "sandboxed non-permission failure should not include sandbox hint: {other_summary}"
        );
    }

    send_rpc(&mut writer, "shutdown", "shutdown", json!({})).await;
    assert!(matches!(
        read_wire_frame(&mut reader).await,
        WireFrame::Response(_)
    ));
    drop(writer);
    server_task.await.expect("join server").expect("server ok");
}

#[tokio::test]
async fn initialize_max_concurrent_tasks_enforces_cap_and_rejects_zero() {
    let dir = tempdir().expect("tempdir");
    let (client, server_task) =
        connect_client_with_config(json!({ "max_concurrent_tasks": 1 })).await;

    let first = client
        .call_tool(
            "bash",
            json!({ "command": "sleep 30", "run_in_background": true }),
            ToolCallOptions::default().with_cwd(dir.path()),
        )
        .await
        .expect("first background bash");
    assert!(!first.is_error, "first task failed: {}", first.content);

    let second = client
        .call_tool(
            "bash",
            json!({ "command": "sleep 30", "run_in_background": true }),
            ToolCallOptions::default().with_cwd(dir.path()),
        )
        .await
        .expect("second background bash");
    assert!(second.is_error);
    assert!(
        second
            .content
            .contains("maximum concurrent background tasks (1) reached"),
        "unexpected error: {}",
        second.content
    );

    client.shutdown().await.expect("shutdown client");
    server_task.await.expect("join server").expect("server ok");

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let zero_server = tokio::spawn(serve(server_read, server_write));
    let zero_err = PluginClient::from_io(
        client_read,
        client_write,
        json!({ "max_concurrent_tasks": 0 }),
        None,
        Arc::new(NoopHostCallback),
    )
    .await
    .expect_err("zero max_concurrent_tasks must fail initialize");
    assert!(
        format!("{zero_err:#}").contains("max_concurrent_tasks must be at least 1"),
        "unexpected init error: {zero_err:#}"
    );
    zero_server
        .await
        .expect("join zero server")
        .expect("server ok");
}

async fn connect_client() -> (PluginClient, tokio::task::JoinHandle<anyhow::Result<()>>) {
    connect_client_with_config(json!({})).await
}

async fn connect_client_with_config(
    config: Value,
) -> (PluginClient, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(serve(server_read, server_write));
    let client = PluginClient::from_io(
        client_read,
        client_write,
        config,
        None,
        Arc::new(NoopHostCallback),
    )
    .await
    .expect("connect PluginClient");

    (client, server_task)
}

fn assert_manifest_contract(manifest: &ox_protocol::plugin::PluginManifest) {
    assert_eq!(manifest.name, "ox-plugin-tools");
    assert!(manifest.capabilities.cancellation);
    assert!(manifest.capabilities.background_tasks);
    assert!(manifest.capabilities.task_detach);

    let actual: Vec<_> = manifest
        .tools
        .iter()
        .map(|t| {
            (
                t.name.as_str(),
                t.deferred,
                t.read_only,
                t.parallel_safe,
                t.backgroundable,
                t.display_arg.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("read", false, true, true, false, Some("path")),
            ("write", false, false, false, false, Some("path")),
            ("edit", false, false, false, false, Some("path")),
            ("glob", false, true, true, false, Some("pattern")),
            ("grep", false, true, true, false, Some("pattern")),
            ("bash", false, false, false, true, Some("command")),
            ("bash_output", true, true, true, false, Some("task_id")),
            ("bash_stop", true, false, false, false, Some("task_id")),
        ]
    );
}

fn assert_error_tool_result(
    label: &str,
    result: ToolOutput,
    expected_content_prefix: &str,
    expected_summary: Option<&str>,
) {
    assert!(result.is_error, "case `{label}`: expected error result");
    let content = &result.content;
    assert!(
        content.starts_with(expected_content_prefix),
        "case `{label}`: expected content starting with {expected_content_prefix:?}, got {content:?}"
    );

    if let Some(expected) = expected_summary {
        let raw_display = result
            .display
            .unwrap_or_else(|| panic!("case `{label}`: expected display payload"));
        let display: ToolDisplay = serde_json::from_value(raw_display)
            .unwrap_or_else(|err| panic!("case `{label}`: parse ToolDisplay: {err}"));
        assert_eq!(display.summary.as_deref(), Some(expected), "case `{label}`");
        let preview = &display.preview;
        assert!(
            preview.is_none(),
            "case `{label}`: expected no preview, got {preview:?}"
        );
        let blocks = &display.blocks;
        assert!(
            blocks.is_empty(),
            "case `{label}`: expected no blocks, got {blocks:?}"
        );
    } else {
        let display = &result.display;
        assert!(
            display.is_none(),
            "case `{label}`: expected no display, got {display:?}"
        );
    }
}

struct CollectedTaskRun {
    call_result: ToolCallResult,
    started: TaskStartedParams,
    stdout: String,
    stderr: String,
    output_session_ids: Vec<Option<String>>,
    finished: TaskFinishedParams,
}

async fn collect_background_run<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    req_id: &str,
) -> CollectedTaskRun {
    let mut started = None;
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut output_session_ids = Vec::new();
    let mut finished = None;
    let mut call_result = None;

    while finished.is_none() || call_result.is_none() {
        match read_wire_frame(reader).await {
            WireFrame::Response(resp) => {
                assert_eq!(resp.id, json!(req_id));
                let res = resp.into_result().expect("bash ok");
                call_result = Some(serde_json::from_value(res).expect("parse ToolCallResult"));
            }
            WireFrame::Notification(note) => match note.method.as_str() {
                METHOD_TASK_STARTED => {
                    started = Some(
                        serde_json::from_value(note.params.expect("started params"))
                            .expect("parse TaskStartedParams"),
                    );
                }
                METHOD_TASK_OUTPUT => {
                    let out: TaskOutputParams =
                        serde_json::from_value(note.params.expect("output params"))
                            .expect("parse TaskOutputParams");
                    output_session_ids.push(out.session_id);
                    match out.stream {
                        TaskOutputStream::Stdout => stdout.push_str(&out.chunk),
                        TaskOutputStream::Stderr => stderr.push_str(&out.chunk),
                    }
                }
                METHOD_TASK_FINISHED => {
                    finished = Some(
                        serde_json::from_value(note.params.expect("finished params"))
                            .expect("parse TaskFinishedParams"),
                    );
                }
                other => panic!("unexpected notification: {other}"),
            },
        }
    }

    CollectedTaskRun {
        call_result: call_result.expect("tool/call response"),
        started: started.expect("task/started emitted"),
        stdout,
        stderr,
        output_session_ids,
        finished: finished.expect("task/finished emitted"),
    }
}

enum WireFrame {
    Response(Response),
    Notification(Notification),
}

async fn read_wire_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> WireFrame {
    let line = tokio::time::timeout(Duration::from_secs(5), read_line(reader))
        .await
        .expect("timed out waiting for wire frame")
        .expect("read wire frame")
        .expect("non-eof wire frame");
    let value: Value = serde_json::from_str(&line).expect("parse wire json");
    if value.get("id").is_some() {
        WireFrame::Response(serde_json::from_value(value).expect("parse response"))
    } else {
        WireFrame::Notification(serde_json::from_value(value).expect("parse notification"))
    }
}

async fn start_trapped_bg<W, R>(
    req_id: &str,
    pid_file: &Path,
    cwd: &Path,
    writer: &mut W,
    reader: &mut R,
) -> TaskStartedParams
where
    W: tokio::io::AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    start_trapped_bg_for_session(req_id, pid_file, cwd, None, writer, reader).await
}

async fn start_trapped_bg_for_session<W, R>(
    req_id: &str,
    pid_file: &Path,
    cwd: &Path,
    session_id: Option<&str>,
    writer: &mut W,
    reader: &mut R,
) -> TaskStartedParams
where
    W: tokio::io::AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    let script = grandchild_command(pid_file, GrandchildMode::Trapped);
    let mut params = json!({
        "name": "bash",
        "arguments": { "command": script, "run_in_background": true },
        "cwd": cwd,
    });
    if let Some(session_id) = session_id {
        params["session_id"] = json!(session_id);
    }
    write_message(writer, &Request::new(req_id, "tool/call", params))
        .await
        .expect("write bg bash");

    let mut started = None;
    let mut got_resp = false;
    while started.is_none() || !got_resp {
        match read_wire_frame(reader).await {
            WireFrame::Response(resp) => {
                assert_eq!(resp.id, json!(req_id));
                resp.into_result().expect("bg start ok");
                got_resp = true;
            }
            WireFrame::Notification(note) if note.method == METHOD_TASK_STARTED => {
                started = Some(
                    serde_json::from_value(note.params.expect("started params"))
                        .expect("parse TaskStartedParams"),
                );
            }
            WireFrame::Notification(_) => {}
        }
    }
    started.expect("started")
}

async fn send_rpc<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    id: &str,
    method: &str,
    params: Value,
) {
    write_message(writer, &Request::new(id, method, params))
        .await
        .expect("write rpc request");
}

async fn await_response_and_finished<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    req_id: &str,
) -> (Value, TaskFinishedParams) {
    let mut response_value = None;
    let mut finished = None;
    while response_value.is_none() || finished.is_none() {
        match read_wire_frame(reader).await {
            WireFrame::Response(resp) => {
                assert_eq!(resp.id, json!(req_id));
                response_value = Some(resp.into_result().expect("request ok"));
            }
            WireFrame::Notification(note) if note.method == METHOD_TASK_FINISHED => {
                finished = Some(
                    serde_json::from_value(note.params.expect("finished params"))
                        .expect("parse finished"),
                );
            }
            WireFrame::Notification(_) => {}
        }
    }
    (
        response_value.expect("response"),
        finished.expect("finished"),
    )
}

async fn cancel_task_and_assert_reaped<W, R>(
    req_id: &str,
    params: Value,
    pid: u32,
    reap_msg: &str,
    writer: &mut W,
    reader: &mut R,
) where
    W: tokio::io::AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    send_rpc(writer, req_id, METHOD_TASK_CANCEL, params).await;
    let (cancel_val, finished) = await_response_and_finished(reader, req_id).await;
    let cancel_result: TaskCancelResult =
        serde_json::from_value(cancel_val).expect("parse TaskCancelResult");
    assert_eq!(cancel_result, TaskCancelResult { cancelled: true });
    assert_eq!(finished.state, TaskFinalState::Cancelled);
    assert_process_exits(pid, reap_msg).await;
}

struct SandboxFixture {
    _dir: tempfile::TempDir,
    workdir: std::path::PathBuf,
    secrets: std::path::PathBuf,
    outside: std::path::PathBuf,
    spec: ox_protocol::sandbox::SandboxSpec,
}

fn create_sandbox_fixture() -> SandboxFixture {
    let dir = tempdir().expect("tempdir");
    let canonical_root = fs::canonicalize(dir.path()).expect("canonical root");
    let workdir = canonical_root.join("work");
    let hooks = workdir.join(".git/hooks");
    let private_dir = workdir.join("private");
    let secrets = canonical_root.join("secrets");
    let outside = canonical_root.join("outside");
    fs::create_dir_all(&hooks).expect("create hooks");
    fs::create_dir_all(&private_dir).expect("create private");
    fs::create_dir_all(&secrets).expect("create secrets");
    fs::create_dir_all(&outside).expect("create outside");

    fs::write(workdir.join("hello.txt"), "needle in workdir\n").expect("write hello");
    fs::write(private_dir.join("token.txt"), "needle in private\n").expect("write private token");
    fs::write(hooks.join("pre-commit"), "echo hook\n").expect("write hook");
    fs::write(secrets.join("id_ed25519"), "SECRET-KEY\n").expect("write secret");

    let spec = ox_protocol::sandbox::SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: vec![hooks],
        deny_read_paths: vec![secrets.clone(), private_dir],
        allow_network: true,
        enforce_file_tools: true,
        linux_backend: ox_protocol::sandbox::LinuxSandboxBackend::Auto,
    };
    SandboxFixture {
        _dir: dir,
        workdir,
        secrets,
        outside,
        spec,
    }
}

fn extract_display_field(output: &ToolOutput, key: &str) -> String {
    output
        .display
        .as_ref()
        .and_then(|value| serde_json::from_value::<ToolDisplay>(value.clone()).ok())
        .and_then(|d| {
            d.blocks.iter().find_map(|block| match block {
                DisplayBlock::Fields { fields, .. } => fields
                    .iter()
                    .find(|f| f.key == key)
                    .map(|f| f.value.clone()),
                _ => None,
            })
        })
        .unwrap_or_else(|| panic!("background bash display must include {key} field"))
}

async fn run_wire_bg_bash<W, R>(
    writer: &mut W,
    reader: &mut R,
    req_id: &str,
    cwd: &Path,
    arguments: Value,
) -> String
where
    W: tokio::io::AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    send_rpc(
        writer,
        req_id,
        "tool/call",
        json!({ "name": "bash", "arguments": arguments, "cwd": cwd }),
    )
    .await;
    let run = collect_background_run(reader, req_id).await;
    assert_eq!(run.finished.state, TaskFinalState::Failed);
    if let Some(path) = &run.started.output_path {
        _ = fs::remove_file(path);
    }
    run.finished.summary.expect("task/finished summary")
}
