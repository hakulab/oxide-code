//! Concurrent NDJSON-RPC 2.0 server loop with `$/cancelRequest` support.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    CANCEL_REQUEST_METHOD, CancelRequestParams, Response, RpcError, parse_optional_params,
    parse_request, read_line, write_message,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
    FileTracker, ToolContext, ToolError, ToolOutput, bash, edit, lock_unpoisoned, read, write,
};

const PLUGIN_NAME: &str = "ox-plugin-tools";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RequestKey {
    Uint(u64),
    Int(i64),
    Str(String),
}

impl RequestKey {
    fn from_value(value: &Value) -> Option<Self> {
        if let Some(u) = value.as_u64() {
            Some(Self::Uint(u))
        } else if let Some(i) = value.as_i64() {
            Some(Self::Int(i))
        } else {
            value.as_str().map(|s| Self::Str(s.to_owned()))
        }
    }
}

type InFlightMap = Arc<StdMutex<HashMap<RequestKey, CancellationToken>>>;

struct InFlightGuard {
    in_flight: InFlightMap,
    key: RequestKey,
}

impl InFlightGuard {
    fn new(in_flight: InFlightMap, key: RequestKey) -> Self {
        Self { in_flight, key }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        _ = lock_unpoisoned(&self.in_flight).remove(&self.key);
    }
}

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {}

#[derive(Debug, Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default = "default_arguments")]
    arguments: Value,
    cwd: Option<PathBuf>,
}

fn default_arguments() -> Value {
    Value::Object(serde_json::Map::new())
}

/// Serves concurrent NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, mut writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut lines = BufReader::new(reader);
    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Response>();
    let writer_task = tokio::spawn(async move {
        while let Some(response) = writer_rx.recv().await {
            write_message(&mut writer, &response).await?;
        }
        Ok::<(), std::io::Error>(())
    });

    let file_tracker = Arc::new(FileTracker::new());
    let in_flight: InFlightMap = Arc::new(StdMutex::new(HashMap::new()));
    let mut tasks = JoinSet::new();

    loop {
        while tasks.try_join_next().is_some() {}

        let Some(line) = read_line(&mut lines)
            .await
            .context("failed to read JSON-RPC request line")?
        else {
            break;
        };

        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                _ = writer_tx.send(err_resp);
                continue;
            }
        };

        let Some(id) = req.id else {
            if req.method == CANCEL_REQUEST_METHOD
                && let Ok(params) =
                    serde_json::from_value::<CancelRequestParams>(req.params.unwrap_or(Value::Null))
                && let Some(key) = RequestKey::from_value(&params.id)
                && let Some(token) = lock_unpoisoned(&in_flight).get(&key).cloned()
            {
                token.cancel();
            }
            continue;
        };

        let params = req.params.unwrap_or(Value::Null);
        match req.method.as_str() {
            "initialize" => match parse_optional_params::<InitializeParams>("initialize", params) {
                Ok(_) => _ = writer_tx.send(Response::ok(id, plugin_manifest_json())),
                Err(err) => _ = writer_tx.send(Response::err(id, err)),
            },

            "tool/call" => spawn_tool_call(
                id,
                params,
                &file_tracker,
                &in_flight,
                &writer_tx,
                &mut tasks,
            ),

            "shutdown" => {
                cancel_all(&in_flight);
                drain_tasks(&mut tasks, SHUTDOWN_DRAIN_TIMEOUT).await;
                _ = writer_tx.send(Response::ok(id, json!({})));
                break;
            }

            other => {
                _ = writer_tx.send(Response::err(id, RpcError::method_not_found(other)));
            }
        }
    }

    cancel_all(&in_flight);
    drain_tasks(&mut tasks, SHUTDOWN_DRAIN_TIMEOUT).await;
    drop(writer_tx);
    writer_task
        .await
        .context("writer task panicked")?
        .context("failed to write JSON-RPC response")?;

    Ok(())
}

fn spawn_tool_call(
    id: Value,
    params: Value,
    file_tracker: &Arc<FileTracker>,
    in_flight: &InFlightMap,
    writer_tx: &mpsc::UnboundedSender<Response>,
    tasks: &mut JoinSet<()>,
) {
    let parsed: ToolCallParams = match serde_json::from_value(params) {
        Ok(parsed) => parsed,
        Err(err) => {
            _ = writer_tx.send(Response::err(
                id,
                RpcError::invalid_params(format!("invalid tool/call params: {err}")),
            ));
            return;
        }
    };

    if !is_known_tool(&parsed.name) {
        _ = writer_tx.send(Response::err(
            id,
            RpcError::invalid_params(format!("unknown tool: {}", parsed.name)),
        ));
        return;
    }

    let cwd = match parsed.cwd {
        Some(cwd) => cwd,
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(err) => {
                _ = writer_tx.send(Response::err(
                    id,
                    RpcError::internal_error(format!("failed to resolve working directory: {err}")),
                ));
                return;
            }
        },
    };

    let cancel = CancellationToken::new();
    let key = RequestKey::from_value(&id);
    if let Some(ref k) = key {
        _ = lock_unpoisoned(in_flight).insert(k.clone(), cancel.clone());
    }

    let task_tracker = Arc::clone(file_tracker);
    let task_in_flight = Arc::clone(in_flight);
    let task_writer = writer_tx.clone();
    let tool_name = parsed.name;
    let tool_args = parsed.arguments;

    _ = tasks.spawn(async move {
        let guard = key.map(|k| InFlightGuard::new(task_in_flight, k));
        let ctx = ToolContext {
            cwd,
            file_tracker: task_tracker,
            cancel: cancel.clone(),
        };
        let result = dispatch_tool(&tool_name, &ctx, tool_args).await;
        drop(guard);

        let response = if cancel.is_cancelled() {
            Response::err(id, RpcError::request_cancelled("request cancelled"))
        } else {
            match result {
                Ok(output) => serialize_tool_output(id, &output),
                Err(err) => serialize_tool_output(id, &ToolOutput::error(err.to_string())),
            }
        };
        _ = task_writer.send(response);
    });
}

fn plugin_manifest_json() -> Value {
    json!({
        "name": PLUGIN_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "tools": [
            read::spec(),
            write::spec(),
            edit::spec(),
            bash::spec(),
        ],
        "commands": []
    })
}

fn is_known_tool(name: &str) -> bool {
    matches!(name, "read" | "write" | "edit" | "bash")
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
        "bash" => bash::execute(ctx, args).await,
        other => Err(ToolError::InvalidArgs(format!("unknown tool: {other}"))),
    }
}

fn serialize_tool_output(id: Value, output: &ToolOutput) -> Response {
    match serde_json::to_value(output) {
        Ok(value) => Response::ok(id, value),
        Err(err) => Response::err(
            id,
            RpcError::internal_error(format!("failed to serialize tool output: {err}")),
        ),
    }
}

fn cancel_all(in_flight: &InFlightMap) {
    let tokens: Vec<CancellationToken> = lock_unpoisoned(in_flight).values().cloned().collect();
    for token in tokens {
        token.cancel();
    }
}

async fn drain_tasks(tasks: &mut JoinSet<()>, timeout: Duration) {
    if tokio::time::timeout(timeout, async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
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
        CANCEL_REQUEST_METHOD, INVALID_PARAMS, METHOD_NOT_FOUND, Notification, PARSE_ERROR,
        REQUEST_CANCELLED, Request, Response, read_line, write_message,
    };
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::io::{AsyncWriteExt as _, BufReader};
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

    #[tokio::test]
    async fn initialize_round_trip_and_cross_call_file_tracker_with_per_request_cwd() {
        let (client, server_task) = connect_client().await;

        let manifest = client.manifest();
        assert_eq!(manifest.name, "ox-plugin-tools");
        let tool_names: Vec<&str> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tool_names, vec!["read", "write", "edit", "bash"]);
        assert!(manifest.tools.iter().all(|t| !t.deferred));
        assert_eq!(manifest.tools[0].display_arg.as_deref(), Some("path"));
        assert_eq!(manifest.tools[1].display_arg.as_deref(), Some("path"));
        assert_eq!(manifest.tools[2].display_arg.as_deref(), Some("path"));
        assert_eq!(manifest.tools[3].display_arg.as_deref(), Some("command"));

        let dir_a = tempdir().expect("dir_a");
        let dir_b = tempdir().expect("dir_b");
        fs::write(dir_a.path().join("note.txt"), "hello world\n").expect("write note");
        fs::write(dir_b.path().join("other.txt"), "from b\n").expect("write other");

        let pre_edit = client
            .call_tool(
                "edit",
                json!({ "path": "note.txt", "edits": [{ "old_text": "world", "new_text": "rust" }] }),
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
                json!({ "path": "note.txt", "edits": [{ "old_text": "world", "new_text": "rust" }] }),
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
    async fn wire_protocol_cancel_request_reaps_sigterm_trapping_grandchild() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let server_task = tokio::spawn(serve(server_read, server_write));

        let dir = tempdir().expect("tempdir");
        let pid_file = dir.path().join("wire.pid");
        let script = trapped_grandchild_command(&pid_file);

        write_message(
            &mut client_write,
            &Request::new(
                "req-cancel",
                "tool/call",
                json!({
                    "name": "bash",
                    "arguments": { "command": script },
                    "cwd": dir.path(),
                }),
            ),
        )
        .await
        .expect("write bash");

        let grandchild_pid = wait_for_pid_file(&pid_file).await;

        write_message(
            &mut client_write,
            &Notification::new(CANCEL_REQUEST_METHOD, json!({ "id": "req-cancel" })),
        )
        .await
        .expect("write cancel");

        let cancelled_resp: Response = serde_json::from_str(
            &read_line(&mut client_lines)
                .await
                .expect("read")
                .expect("line"),
        )
        .expect("parse cancel resp");
        assert_eq!(cancelled_resp.id, json!("req-cancel"));
        assert_eq!(
            cancelled_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );
        assert_process_exits(
            grandchild_pid,
            "wire $/cancelRequest should reap SIGTERM-ignoring grandchild",
        )
        .await;

        drop(client_lines);
        drop(client_write);
        server_task.await.expect("join").expect("server eof ok");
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
