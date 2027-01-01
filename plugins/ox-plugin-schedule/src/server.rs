//! Bidirectional NDJSON-RPC 2.0 server loop and dispatch for `ox-plugin-schedule`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    ConcurrentAction, PeerHandle, Response, RpcError, parse_optional_params, parse_params,
    serve_ndjson_bidirectional,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, InitializeParams, PluginCapabilities,
    PluginCommandOutput, PluginManifest, ToolCallParams, ToolCallResult,
};
use ox_sys::sync::lock_unpoisoned;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::commands::{SCHEDULE_COMMAND_NAME, handle_command, schedule_command};
use crate::engine::{Clock, ScheduleEngine, SystemClock, canonicalize_best_effort_string};
use crate::store::resolve_store_path;
use crate::tools::{handle_tool_call, schedule_tools};

const PLUGIN_NAME: &str = "ox-plugin-schedule";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const ENV_SCHEDULE_SCOPE: &str = "OX_SCHEDULE_SCOPE";
const SCHEDULE_SCOPE_GLOBAL: &str = "global";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginConfig {
    store_path: Option<PathBuf>,
}

struct RunningEngine {
    engine: Arc<ScheduleEngine>,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

impl RunningEngine {
    fn stop(self) -> JoinHandle<()> {
        self.cancel.cancel();
        self.handle
    }
}

/// Serves bidirectional NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to
/// `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let scope_env = std::env::var(ENV_SCHEDULE_SCOPE).ok();
    let workspace = resolve_engine_workspace(scope_env.as_deref(), std::env::current_dir().ok());
    serve_with_clock_and_workspace(reader, writer, Arc::new(SystemClock), workspace).await
}

pub(crate) async fn serve_with_clock_and_workspace<R, W>(
    reader: R,
    writer: W,
    clock: Arc<dyn Clock>,
    workspace: Option<String>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let runtime: Arc<Mutex<Option<RunningEngine>>> = Arc::new(Mutex::new(None));
    let init_lock: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));
    let runtime_dispatch = Arc::clone(&runtime);

    let result = serve_ndjson_bidirectional(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        "schedule",
        move |req, _cancel, peer| {
            let id = req
                .id
                .expect("serve_ndjson_bidirectional filters notifications");
            let params = req.params.unwrap_or(Value::Null);

            match req.method.as_str() {
                "initialize" => {
                    let workspace = workspace.clone();
                    let runtime = Arc::clone(&runtime_dispatch);
                    let init_lock = Arc::clone(&init_lock);
                    let clock = Arc::clone(&clock);
                    let peer = peer.clone();
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match handle_initialize(params, workspace, runtime, init_lock, clock, peer)
                            .await
                        {
                            Ok(manifest) => Response::ok_serialize(id, &manifest),
                            Err(err) => Response::err(id, err),
                        }
                    }))
                }

                "command/list" => {
                    let list = CommandListResult {
                        commands: vec![schedule_command()],
                    };
                    ConcurrentAction::Reply(Response::ok_serialize(id, &list))
                }

                "command/invoke" => {
                    let runtime = Arc::clone(&runtime_dispatch);
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match handle_command_invoke(params, runtime).await {
                            Ok(output) => Response::ok_serialize(id, &output),
                            Err(err) => Response::err(id, err),
                        }
                    }))
                }

                "tool/call" => {
                    let runtime = Arc::clone(&runtime_dispatch);
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match handle_tool_call_rpc(params, runtime).await {
                            Ok(output) => Response::ok_serialize(id, &output),
                            Err(err) => Response::err(id, err),
                        }
                    }))
                }

                "shutdown" => {
                    if let Some(running) = lock_unpoisoned(&runtime_dispatch).as_ref() {
                        running.cancel.cancel();
                    }
                    ConcurrentAction::Shutdown(Response::ok(id, json!({})))
                }

                other => {
                    ConcurrentAction::Reply(Response::err(id, RpcError::method_not_found(other)))
                }
            }
        },
    )
    .await
    .context("failed to serve NDJSON-RPC loop");

    let running = lock_unpoisoned(&runtime).take();
    if let Some(running) = running {
        _ = running.stop().await;
    }

    result
}

fn resolve_engine_workspace(scope_env: Option<&str>, cwd: Option<PathBuf>) -> Option<String> {
    if scope_env.is_some_and(|val| val.trim().eq_ignore_ascii_case(SCHEDULE_SCOPE_GLOBAL)) {
        return None;
    }
    cwd.map(|dir| canonicalize_best_effort_string(&dir))
}

async fn handle_initialize(
    params: Value,
    workspace: Option<String>,
    runtime: Arc<Mutex<Option<RunningEngine>>>,
    init_lock: Arc<tokio::sync::Mutex<()>>,
    clock: Arc<dyn Clock>,
    peer: PeerHandle,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<Option<PluginConfig>> =
        parse_optional_params("initialize", params)?;
    let cfg = parsed.config.unwrap_or_default();
    let store_path = resolve_store_path(cfg.store_path.as_deref())
        .map_err(|err| RpcError::internal_error(format!("{err:#}")))?;

    let _init_guard = init_lock.lock().await;

    // Stop and join any previous timer loop before loading and spawning the replacement so two
    // loops never race on the store or standing_state notifications.
    let prior_engine = lock_unpoisoned(&runtime).take();
    let prior_active_count = if let Some(prev) = prior_engine {
        let engine = Arc::clone(&prev.engine);
        _ = prev.stop().await;
        engine.last_reported_active_count()
    } else {
        0
    };

    let peer_for_load = Arc::new(peer);
    let engine = tokio::task::spawn_blocking(move || {
        ScheduleEngine::load_with_workspace(
            store_path,
            workspace,
            clock,
            peer_for_load,
            prior_active_count,
        )
    })
    .await
    .map_err(|err| RpcError::internal_error(format!("initialize task failed: {err}")))?
    .map_err(|err| RpcError::internal_error(format!("{err:#}")))?;

    let cancel = CancellationToken::new();
    let handle = engine.spawn_loop(cancel.clone());

    _ = lock_unpoisoned(&runtime).replace(RunningEngine {
        engine,
        cancel,
        handle,
    });

    Ok(plugin_manifest())
}

async fn handle_command_invoke(
    params: Value,
    runtime: Arc<Mutex<Option<RunningEngine>>>,
) -> std::result::Result<PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;
    if invoke.name != SCHEDULE_COMMAND_NAME {
        return Err(RpcError::invalid_params(format!(
            "unknown command `{}`",
            invoke.name
        )));
    }
    let engine = active_engine(&runtime)?;
    tokio::task::spawn_blocking(move || handle_command(&engine, &invoke))
        .await
        .map_err(|err| RpcError::internal_error(format!("command task failed: {err}")))?
        .map_err(|err| RpcError::invalid_params(format!("{err:#}")))
}

async fn handle_tool_call_rpc(
    params: Value,
    runtime: Arc<Mutex<Option<RunningEngine>>>,
) -> std::result::Result<ToolCallResult, RpcError> {
    let call: ToolCallParams = parse_params("tool/call", params)?;
    let engine = active_engine(&runtime)?;
    tokio::task::spawn_blocking(move || handle_tool_call(&engine, &call))
        .await
        .map_err(|err| RpcError::internal_error(format!("tool task failed: {err}")))
}

fn active_engine(
    runtime: &Mutex<Option<RunningEngine>>,
) -> std::result::Result<Arc<ScheduleEngine>, RpcError> {
    lock_unpoisoned(runtime)
        .as_ref()
        .map(|running| Arc::clone(&running.engine))
        .ok_or_else(|| RpcError::internal_error("plugin not initialized"))
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        capabilities: PluginCapabilities {
            standing_hooks: true,
            ..PluginCapabilities::default()
        },
        tools: schedule_tools(),
        commands: vec![schedule_command()],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use ox_jsonrpc::{
        INTERNAL_ERROR, INVALID_PARAMS, LineReader, METHOD_NOT_FOUND, ParsedFrame, Request,
        Response, parse_frame, write_message,
    };
    use ox_protocol::plugin::{
        EnqueueDelivery, HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_STANDING_STATE,
        HostEnqueuePromptParams, HostEnqueuePromptResult, HostStandingStateParams,
        PluginCommandOutput, PluginManifest, ToolCallResult,
    };
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{resolve_engine_workspace, serve_with_clock_and_workspace};
    use crate::engine::canonicalize_best_effort_string;
    use crate::engine::test_support::TestClock;

    #[test]
    fn resolve_engine_workspace_honors_global_scope_and_canonicalizes_cwd() {
        let dir = TempDir::new().expect("tempdir");
        let link = dir.path().join("alias");
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).expect("create real");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        for global_val in ["global", "GLOBAL", " Global "] {
            assert_eq!(
                resolve_engine_workspace(Some(global_val), Some(link.clone())),
                None,
                "scope={global_val}"
            );
        }

        assert_eq!(
            resolve_engine_workspace(None, Some(link.clone())),
            Some(canonicalize_best_effort_string(&real))
        );
        assert_eq!(
            resolve_engine_workspace(Some("workspace"), Some(link)),
            Some(canonicalize_best_effort_string(&real))
        );
        assert_eq!(
            resolve_engine_workspace(None, Some(PathBuf::from("/nonexistent/ox-schedule-path"))),
            Some("/nonexistent/ox-schedule-path".to_owned())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn jsonrpc_round_trip_commands_standing_state_and_enqueue() {
        let (mut h, manifest) = TestHarness::start().await;
        assert_eq!(manifest.name, "ox-plugin-schedule");
        assert!(manifest.capabilities.standing_hooks);
        assert_eq!(manifest.commands.len(), 1);
        assert_eq!(manifest.commands[0].name, "schedule");
        assert_eq!(manifest.tools.len(), 3);
        assert!(manifest.tools.iter().all(|tool| tool.deferred));

        let (add_resp, add_notifs) = h
            .call(
                "command/invoke",
                json!({
                    "name": "schedule",
                    "args": "add in 15s Check build",
                    "context": { "session_id": "session-42", "cwd": "/repo" }
                }),
            )
            .await;
        let add_out: PluginCommandOutput =
            serde_json::from_value(add_resp.into_result().expect("add ok")).expect("decode add");
        assert!(add_out.content.contains("schedule-1"));
        assert_standing_state(&add_notifs, 1);

        let (list_resp, _) = h
            .call(
                "command/invoke",
                json!({ "name": "schedule", "args": "list" }),
            )
            .await;
        let list_out: PluginCommandOutput =
            serde_json::from_value(list_resp.into_result().expect("list ok")).expect("decode list");
        assert!(list_out.content.contains("schedule-1"));
        assert!(list_out.content.contains("Check build"));

        tokio::time::advance(Duration::from_secs(15)).await;
        let mut saw_standing_zero = false;
        let mut saw_enqueue = false;
        while !(saw_standing_zero && saw_enqueue) {
            let line = h
                .reader
                .read_line()
                .await
                .expect("read line")
                .expect("unexpected EOF");
            let ParsedFrame::Request(frame) = parse_frame(&line).expect("parse frame") else {
                panic!("expected request/notification frame");
            };
            match frame.method.as_str() {
                HOST_METHOD_STANDING_STATE => {
                    assert!(
                        saw_enqueue,
                        "standing_state(0) must be emitted after enqueue_prompt completes"
                    );
                    let st: HostStandingStateParams =
                        serde_json::from_value(frame.params.expect("standing params"))
                            .expect("decode standing");
                    assert_eq!(st.active_count, 0);
                    saw_standing_zero = true;
                }
                HOST_METHOD_ENQUEUE_PROMPT => {
                    let req_id = frame.id.expect("enqueue request id");
                    let params: HostEnqueuePromptParams =
                        serde_json::from_value(frame.params.expect("enqueue params"))
                            .expect("decode enqueue");
                    assert_eq!(params.prompt, "Check build");
                    assert_eq!(params.session_id.as_deref(), Some("session-42"));
                    assert!(params.wake_if_idle);
                    let reply = Response::ok_serialize(
                        req_id,
                        &HostEnqueuePromptResult {
                            accepted: true,
                            delivery: EnqueueDelivery::StartedTurn,
                        },
                    );
                    write_message(&mut h.writer, &reply)
                        .await
                        .expect("write enqueue reply");
                    saw_enqueue = true;
                }
                unexpected => panic!("unexpected outbound method `{unexpected}`"),
            }
        }

        h.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn jsonrpc_round_trip_deferred_tools_and_unknown_tool() {
        let (mut h, _) = TestHarness::start().await;

        let (create_resp, create_notifs) = h
            .call(
                "tool/call",
                json!({
                    "name": "schedule_create",
                    "arguments": { "cron": "0 9 * * 1-5", "tz": "UTC", "prompt": "Standup" },
                    "session_id": "session-42"
                }),
            )
            .await;
        let create_out: ToolCallResult =
            serde_json::from_value(create_resp.into_result().expect("create ok"))
                .expect("decode create");
        assert!(!create_out.is_error);
        let created_json: Value =
            serde_json::from_str(&create_out.content).expect("parse created json");
        assert_eq!(created_json["id"], "schedule-1");
        assert_standing_state(&create_notifs, 1);

        let (tool_list_resp, _) = h
            .call(
                "tool/call",
                json!({
                    "name": "schedule_list",
                    "arguments": { "include_disabled": false },
                    "session_id": "session-42"
                }),
            )
            .await;
        let tool_list_out: ToolCallResult =
            serde_json::from_value(tool_list_resp.into_result().expect("tool list ok"))
                .expect("decode tool list");
        assert!(!tool_list_out.is_error);
        let listed: Vec<Value> =
            serde_json::from_str(&tool_list_out.content).expect("parse list json");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], "schedule-1");

        let (cancel_resp, cancel_notifs) = h
            .call(
                "tool/call",
                json!({
                    "name": "schedule_cancel",
                    "arguments": { "id": "schedule-1" },
                    "session_id": "session-42"
                }),
            )
            .await;
        let cancel_out: ToolCallResult =
            serde_json::from_value(cancel_resp.into_result().expect("cancel ok"))
                .expect("decode cancel");
        assert!(!cancel_out.is_error);
        assert_standing_state(&cancel_notifs, 0);

        let (unknown_resp, _) = h
            .call(
                "tool/call",
                json!({
                    "name": "__ox_conformance_nonexistent_tool__",
                    "arguments": {}
                }),
            )
            .await;
        let unknown_out: ToolCallResult =
            serde_json::from_value(unknown_resp.into_result().expect("unknown ok"))
                .expect("decode unknown");
        assert!(unknown_out.is_error);

        h.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_pre_initialize_unknown_command_unknown_method_and_resets_standing() {
        let mut h = TestHarness::start_uninitialized();

        let (pre_init, _) = h
            .call(
                "command/invoke",
                json!({ "name": "schedule", "args": "list" }),
            )
            .await;
        assert_eq!(
            pre_init.into_result().expect_err("pre-init").code,
            INTERNAL_ERROR
        );

        let (unknown_method, _) = h.call("nonexistent/method", json!({})).await;
        assert_eq!(
            unknown_method
                .into_result()
                .expect_err("unknown method")
                .code,
            METHOD_NOT_FOUND
        );

        let store_a = h.dir.path().join("a.json");
        let store_b = h.dir.path().join("b.json");
        _ = h
            .call(
                "initialize",
                json!({ "protocol_version": 1, "config": { "store_path": store_a } }),
            )
            .await
            .0
            .into_result()
            .expect("init a");

        let (unknown_cmd, _) = h
            .call("command/invoke", json!({ "name": "other", "args": "" }))
            .await;
        assert_eq!(
            unknown_cmd.into_result().expect_err("unknown command").code,
            INVALID_PARAMS
        );

        let (_, add_notifs) = h
            .call(
                "command/invoke",
                json!({ "name": "schedule", "args": "add every 60s Ping" }),
            )
            .await;
        assert_standing_state(&add_notifs, 1);

        // Re-initializing onto an empty store emits standing_state(0).
        let (second_init_resp, second_init_notifs) = h
            .call(
                "initialize",
                json!({ "protocol_version": 1, "config": { "store_path": store_b } }),
            )
            .await;
        assert!(second_init_resp.into_result().is_ok());
        assert_standing_state(&second_init_notifs, 0);

        h.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn global_scope_lists_reports_standing_state_and_fires_across_workspaces() {
        let (mut h, _) = TestHarness::start_global().await;

        let (_, notifs_a) = h
            .call(
                "command/invoke",
                json!({
                    "name": "schedule",
                    "args": "add in 10s Workspace A check",
                    "context": { "session_id": "session-a", "cwd": "/ws/alpha" }
                }),
            )
            .await;
        assert_standing_state(&notifs_a, 1);

        let (_, notifs_b) = h
            .call(
                "command/invoke",
                json!({
                    "name": "schedule",
                    "args": "add in 10s Workspace B check",
                    "context": { "session_id": "session-b", "cwd": "/ws/beta" }
                }),
            )
            .await;
        assert_standing_state(&notifs_b, 2);

        let (list_resp, _) = h
            .call(
                "command/invoke",
                json!({ "name": "schedule", "args": "list" }),
            )
            .await;
        let list_out: PluginCommandOutput =
            serde_json::from_value(list_resp.into_result().expect("list ok")).expect("decode list");
        assert!(list_out.content.contains("Workspace A check"));
        assert!(list_out.content.contains("Workspace B check"));

        tokio::time::advance(Duration::from_secs(10)).await;
        let mut enqueued = Vec::new();
        let mut saw_standing_zero = false;
        while enqueued.len() < 2 || !saw_standing_zero {
            let line = h
                .reader
                .read_line()
                .await
                .expect("read line")
                .expect("unexpected EOF");
            let ParsedFrame::Request(frame) = parse_frame(&line).expect("parse frame") else {
                panic!("expected request/notification frame");
            };
            match frame.method.as_str() {
                HOST_METHOD_STANDING_STATE => {
                    assert_eq!(
                        enqueued.len(),
                        2,
                        "standing_state(0) must be emitted after all due enqueue_prompt calls finish"
                    );
                    let st: HostStandingStateParams =
                        serde_json::from_value(frame.params.expect("standing params"))
                            .expect("decode standing");
                    assert_eq!(st.active_count, 0);
                    saw_standing_zero = true;
                }
                HOST_METHOD_ENQUEUE_PROMPT => {
                    let req_id = frame.id.expect("enqueue request id");
                    let params: HostEnqueuePromptParams =
                        serde_json::from_value(frame.params.expect("enqueue params"))
                            .expect("decode enqueue");
                    enqueued.push((params.session_id, params.prompt));
                    let reply = Response::ok_serialize(
                        req_id,
                        &HostEnqueuePromptResult {
                            accepted: true,
                            delivery: EnqueueDelivery::StartedTurn,
                        },
                    );
                    write_message(&mut h.writer, &reply)
                        .await
                        .expect("write enqueue reply");
                }
                unexpected => panic!("unexpected outbound method `{unexpected}`"),
            }
        }
        assert_eq!(
            enqueued,
            vec![
                (Some("session-a".to_owned()), "Workspace A check".to_owned()),
                (Some("session-b".to_owned()), "Workspace B check".to_owned()),
            ]
        );

        h.shutdown().await;
    }

    #[tokio::test]
    async fn command_invoke_under_store_lock_does_not_block_dispatch() {
        let (mut h, _) = TestHarness::start().await;

        // Hold the store lock so a concurrent `command/invoke` parks in `spawn_blocking`, while a
        // subsequent `command/list` must still reply immediately without waiting on the lock.
        let store_path = h.dir.path().join("schedules.json");
        let store_lock =
            crate::store::acquire_store_lock(&store_path, Duration::from_secs(1)).expect("lock");
        let blocked_id = h.next_id;
        h.next_id += 1;
        write_message(
            &mut h.writer,
            &Request::new(
                blocked_id,
                "command/invoke",
                json!({ "name": "schedule", "args": "add every 60s Blocked" }),
            ),
        )
        .await
        .expect("write blocked command");

        let list_id = h.next_id;
        h.next_id += 1;
        write_message(
            &mut h.writer,
            &Request::new(list_id, "command/list", json!({})),
        )
        .await
        .expect("write command/list");

        let first_line = h
            .reader
            .read_line()
            .await
            .expect("read line")
            .expect("unexpected EOF");
        let ParsedFrame::Response(list_resp) = parse_frame(&first_line).expect("parse frame")
        else {
            panic!("expected command/list response before blocked command");
        };
        assert_eq!(list_resp.id, json!(list_id));
        assert!(list_resp.into_result().is_ok());

        drop(store_lock);
        let mut saw_blocked = false;
        while !saw_blocked {
            let line = h
                .reader
                .read_line()
                .await
                .expect("read line")
                .expect("unexpected EOF");
            if let ParsedFrame::Response(resp) = parse_frame(&line).expect("parse frame") {
                assert_eq!(resp.id, json!(blocked_id));
                assert!(resp.into_result().is_ok());
                saw_blocked = true;
            }
        }

        h.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reinitialize_stops_prior_timer_loop() {
        let (mut h, _) = TestHarness::start().await;

        let (_, add_notifs) = h
            .call(
                "command/invoke",
                json!({
                    "name": "schedule",
                    "args": "add every 10s Ping",
                    "context": { "session_id": "session-1", "cwd": "/repo" }
                }),
            )
            .await;
        assert_standing_state(&add_notifs, 1);

        // Re-initialize onto an empty store while schedules are active and verify the prior timer
        // loop is stopped and never fires after re-initialize completes.
        let store_b = h.dir.path().join("second_init.json");
        let (second_init_resp, second_init_notifs) = h
            .call(
                "initialize",
                json!({ "protocol_version": 1, "config": { "store_path": store_b } }),
            )
            .await;
        assert!(second_init_resp.into_result().is_ok());
        assert_standing_state(&second_init_notifs, 0);

        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), h.reader.read_line())
                .await
                .is_err(),
            "prior timer loop must not fire after re-initialize"
        );

        h.shutdown().await;
    }

    struct TestHarness {
        dir: TempDir,
        writer: tokio::io::DuplexStream,
        reader: LineReader<tokio::io::DuplexStream>,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
        next_id: i64,
    }

    impl TestHarness {
        fn start_uninitialized() -> Self {
            let dir = TempDir::new().expect("tempdir");
            let workspace = Some(canonicalize_best_effort_string(dir.path()));
            Self::start_uninitialized_in(dir, workspace)
        }

        fn start_uninitialized_in(dir: TempDir, workspace: Option<String>) -> Self {
            let clock = TestClock::new("2026-06-01T10:00:00Z");
            let (writer, server_r) = tokio::io::duplex(16 * 1024);
            let (server_w, client_r) = tokio::io::duplex(16 * 1024);
            let server = tokio::spawn(serve_with_clock_and_workspace(
                server_r, server_w, clock, workspace,
            ));
            Self {
                dir,
                writer,
                reader: LineReader::new(client_r),
                server,
                next_id: 1,
            }
        }

        async fn start() -> (Self, PluginManifest) {
            let dir = TempDir::new().expect("tempdir");
            let workspace = Some(canonicalize_best_effort_string(dir.path()));
            Self::start_with_workspace(dir, workspace).await
        }

        async fn start_global() -> (Self, PluginManifest) {
            let dir = TempDir::new().expect("tempdir");
            Self::start_with_workspace(dir, None).await
        }

        async fn start_with_workspace(
            dir: TempDir,
            workspace: Option<String>,
        ) -> (Self, PluginManifest) {
            let mut harness = Self::start_uninitialized_in(dir, workspace);
            let store_path = harness.dir.path().join("schedules.json");
            let (resp, notifs) = harness
                .call(
                    "initialize",
                    json!({ "protocol_version": 1, "config": { "store_path": store_path } }),
                )
                .await;
            assert_eq!(notifs, Vec::new());
            let manifest: PluginManifest =
                serde_json::from_value(resp.into_result().expect("init ok"))
                    .expect("decode manifest");
            (harness, manifest)
        }

        async fn call(&mut self, method: &str, params: Value) -> (Response, Vec<Request>) {
            let id = self.next_id;
            self.next_id += 1;
            let req = Request::new(id, method, params);
            write_message(&mut self.writer, &req)
                .await
                .expect("write request");
            let mut notifications = Vec::new();
            loop {
                let line = self
                    .reader
                    .read_line()
                    .await
                    .expect("read line")
                    .expect("unexpected EOF");
                match parse_frame(&line).expect("parse frame") {
                    ParsedFrame::Response(resp) => return (resp, notifications),
                    ParsedFrame::Request(frame) => notifications.push(frame),
                }
            }
        }

        async fn shutdown(mut self) {
            let (resp, _) = self.call("shutdown", json!({})).await;
            assert_eq!(resp.into_result().expect("shutdown ok"), json!({}));
            drop(self.writer);
            self.server.await.expect("join server").expect("server ok");
        }
    }

    fn assert_standing_state(notifs: &[Request], expected_active: usize) {
        assert_eq!(notifs.len(), 1, "expected 1 standing_state notification");
        assert_eq!(notifs[0].method, HOST_METHOD_STANDING_STATE);
        let parsed: HostStandingStateParams =
            serde_json::from_value(notifs[0].params.clone().expect("standing params"))
                .expect("decode standing_state");
        assert_eq!(parsed.active_count, expected_active);
    }
}
