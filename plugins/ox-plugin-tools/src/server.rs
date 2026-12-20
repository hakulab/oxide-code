//! Concurrent NDJSON-RPC 2.0 server loop with `$/cancelRequest` support.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    ConcurrentAction, NotificationSender, Request, Response, RpcError, parse_optional_params,
    parse_params, serve_ndjson_concurrent,
};
use ox_protocol::plugin::{
    METHOD_TASK_CANCEL, PluginCapabilities, PluginManifest, TaskCancelParams, TaskCancelResult,
    ToolCallParams,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::{
    BackgroundTaskStore, FileTracker, ToolContext, ToolError, ToolOutput, bash, edit, glob, grep,
    read, tasks, write,
};

const PLUGIN_NAME: &str = "ox-plugin-tools";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {}

/// Serves concurrent NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let file_tracker = Arc::new(FileTracker::new());
    let task_store = Arc::new(BackgroundTaskStore::new());
    let dispatch_tasks = Arc::clone(&task_store);

    let result = serve_ndjson_concurrent(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        move |req, cancel, notifications| {
            dispatch_request(req, cancel, notifications, &file_tracker, &dispatch_tasks)
        },
    )
    .await;

    task_store.shutdown_all().await;
    result.context("failed to serve NDJSON-RPC requests")
}

fn dispatch_request(
    req: Request,
    cancel: CancellationToken,
    notifications: &NotificationSender,
    file_tracker: &Arc<FileTracker>,
    task_store: &Arc<BackgroundTaskStore>,
) -> ConcurrentAction {
    let id = req
        .id
        .expect("serve_ndjson_concurrent filters notifications");
    let params = req.params.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => match parse_optional_params::<InitializeParams>("initialize", params) {
            Ok(_) => ConcurrentAction::Reply(Response::ok_serialize(id, &plugin_manifest())),
            Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
        },

        "tool/call" => {
            dispatch_tool_call(id, params, file_tracker, task_store, notifications, cancel)
        }

        METHOD_TASK_CANCEL => dispatch_task_cancel(id, params, task_store),

        "shutdown" => {
            task_store.cancel_all();
            let shutdown_tasks = Arc::clone(task_store);
            ConcurrentAction::ShutdownAsync(Box::pin(async move {
                shutdown_tasks.shutdown_all().await;
                Response::ok(id, json!({}))
            }))
        }

        other => ConcurrentAction::Reply(Response::err(id, RpcError::method_not_found(other))),
    }
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        capabilities: PluginCapabilities {
            cancellation: true,
            background_tasks: true,
            ..PluginCapabilities::default()
        },
        tools: vec![
            read::spec(),
            write::spec(),
            edit::spec(),
            glob::spec(),
            grep::spec(),
            bash::spec(),
            tasks::output_spec(),
            tasks::stop_spec(),
        ],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

fn dispatch_tool_call(
    id: Value,
    params: Value,
    file_tracker: &Arc<FileTracker>,
    task_store: &Arc<BackgroundTaskStore>,
    notifications: &NotificationSender,
    cancel: CancellationToken,
) -> ConcurrentAction {
    let parsed: ToolCallParams = match parse_params("tool/call", params) {
        Ok(parsed) => parsed,
        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
    };

    if !is_known_tool(&parsed.name) {
        return ConcurrentAction::Reply(Response::err(
            id,
            RpcError::invalid_params(format!("unknown tool: {}", parsed.name)),
        ));
    }

    let cwd = match parsed.cwd {
        Some(cwd) => cwd,
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(err) => {
                return ConcurrentAction::Reply(Response::err(
                    id,
                    RpcError::internal_error(format!("failed to resolve working directory: {err}")),
                ));
            }
        },
    };

    let task_tracker = Arc::clone(file_tracker);
    let task_store = Arc::clone(task_store);
    let notifications = notifications.clone();
    let tool_name = parsed.name;
    let tool_args = parsed.arguments;
    let session_id = parsed.session_id;
    let agent_id = parsed.agent_id;

    ConcurrentAction::Spawn(Box::pin(async move {
        let ctx = ToolContext {
            cwd,
            session_id,
            agent_id,
            file_tracker: task_tracker,
            tasks: task_store,
            notifications: Some(notifications),
            cancel: cancel.clone(),
        };
        let result = dispatch_tool(&tool_name, &ctx, tool_args).await;

        if cancel.is_cancelled() {
            Response::err(id, RpcError::request_cancelled("request cancelled"))
        } else {
            match result {
                Ok(output) => Response::ok_serialize(id, &output),
                Err(err) => Response::ok_serialize(id, &ToolOutput::error(err.to_string())),
            }
        }
    }))
}

fn dispatch_task_cancel(
    id: Value,
    params: Value,
    task_store: &Arc<BackgroundTaskStore>,
) -> ConcurrentAction {
    let parsed: TaskCancelParams = match parse_params(METHOD_TASK_CANCEL, params) {
        Ok(parsed) => parsed,
        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
    };

    let task_store = Arc::clone(task_store);
    ConcurrentAction::Spawn(Box::pin(async move {
        let cancelled = matches!(
            task_store.cancel_task(&parsed.task_id).await,
            tasks::CancelTaskOutcome::Cancelled
        );
        Response::ok_serialize(id, &TaskCancelResult { cancelled })
    }))
}

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "read" | "write" | "edit" | "glob" | "grep" | "bash" | "bash_output" | "bash_stop"
    )
}

async fn dispatch_tool(
    name: &str,
    ctx: &ToolContext,
    args: Value,
) -> Result<ToolOutput, ToolError> {
    match name {
        "read" => read::execute(ctx, args).await,
        "write" => write::execute(ctx, args).await,
        "edit" => edit::execute(ctx, args).await,
        "glob" => glob::execute(ctx, args).await,
        "grep" => grep::execute(ctx, args).await,
        "bash" => bash::execute(ctx, args).await,
        "bash_output" => tasks::execute_output(ctx, args).await,
        "bash_stop" => tasks::execute_stop(ctx, args).await,
        other => Err(ToolError::InvalidArgs(format!("unknown tool: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use ox_core::plugin::{NoopHostCallback, PluginClient, PluginError, ToolCallOptions};
    use ox_core::test_support::{assert_process_exits, fixture_script, wait_for_pid_file};
    use ox_jsonrpc::{
        INVALID_PARAMS, METHOD_NOT_FOUND, Notification, PARSE_ERROR, Request, Response, read_line,
        write_message,
    };
    use ox_protocol::plugin::{
        METHOD_TASK_CANCEL, METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED,
        TaskCancelResult, TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream,
        TaskStartedParams, ToolCallResult,
    };
    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tokio::io::{AsyncBufRead, AsyncWriteExt as _, BufReader};
    use tokio_util::sync::CancellationToken;

    use super::serve;

    async fn connect_client() -> (PluginClient, tokio::task::JoinHandle<anyhow::Result<()>>) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);

        let server_task = tokio::spawn(serve(server_read, server_write));
        let client = PluginClient::from_io(
            client_read,
            client_write,
            json!({}),
            None,
            Arc::new(NoopHostCallback),
        )
        .await
        .expect("connect PluginClient");

        (client, server_task)
    }

    fn trapped_grandchild_command(pid_file: &Path) -> String {
        let fixture = fixture_script("spawn_grandchild.sh");
        format!(
            "sh '{}' --trapped '{}'",
            fixture.display(),
            pid_file.display()
        )
    }

    fn assert_manifest_contract(manifest: &ox_protocol::plugin::PluginManifest) {
        assert_eq!(manifest.name, "ox-plugin-tools");
        assert!(manifest.capabilities.cancellation);
        assert!(manifest.capabilities.background_tasks);

        let actual: Vec<(&str, bool, bool, Option<&str>)> = manifest
            .tools
            .iter()
            .map(|t| {
                (
                    t.name.as_str(),
                    t.deferred,
                    t.read_only,
                    t.display_arg.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                ("read", false, true, Some("path")),
                ("write", false, false, Some("path")),
                ("edit", false, false, Some("path")),
                ("glob", false, true, Some("pattern")),
                ("grep", false, true, Some("pattern")),
                ("bash", false, false, Some("command")),
                ("bash_output", true, true, Some("task_id")),
                ("bash_stop", true, false, Some("task_id")),
            ]
        );
    }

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
        assert!(!write.is_error);
        assert_eq!(fs::read_to_string(&file).expect("read"), "replaced\n");

        client.shutdown().await.expect("shutdown");
        server_task.await.expect("join").expect("server ok");
    }

    #[tokio::test]
    async fn concurrent_read_completes_during_slow_bash_and_cancel_reaps_sigterm_trapping_grandchild()
     {
        let (client, server_task) = connect_client().await;
        let client = Arc::new(client);

        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("fast.txt"), "quick\n").expect("write fast");
        let trapped_pid_file = dir.path().join("trapped.pid");

        let script = trapped_grandchild_command(&trapped_pid_file);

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

    enum WireFrame {
        Response(Response),
        Notification(Notification),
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

    struct CollectedTaskRun {
        call_result: ToolCallResult,
        started: TaskStartedParams,
        stdout: String,
        stderr: String,
        finished: TaskFinishedParams,
    }

    async fn collect_background_run<R: AsyncBufRead + Unpin>(
        reader: &mut R,
        req_id: &str,
    ) -> CollectedTaskRun {
        let mut started = None;
        let mut stdout = String::new();
        let mut stderr = String::new();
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
            finished: finished.expect("task/finished emitted"),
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
        let script = trapped_grandchild_command(pid_file);
        write_message(
            writer,
            &Request::new(
                req_id,
                "tool/call",
                json!({
                    "name": "bash",
                    "arguments": { "command": script, "run_in_background": true },
                    "cwd": cwd,
                }),
            ),
        )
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

    #[tokio::test]
    async fn background_bash_emits_task_notifications_writes_output_path_and_reads_via_bash_output()
    {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);
        let server_task = tokio::spawn(serve(server_read, server_write));

        let dir = tempdir().expect("tempdir");
        write_message(
            &mut client_write,
            &Request::new(
                "req-bg",
                "tool/call",
                json!({
                    "name": "bash",
                    "arguments": {
                        "command": "printf 'line1\\nline2\\n'; printf 'err1\\n' >&2",
                        "run_in_background": true,
                        "description": "emit sample streams"
                    },
                    "cwd": dir.path(),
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
        assert_eq!(run.started.agent_id.as_deref(), Some("root"));
        let output_path = run.started.output_path.expect("output_path present");
        assert!(
            run.call_result
                .content
                .contains(&output_path.display().to_string())
        );
        assert_eq!(run.stdout, "line1\nline2\n");
        assert_eq!(run.stderr, "err1\n");
        assert_eq!(run.finished.task_id, run.started.task_id);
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
        let (stop_val, finished_a) =
            await_response_and_finished(&mut client_lines, "req-stop-a").await;
        let stop_output: ToolCallResult =
            serde_json::from_value(stop_val).expect("parse stop result");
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
    async fn shutdown_reaps_in_flight_bash_process_group() {
        let (client, server_task) = connect_client().await;
        let client = Arc::new(client);

        let dir = tempdir().expect("tempdir");
        let pid_file = dir.path().join("shutdown.pid");
        let script = trapped_grandchild_command(&pid_file);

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
}
