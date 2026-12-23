//! Concurrent NDJSON-RPC 2.0 server loop with `$/cancelRequest` support.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    ConcurrentAction, NotificationSender, Request, Response, RpcError, parse_optional_params,
    parse_params, serve_ndjson_concurrent,
};
use ox_protocol::plugin::{
    InitializeParams, METHOD_TASK_CANCEL, METHOD_TASK_DETACH, PluginCapabilities, PluginManifest,
    TaskCancelParams, TaskCancelResult, TaskDetachParams, TaskDetachResult, ToolCallParams,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::{
    BackgroundTaskStore, FileTracker, SandboxRuntime, ToolContext, ToolDisplay, ToolError,
    ToolOutput, bash, edit, format_search_summary, glob, grep, read, tasks, write,
};

const PLUGIN_NAME: &str = "ox-plugin-tools";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

type DetachMap = Arc<StdMutex<HashMap<String, CancellationToken>>>;
type SandboxSlot = Arc<StdMutex<Option<Arc<SandboxRuntime>>>>;

struct DetachEntryGuard {
    key: String,
    map: DetachMap,
}

impl Drop for DetachEntryGuard {
    fn drop(&mut self) {
        _ = lock_unpoisoned(&self.map).remove(&self.key);
    }
}

/// Serves concurrent NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let file_tracker = Arc::new(FileTracker::new());
    let task_store = Arc::new(BackgroundTaskStore::new());
    let detach_tokens: DetachMap = Arc::new(StdMutex::new(HashMap::new()));
    let sandbox: SandboxSlot = Arc::new(StdMutex::new(None));
    let dispatch_tasks = Arc::clone(&task_store);

    let result = serve_ndjson_concurrent(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        move |req, cancel, notifications| {
            dispatch_request(
                req,
                cancel,
                notifications,
                &file_tracker,
                &dispatch_tasks,
                &detach_tokens,
                &sandbox,
            )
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
    detach_tokens: &DetachMap,
    sandbox: &SandboxSlot,
) -> ConcurrentAction {
    let id = req
        .id
        .expect("serve_ndjson_concurrent filters notifications");
    let params = req.params.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => match parse_optional_params::<InitializeParams>("initialize", params) {
            Ok(init) => match SandboxRuntime::from_config_value(init.config) {
                Ok(parsed_sandbox) => {
                    *lock_unpoisoned(sandbox) = parsed_sandbox;
                    ConcurrentAction::Reply(Response::ok_serialize(id, &plugin_manifest()))
                }
                Err(msg) => {
                    ConcurrentAction::Reply(Response::err(id, RpcError::invalid_params(msg)))
                }
            },
            Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
        },

        "tool/call" => dispatch_tool_call(
            id,
            params,
            file_tracker,
            task_store,
            detach_tokens,
            sandbox,
            notifications,
            cancel,
        ),

        METHOD_TASK_CANCEL => dispatch_task_cancel(id, params, task_store),

        METHOD_TASK_DETACH => dispatch_task_detach(id, params, detach_tokens),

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
            task_detach: true,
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

#[expect(
    clippy::too_many_arguments,
    reason = "dispatch_tool_call forwards per-server shared handles into the spawned tool task"
)]
fn dispatch_tool_call(
    id: Value,
    params: Value,
    file_tracker: &Arc<FileTracker>,
    task_store: &Arc<BackgroundTaskStore>,
    detach_tokens: &DetachMap,
    sandbox: &SandboxSlot,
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
    let task_sandbox = lock_unpoisoned(sandbox).clone();
    let notifications = notifications.clone();
    let tool_name = parsed.name;
    let tool_args = parsed.arguments;
    let session_id = parsed.session_id;
    let agent_id = parsed.agent_id;

    let detach = CancellationToken::new();
    let detach_guard = if tool_name == "bash" {
        let key = id.to_string();
        lock_unpoisoned(detach_tokens).insert(key.clone(), detach.clone());
        Some(DetachEntryGuard {
            key,
            map: Arc::clone(detach_tokens),
        })
    } else {
        None
    };

    ConcurrentAction::Spawn(Box::pin(async move {
        let _detach_guard = detach_guard;
        let ctx = ToolContext {
            cwd,
            session_id,
            agent_id,
            file_tracker: task_tracker,
            tasks: task_store,
            sandbox: task_sandbox,
            notifications: Some(notifications),
            cancel: cancel.clone(),
            detach,
        };
        let error_display = error_display_for_call(&tool_name, &tool_args);
        let result = dispatch_tool(&tool_name, &ctx, tool_args).await;

        if cancel.is_cancelled() {
            if let Ok(output) = result {
                for change in &output.file_changes {
                    if let Some(path) = &change.staged_pre_path {
                        _ = std::fs::remove_file(path);
                    }
                }
            }
            Response::err(id, RpcError::request_cancelled("request cancelled"))
        } else {
            match result {
                Ok(output) => Response::ok_serialize(id, &output),
                Err(err) => {
                    let mut output = ToolOutput::error(err.to_string());
                    if let Some(display) = error_display {
                        output = output.with_display(display);
                    }
                    Response::ok_serialize(id, &output)
                }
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

fn dispatch_task_detach(id: Value, params: Value, detach_tokens: &DetachMap) -> ConcurrentAction {
    let parsed: TaskDetachParams = match parse_params(METHOD_TASK_DETACH, params) {
        Ok(parsed) => parsed,
        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
    };

    let key = parsed.request_id.to_string();
    let token = lock_unpoisoned(detach_tokens).get(&key).cloned();
    let detached = if let Some(token) = token {
        token.cancel();
        true
    } else {
        false
    };
    ConcurrentAction::Reply(Response::ok_serialize(id, &TaskDetachResult { detached }))
}

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "read" | "write" | "edit" | "glob" | "grep" | "bash" | "bash_output" | "bash_stop"
    )
}

fn error_display_for_call(name: &str, args: &Value) -> Option<ToolDisplay> {
    if !matches!(name, "glob" | "grep") {
        return None;
    }
    let pattern = args.get("pattern").and_then(Value::as_str)?;
    let path = args.get("path").and_then(Value::as_str);
    let summary = format_search_summary(pattern, path)?;
    Some(ToolDisplay::default().with_summary(summary))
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
mod tests;
