#![cfg(feature = "server")]

//! Hermetic integration tests for `ox-daemon`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use indoc::indoc;
use ox_acp::{
    AcpSession, AcpSessionRequest, DetachedPermissionPolicy, SessionFactory, SessionHost,
    SessionHostConfig,
};
use ox_core::agent::AgentConfig;
use ox_core::config::CompactionConfig;
use ox_core::message::ToolSpec;
use ox_core::plugin::{
    NoopHostCallback, PluginCommand, PluginCommandOutputMode, PluginLifecycleEvent, PluginManager,
    PluginManifest,
};
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedWire, StubTool, TEST_MODEL, text_turn, tool_call_turn,
};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use ox_daemon::{
    DaemonAttachMode, DaemonClient, DaemonFrame, DaemonServer, DaemonServerConfig,
    SessionCloseResult, SessionForkParams, SessionInjectContextResult,
    SessionInvokePluginCommandParams, SessionRewindParams,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct GatedTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
    name: &'static str,
    read_only: bool,
}

#[async_trait]
impl Tool for GatedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: "gated test tool".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: self.read_only,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::ok("gated-ok"))
    }
}

struct DangerTool {
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for DangerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "danger_tool".to_owned(),
            description: "requires approval".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.executions.fetch_add(1, Ordering::AcqRel);
        Ok(ToolOutput::ok("ran"))
    }
}

struct FallbackTool {
    name: &'static str,
    reply: &'static str,
}

#[async_trait]
impl Tool for FallbackTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: "fallback workspace tool".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(self.reply))
    }
}

struct TestSessionFactory {
    workdir: PathBuf,
    builder: Arc<dyn Fn(AcpSessionRequest, PathBuf) -> Result<AcpSession> + Send + Sync>,
}

#[async_trait]
impl SessionFactory for TestSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        (self.builder)(req, self.workdir.clone())
    }
}

fn spawn_test_daemon(
    dir: &TempDir,
    store: Option<Arc<Mutex<SessionStore>>>,
    policy: DetachedPermissionPolicy,
    auto_started: bool,
    idle_timeout: Option<Duration>,
    builder: impl Fn(AcpSessionRequest, PathBuf) -> Result<AcpSession> + Send + Sync + 'static,
) -> (
    PathBuf,
    CancellationToken,
    Arc<AtomicUsize>,
    Arc<Notify>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let socket_path = dir.path().join("daemon.sock");
    let mut host_cfg = SessionHostConfig::daemon(1024 * 1024);
    host_cfg.session_store = store;
    host_cfg.detached_permission_policy = policy;

    let factory = Arc::new(TestSessionFactory {
        workdir: dir.path().to_path_buf(),
        builder: Arc::new(builder),
    });
    let host = SessionHost::new(host_cfg, factory);
    let shutdown = CancellationToken::new();
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path: socket_path.clone(),
            config_path: None,
            auto_started,
            idle_timeout,
            shutdown: shutdown.clone(),
        },
        host,
    );
    let standing_hooks = server.active_standing_hooks_counter();
    let activity_notify = server.activity_notify();
    let join = tokio::spawn(server.run());
    (socket_path, shutdown, standing_hooks, activity_notify, join)
}

async fn connect_ready(socket_path: &std::path::Path) -> DaemonClient {
    ox_daemon::wait_for_daemon_connect(socket_path, Duration::from_secs(3))
        .await
        .expect("connect to test daemon")
}

#[tokio::test]
async fn multi_client_detach_survives_in_flight_turn_and_replays_monotonic_seq() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_clone = Arc::clone(&started);
    let release_clone = Arc::clone(&release);
    let store_clone = Arc::clone(&store);

    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        Some(Arc::clone(&store)),
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |_req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([
                tool_call_turn("call_1", "wait_tool", json!({})),
                text_turn("completed while detached"),
            ]));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(GatedTool {
                started: Arc::clone(&started_clone),
                release: Arc::clone(&release_clone),
                name: "wait_tool",
                read_only: true,
            }));
            let sid = "session_detach_replay";
            {
                let guard = store_clone.lock().expect("lock store");
                guard
                    .create_session(
                        sid,
                        "detach test",
                        TEST_MODEL,
                        &workdir.display().to_string(),
                    )
                    .expect("create session");
            }
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .tools(tools)
                .build()
                .with_session(Arc::clone(&store_clone), sid);
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("init c1");
    let created = c1
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();
    _ = c1
        .send_request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run gated tool" }] }),
        )
        .await
        .expect("send prompt");
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("gated tool should start");
    c1.close_connection().await.expect("close c1");
    drop(c1);

    // Client 2 checks daemon/status and daemon/list_sessions: session is still live and running.
    let mut c2 = connect_ready(&socket_path).await;
    _ = c2.initialize(None).await.expect("init c2");
    let status = c2.status().await.expect("status");
    assert_eq!(status.live_sessions, 1);
    let listed = c2.list_sessions(None).await.expect("list_sessions");
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].session_id, session_id);
    assert_eq!(listed.sessions[0].state, "running");

    // Client 2 attaches with `after_seq = Some(0)` -> receives delta replay + live completion.
    let attached = c2
        .attach(&session_id, DaemonAttachMode::Observer, Some(0))
        .await
        .expect("attach c2");
    assert_eq!(attached.replayed_from, "delta");
    assert!(attached.latest_seq >= 1);

    // Release the tool so the turn completes while c2 is attached.
    release.notify_one();
    assert_monotonic_turn_completion(&mut c2, "completed while detached").await;

    // Client 3 attaches with `after_seq = None` -> snapshot replay from SQLite.
    let mut c3 = connect_ready(&socket_path).await;
    _ = c3.initialize(None).await.expect("init c3");
    let snap = c3
        .attach(&session_id, DaemonAttachMode::Observer, None)
        .await
        .expect("snapshot attach");
    assert_eq!(snap.replayed_from, "snapshot");
    assert_replayed_text(&mut c3, "completed while detached").await;

    c3.shutdown(false).await.expect("daemon/shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server exits")
        .expect("join")
        .expect("server ok");
}

#[tokio::test]
async fn multi_client_permission_arbitration_and_detached_park_with_timeout() {
    let dir = TempDir::new().expect("tempdir");
    let executions = Arc::new(AtomicUsize::new(0));
    let exec_clone = Arc::clone(&executions);
    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::ParkWithTimeout(Some(Duration::from_secs(10))),
        false,
        None,
        move |req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([
                tool_call_turn("call_1", "danger_tool", json!({})),
                text_turn("after tool 1"),
                tool_call_turn("call_2", "danger_tool", json!({})),
                text_turn("after tool 2"),
            ]));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(DangerTool {
                executions: Arc::clone(&exec_clone),
            }));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .tools(tools)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("init c1");
    let created = c1
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();

    let mut c2 = connect_ready(&socket_path).await;
    _ = c2.initialize(None).await.expect("init c2");
    _ = c2
        .attach(&session_id, DaemonAttachMode::Interactive, Some(0))
        .await
        .expect("attach c2");

    let mut c_obs = connect_ready(&socket_path).await;
    _ = c_obs.initialize(None).await.expect("init obs");
    _ = c_obs
        .attach(&session_id, DaemonAttachMode::Observer, Some(0))
        .await
        .expect("attach obs");

    let p1_id = c1
        .send_request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run danger 1" }] }),
        )
        .await
        .expect("send prompt 1");

    // Both c1 and c2 receive `session/request_permission`.
    let req_c1 = wait_for_permission_request(&mut c1).await;
    let req_c2 = wait_for_permission_request(&mut c2).await;
    assert_eq!(req_c1, req_c2);

    // c2 approves first -> c1 receives `$/cancel_request` and turn completes.
    c2.send_response(
        req_c2.clone(),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    )
    .await
    .expect("c2 allow");

    assert_cancel_and_end_turn(&mut c1, &req_c1, &p1_id).await;

    // Detach both interactive clients, trigger turn 2 -> parks in `waiting_permission`, then
    // times out and fails closed (`Deny`).
    c2.detach(&session_id).await.expect("detach c2");
    _ = c1
        .send_request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run danger 2" }] }),
        )
        .await
        .expect("send prompt 2");
    c1.detach(&session_id).await.expect("detach c1");

    wait_for_session_state(&mut c_obs, &session_id, "waiting_permission").await;

    // Switch to virtual time once the parked prompt is visible so the timeout fires
    // deterministically without relying on wall-clock sleeps.
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(11)).await;

    assert_replayed_text(&mut c_obs, "after tool 2").await;
    assert_eq!(
        executions.load(Ordering::Acquire),
        1,
        "detached timeout must deny call_2 without executing DangerTool"
    );
    c_obs.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("exit")
        .expect("join")
        .expect("ok");
}

#[tokio::test]
async fn dynamic_capability_router_falls_back_when_capable_client_disconnects() {
    let dir = TempDir::new().expect("tempdir");

    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            req.capability_router.set_fallback_tool(
                "read",
                Arc::new(FallbackTool {
                    name: "read",
                    reply: "from-workspace-fallback",
                }),
            );
            let wire = Arc::new(ScriptedWire::from_turns([
                tool_call_turn("call_1", "read", json!({ "path": "a.txt" })),
                text_turn("done"),
            ]));
            let mut tools = ToolRegistry::new();
            for tool in req.tool_overrides {
                tools.register(tool);
            }
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .tools(tools)
                .build();
            Ok(AcpSession::new(agent))
        },
    );

    // Client 1 creates session with `fs.readTextFile`, then detaches.
    let mut c1 = connect_ready(&socket_path).await;
    _ = c1
        .initialize(Some(json!({ "fs": { "readTextFile": true } })))
        .await
        .expect("init c1");
    let created = c1
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();
    c1.detach(&session_id).await.expect("detach c1");

    // Client 2 (no fs capability) attaches and runs a prompt invoking `read` -> falls back cleanly.
    // An observer advertising `fs.readTextFile` must NOT hijack `CapabilityRouter`.
    let mut c_obs = connect_ready(&socket_path).await;
    _ = c_obs
        .initialize(Some(json!({ "fs": { "readTextFile": true } })))
        .await
        .expect("init obs");
    _ = c_obs
        .attach(&session_id, DaemonAttachMode::Observer, Some(0))
        .await
        .expect("attach obs");

    let mut c2 = connect_ready(&socket_path).await;
    _ = c2.initialize(None).await.expect("init c2");
    _ = c2
        .attach(&session_id, DaemonAttachMode::Interactive, Some(0))
        .await
        .expect("attach c2");

    let prompt_res = c2
        .call(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "read a.txt" }],
            }),
        )
        .await
        .expect("prompt ok");
    assert_eq!(prompt_res["stopReason"], "end_turn");

    let mut saw_fallback_output = false;
    while let Ok(Ok(Some(frame))) =
        tokio::time::timeout(Duration::from_millis(100), c2.next_frame()).await
    {
        if let DaemonFrame::Notification(n) = frame
            && n.method == "session/update"
            && let Some(params) = n.params
            && params["update"]["sessionUpdate"] == "tool_call_update"
            && params["update"]["rawOutput"] == "from-workspace-fallback"
        {
            saw_fallback_output = true;
            break;
        }
    }
    assert!(
        saw_fallback_output,
        "expected workspace fallback tool output"
    );

    c2.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("exit")
        .expect("join")
        .expect("ok");
}

#[tokio::test]
async fn stale_socket_recovery_and_auto_start_idle_shutdown_predicate() {
    let dir = TempDir::new().expect("tempdir");
    let stale_sock = dir.path().join("daemon.sock");

    // Leave a stale socket file behind before starting the daemon.
    let stale_listener = UnixListener::bind(&stale_sock).expect("bind stale");
    drop(stale_listener);
    assert!(stale_sock.exists());

    let (socket_path, _shutdown, standing_hooks, activity_notify, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        true,
        Some(Duration::from_secs(30)),
        |req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([]));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        },
    );

    // Hold a standing hook active so the daemon does NOT idle-exit while hooks > 0.
    standing_hooks.store(1, Ordering::Release);
    let mut client = connect_ready(&socket_path).await;
    let status = client.status().await.expect("status");
    assert!(status.auto_started);
    assert_eq!(status.active_standing_hooks, 1);
    let disconnected = activity_notify.notified();
    tokio::pin!(disconnected);
    disconnected.as_mut().enable();
    client.close_connection().await.expect("close");
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), disconnected)
        .await
        .expect("server should observe client disconnect before pausing time");

    // Switch to virtual time once the server has observed disconnect so the idle timer check is
    // deterministic and free of wall-clock sleeps.
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert!(
        !server_task.is_finished(),
        "daemon must not idle-exit while active_standing_hooks > 0"
    );

    // Release the standing hook and notify -> daemon exits after idle_timeout (30s).
    standing_hooks.store(0, Ordering::Release);
    activity_notify.notify_waiters();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(31)).await;

    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("auto-started daemon must idle-exit once all counters are zero")
        .expect("join")
        .expect("server ok");
}

#[tokio::test]
async fn cross_client_cancel_request_isolation_and_ahead_seq_snapshot_fallback() {
    let dir = TempDir::new().expect("tempdir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_clone = Arc::clone(&started);
    let release_clone = Arc::clone(&release);

    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |_req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([
                tool_call_turn("call_1", "wait_tool", json!({})),
                text_turn("survived foreign cancel"),
            ]));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(GatedTool {
                started: Arc::clone(&started_clone),
                release: Arc::clone(&release_clone),
                name: "wait_tool",
                read_only: true,
            }));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .tools(tools)
                .build();
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("init c1");
    let created = c1
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();

    let mut c2 = connect_ready(&socket_path).await;
    _ = c2.initialize(None).await.expect("init c2");
    // `after_seq = 999` exceeds `latest_seq` -> must fall back to snapshot replay.
    let attached = c2
        .attach(&session_id, DaemonAttachMode::Interactive, Some(999))
        .await
        .expect("attach c2");
    assert_eq!(attached.replayed_from, "snapshot");

    let p1_id = c1
        .send_request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "run" }] }),
        )
        .await
        .expect("prompt c1");
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("tool started");

    // Client 2 sends `$/cancel_request` with client 1's numeric requestId -> must NOT cancel c1!
    c2.send_notification("$/cancel_request", json!({ "requestId": p1_id }))
        .await
        .expect("send foreign cancel");
    // Fence through `SessionWorker`'s FIFO `cmd_tx` so the queued `CancelRequest` is guaranteed
    // to be processed before releasing the gated tool.
    _ = c2
        .call(
            "session/set_mode",
            json!({ "sessionId": session_id, "modeId": "manual" }),
        )
        .await
        .expect("fence through worker cmd_tx after foreign cancel");
    release.notify_one();

    // Client 1's turn completes normally with `end_turn` (not `cancelled`).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut stop_reason = None;
    while tokio::time::Instant::now() < deadline && stop_reason.is_none() {
        if let Ok(Ok(Some(DaemonFrame::Response(r)))) =
            tokio::time::timeout(Duration::from_millis(500), c1.next_frame()).await
            && r.id == p1_id
        {
            stop_reason = r
                .result
                .and_then(|v| v["stopReason"].as_str().map(str::to_owned));
        }
    }
    assert_eq!(stop_reason.as_deref(), Some("end_turn"));

    c2.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("exit")
        .expect("join")
        .expect("ok");
}

#[tokio::test]
async fn plugin_lifecycle_restart_refreshes_session_commands() {
    let dir = TempDir::new().expect("tempdir");
    let socket_path = dir.path().join("lifecycle.sock");
    let (lifecycle_tx, lifecycle_rx) = tokio::sync::mpsc::unbounded_channel();

    let mock_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest::new("mock-plugin", "0.1.0"))
            .connect()
            .await
            .expect("connect mock plugin"),
    );
    let plugin_for_factory = Arc::clone(&mock_plugin);
    let mut host_cfg = SessionHostConfig::daemon(1024 * 1024);
    host_cfg.plugin_lifecycle_rx = Some(lifecycle_rx);
    let factory = Arc::new(TestSessionFactory {
        workdir: dir.path().to_path_buf(),
        builder: Arc::new(move |req, cwd| {
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let mut agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler);
            agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
                Arc::clone(&plugin_for_factory),
            ]))));
            Ok(AcpSession::new(agent))
        }),
    });
    let host = SessionHost::new(host_cfg, factory);
    let shutdown = CancellationToken::new();
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path: socket_path.clone(),
            config_path: None,
            auto_started: false,
            idle_timeout: None,
            shutdown: shutdown.clone(),
        },
        host,
    );
    let join = tokio::spawn(server.run());

    let mut client = connect_ready(&socket_path).await;
    _ = client.initialize(None).await.expect("initialize");
    let created = client
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();

    // Drain initial available_commands_update from session creation.
    wait_for_available_commands_update(&mut client, &session_id).await;

    lifecycle_tx
        .send(PluginLifecycleEvent::Restarted {
            plugin: "mock-plugin".to_owned(),
        })
        .expect("send Restarted event");
    wait_for_available_commands_update(&mut client, &session_id).await;

    // Dropping the sender closes the monitor cleanly without affecting the daemon.
    drop(lifecycle_tx);
    let status = client.status().await.expect("status after sender drop");
    assert_eq!(status.live_sessions, 1);

    shutdown.cancel();
    join.await.expect("join server").expect("server ok");
    _ = mock_plugin.shutdown().await;
}

#[tokio::test]
async fn list_sessions_filters_by_cwd_and_force_shutdown_aborts_blocked_turn() {
    let dir = TempDir::new().expect("tempdir");
    let work_a = dir.path().join("project-a");
    let work_b = dir.path().join("project-b");
    std::fs::create_dir_all(&work_a).expect("create work_a");
    std::fs::create_dir_all(&work_b).expect("create work_b");

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_clone = Arc::clone(&started);
    let release_clone = Arc::clone(&release);

    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, default_dir| {
            let cwd = req.cwd.unwrap_or(default_dir);
            let wire = Arc::new(ScriptedWire::from_turns([
                tool_call_turn("call_block", "wait_tool", json!({})),
                text_turn("unreachable"),
            ]));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(GatedTool {
                started: Arc::clone(&started_clone),
                release: Arc::clone(&release_clone),
                name: "wait_tool",
                read_only: true,
            }));
            let agent = AgentTestBuilder::new(cwd).wire(wire).tools(tools).build();
            Ok(AcpSession::new(agent))
        },
    );

    let mut client = connect_ready(&socket_path).await;
    _ = client.initialize(None).await.expect("init");

    let sa = client
        .call(
            "session/new",
            json!({ "cwd": work_a.display().to_string() }),
        )
        .await
        .expect("session a");
    let sid_a = sa["sessionId"].as_str().expect("sid_a").to_owned();
    let sb = client
        .call(
            "session/new",
            json!({ "cwd": work_b.display().to_string() }),
        )
        .await
        .expect("session b");
    let sid_b = sb["sessionId"].as_str().expect("sid_b").to_owned();

    let all = client.list_sessions(None).await.expect("list all");
    assert_eq!(all.sessions.len(), 2);

    let only_a = client
        .list_sessions(Some(work_a.clone()))
        .await
        .expect("list work_a");
    assert_eq!(only_a.sessions.len(), 1);
    assert_eq!(only_a.sessions[0].session_id, sid_a);

    let only_b = client
        .list_sessions(Some(work_b.clone()))
        .await
        .expect("list work_b");
    assert_eq!(only_b.sessions.len(), 1);
    assert_eq!(only_b.sessions[0].session_id, sid_b);

    // Block a turn inside GatedTool (never released) and verify `daemon/shutdown { force: true }`
    // terminates the server promptly without hanging on the active turn.
    _ = client
        .send_request(
            "session/prompt",
            json!({ "sessionId": sid_a, "prompt": [{ "type": "text", "text": "block" }] }),
        )
        .await
        .expect("send prompt");
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("tool should start");

    client.shutdown(true).await.expect("force shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("force shutdown must exit promptly")
        .expect("join")
        .expect("server ok");
}

#[tokio::test]
async fn run_with_cleanup_rejects_connects_during_cleanup_and_unlinks_socket_after() {
    let dir = TempDir::new().expect("tempdir");
    let socket_path = dir.path().join("cleanup-order.sock");
    let workdir = dir.path().to_path_buf();
    let shutdown = CancellationToken::new();

    let factory = Arc::new(TestSessionFactory {
        workdir,
        builder: Arc::new(|req, default_dir| {
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let agent = AgentTestBuilder::new(req.cwd.unwrap_or(default_dir))
                .wire(wire)
                .build();
            Ok(AcpSession::new(agent))
        }),
    });
    let host = SessionHost::new(SessionHostConfig::daemon(1024 * 1024), factory);
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path: socket_path.clone(),
            config_path: None,
            auto_started: false,
            idle_timeout: None,
            shutdown,
        },
        host,
    );

    let cleanup_entered = Arc::new(Notify::new());
    let release_cleanup = Arc::new(Notify::new());
    let cleanup_entered_clone = Arc::clone(&cleanup_entered);
    let release_cleanup_clone = Arc::clone(&release_cleanup);
    let cleanup_sock = socket_path.clone();

    let server_task = tokio::spawn(async move {
        server
            .run_with_cleanup(move || async move {
                assert!(
                    cleanup_sock.exists(),
                    "socket path should remain reserved while on_shutdown runs"
                );
                assert!(
                    DaemonClient::connect(&cleanup_sock).await.is_err(),
                    "new client connects must fail once listener drops before on_shutdown"
                );
                cleanup_entered_clone.notify_one();
                release_cleanup_clone.notified().await;
            })
            .await
    });

    let mut client = connect_ready(&socket_path).await;
    client.shutdown(false).await.expect("daemon shutdown");
    drop(client);

    tokio::time::timeout(Duration::from_secs(2), cleanup_entered.notified())
        .await
        .expect("on_shutdown should start after daemon/shutdown");
    assert!(
        socket_path.exists(),
        "socket path should still exist while on_shutdown is blocked"
    );
    assert!(
        DaemonClient::connect(&socket_path).await.is_err(),
        "connect must fail while on_shutdown is running"
    );

    release_cleanup.notify_one();
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should finish after on_shutdown")
        .expect("join server")
        .expect("server ok");
    assert!(
        !socket_path.exists(),
        "socket path must be unlinked after run_with_cleanup returns"
    );
}

#[tokio::test]
async fn daemon_client_session_extension_helpers_roundtrip() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let wire: Arc<dyn ox_core::client::Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("turn 1"),
        text_turn("turn 2"),
        text_turn("btw reply"),
    ]));
    let (socket_path, shutdown, _, _, server_join) = spawn_test_daemon(
        &dir,
        Some(Arc::clone(&store)),
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            let mut cfg = AgentConfig::new(TEST_MODEL);
            cfg.system = Some("Daemon test prompt.".to_owned());
            cfg.context_window = Some(100_000);
            cfg.compaction = CompactionConfig {
                enabled: true,
                auto_compact_pct: 75,
                keep_recent_tokens: 1,
                ..CompactionConfig::default()
            };
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(StubTool::new("read").read_only()));
            tools.register(Arc::new(StubTool::new("write")));
            let agent = AgentTestBuilder::new(req.cwd.unwrap_or(workdir))
                .wire(Arc::clone(&wire))
                .config(cfg)
                .tools(tools)
                .build();
            Ok(AcpSession::new(agent))
        },
    );

    let mut client =
        ox_daemon::wait_for_daemon_connect(&socket_path, Duration::from_secs(5)).await?;
    _ = client.initialize(None).await?;

    let created = client.call("session/new", json!({})).await?;
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();
    wait_for_available_commands_update(&mut client, &session_id).await;

    let meta = client.session_context_metadata(&session_id).await?;
    assert_eq!(meta.tool_count, 2);
    assert_eq!(meta.auto_compact_threshold_pct, Some(75));

    _ = client
        .call(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": "hello 1" }),
        )
        .await?;
    _ = client
        .call(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": "hello 2" }),
        )
        .await?;

    let btw = client
        .session_btw(&session_id, "side check", "btw-daemon-1")
        .await?;
    assert!(btw.ok);
    assert_eq!(btw.btw_id, "btw-daemon-1");
    let mut saw_btw_tag = false;
    while let Ok(Ok(Some(frame))) =
        tokio::time::timeout(Duration::from_millis(50), client.next_frame()).await
    {
        if let DaemonFrame::Notification(n) = frame
            && n.method == "session/update"
            && let Some(params) = n.params
            && params["_meta"]["btwId"] == "btw-daemon-1"
        {
            assert!(params["_meta"]["seq"].as_u64().is_some());
            saw_btw_tag = true;
        }
    }
    assert!(saw_btw_tag);

    let rewound = client
        .session_rewind(SessionRewindParams::new(&session_id, 1))
        .await?;
    assert_eq!(rewound.turn_index, 1);
    assert_eq!(rewound.message_count, 2);

    let compact = client.session_compact(&session_id, None).await?;
    assert!(!compact.compacted);
    assert_eq!(compact.reason.as_deref(), Some("nothing_to_compact"));

    let detach = client.session_detach_task(&session_id).await?;
    assert!(!detach.detached);
    client.notify_session_detach_task(&session_id).await?;

    let forked = client
        .session_fork(SessionForkParams::new(&session_id).with_read_only(true))
        .await?;
    let forked_meta = client.session_context_metadata(&forked.session_id).await?;
    assert_eq!(forked_meta.tool_count, 1);

    assert!(client.session_context_metadata("missing").await.is_err());

    assert_observer_session_extension_access(&socket_path, &session_id).await?;

    client.close_connection().await?;
    shutdown.cancel();
    server_join.await??;
    Ok(())
}

async fn assert_observer_session_extension_access(
    socket_path: &std::path::Path,
    session_id: &str,
) -> Result<()> {
    let mut observer =
        ox_daemon::wait_for_daemon_connect(socket_path, Duration::from_secs(5)).await?;
    _ = observer.initialize(None).await?;
    _ = observer
        .attach(session_id, DaemonAttachMode::Observer, None)
        .await?;
    let obs_meta = observer.session_context_metadata(session_id).await?;
    assert_eq!(obs_meta.tool_count, 2);
    assert!(
        observer
            .session_rewind(SessionRewindParams::new(session_id, 0))
            .await
            .is_err()
    );
    assert!(observer.session_compact(session_id, None).await.is_err());
    assert!(
        observer
            .session_btw(session_id, "blocked", "btw-obs")
            .await
            .is_err()
    );
    assert!(observer.session_detach_task(session_id).await.is_err());
    assert!(
        observer
            .session_inject_context(session_id, "blocked")
            .await
            .is_err()
    );
    observer.close_connection().await
}

async fn assert_monotonic_turn_completion(client: &mut DaemonClient, expected_text: &str) {
    let mut sequences = Vec::new();
    let mut saw_final_text = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !saw_final_text {
        let frame = tokio::time::timeout(Duration::from_secs(2), client.next_frame())
            .await
            .expect("frame timeout")
            .expect("frame ok")
            .expect("some frame");
        if let DaemonFrame::Notification(notification) = frame
            && notification.method == "session/update"
            && let Some(params) = notification.params
        {
            if let Some(seq) = params["_meta"]["seq"].as_u64() {
                sequences.push(seq);
            }
            if params["update"]["sessionUpdate"] == "agent_message_chunk"
                && params["update"]["content"]["text"] == expected_text
            {
                saw_final_text = true;
            }
        }
    }
    assert!(saw_final_text, "client must receive `{expected_text}`");
    for pair in sequences.windows(2) {
        assert_eq!(
            pair[1],
            pair[0] + 1,
            "non-monotonic or duplicate sequences: {sequences:?}"
        );
    }
}

async fn wait_for_session_state(client: &mut DaemonClient, session_id: &str, expected_state: &str) {
    let poll_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < poll_deadline {
        let listed = client.list_sessions(None).await.expect("list_sessions");
        if listed
            .sessions
            .iter()
            .any(|s| s.session_id == session_id && s.state == expected_state)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("session `{session_id}` did not reach state `{expected_state}` before timeout");
}

async fn assert_replayed_text(client: &mut DaemonClient, expected_text: &str) {
    let mut saw_text = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !saw_text {
        match tokio::time::timeout(Duration::from_millis(500), client.next_frame()).await {
            Ok(Ok(Some(DaemonFrame::Request(req)))) => {
                panic!("observer client must not receive server request: {req:?}");
            }
            Ok(Ok(Some(DaemonFrame::Notification(n))))
                if n.method == "session/update"
                    && n.params.as_ref().is_some_and(|params| {
                        params["update"]["sessionUpdate"] == "agent_message_chunk"
                            && params["update"]["content"]["text"] == expected_text
                    }) =>
            {
                saw_text = true;
            }
            _ => {}
        }
    }
    assert!(saw_text, "expected `{expected_text}` from daemon stream");
}

async fn assert_cancel_and_end_turn(
    client: &mut DaemonClient,
    expected_req_id: &Value,
    prompt_id: &Value,
) {
    let mut saw_cancel = false;
    let mut saw_prompt_done = false;
    while !(saw_cancel && saw_prompt_done) {
        let frame = tokio::time::timeout(Duration::from_secs(2), client.next_frame())
            .await
            .expect("frame")
            .expect("ok")
            .expect("some");
        match frame {
            DaemonFrame::Notification(n) if n.method == "$/cancel_request" => {
                assert_eq!(n.params.expect("params")["requestId"], *expected_req_id);
                saw_cancel = true;
            }
            DaemonFrame::Response(r) if r.id == *prompt_id => {
                assert_eq!(r.result.expect("result")["stopReason"], "end_turn");
                saw_prompt_done = true;
            }
            _ => {}
        }
    }
}

async fn wait_for_permission_request(client: &mut DaemonClient) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), client.next_frame())
            .await
            .expect("permission request timeout")
            .expect("frame ok")
            .expect("some frame");
        if let DaemonFrame::Request(req) = frame
            && req.method == "session/request_permission"
        {
            return req.id.expect("request id");
        }
    }
}

async fn wait_for_available_commands_update(client: &mut DaemonClient, session_id: &str) {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), client.next_frame())
            .await
            .expect("available_commands_update timeout")
            .expect("frame ok")
            .expect("some frame");
        if let DaemonFrame::Notification(n) = frame
            && n.method == "session/update"
            && let Some(params) = n.params
            && params["sessionId"] == session_id
            && params["update"]["sessionUpdate"] == "available_commands_update"
        {
            return;
        }
    }
}

#[tokio::test]
async fn session_close_if_last_client_roundtrip_detaches_rejects_observer_and_closes_last() {
    let dir = TempDir::new().expect("tempdir");
    let (socket_path, shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        |_req, cwd| {
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let agent = AgentTestBuilder::new(cwd).wire(wire).build();
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("c1 init");
    let created = c1
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();

    let mut c2 = connect_ready(&socket_path).await;
    _ = c2.initialize(None).await.expect("c2 init");
    _ = c2
        .attach(&session_id, DaemonAttachMode::Interactive, None)
        .await
        .expect("c2 attach interactive");

    let mut obs = connect_ready(&socket_path).await;
    _ = obs.initialize(None).await.expect("obs init");
    _ = obs
        .attach(&session_id, DaemonAttachMode::Observer, None)
        .await
        .expect("obs attach");

    // Observer cannot close even with `if_last_client = true`.
    assert!(obs.session_close(&session_id, true).await.is_err());

    // Client 1 closes with `if_last_client = true`: detaches while c2 and obs remain attached.
    let res1 = c1
        .session_close(&session_id, true)
        .await
        .expect("c1 session_close");
    assert_eq!(
        res1,
        SessionCloseResult {
            closed: false,
            detached: true,
            remaining_clients: 2,
        }
    );
    assert_eq!(c2.status().await.expect("status").live_sessions, 1);

    // Observer detaches; c2 is now the sole remaining client and closes the session.
    obs.detach(&session_id).await.expect("obs detach");
    let res2 = c2
        .session_close(&session_id, true)
        .await
        .expect("c2 session_close");
    assert_eq!(
        res2,
        SessionCloseResult {
            closed: true,
            detached: false,
            remaining_clients: 0,
        }
    );
    assert_eq!(c2.status().await.expect("status").live_sessions, 0);

    shutdown.cancel();
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn session_inject_context_roundtrip_persists_replays_and_rejects_observer() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
    ));
    let (socket_path, shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        Some(Arc::clone(&store)),
        DetachedPermissionPolicy::Deny,
        false,
        None,
        |_req, cwd| {
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let agent = AgentTestBuilder::new(cwd).wire(wire).build();
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("c1 init");
    let created = c1
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();

    let injected = indoc! {"
        $ pwd
        (exit 0)
        /work"
    };
    let res = c1
        .session_inject_context(&session_id, injected)
        .await
        .expect("session_inject_context");
    assert_eq!(res, SessionInjectContextResult { message_count: 1 });

    let persisted = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&session_id)
        .expect("load persisted");
    assert_eq!(persisted, vec![ox_core::message::Message::user(injected)]);

    let mut c2 = connect_ready(&socket_path).await;
    _ = c2.initialize(None).await.expect("c2 init");
    let attached = c2
        .attach(&session_id, DaemonAttachMode::Interactive, None)
        .await
        .expect("c2 attach");
    assert_eq!(attached.replayed_from, "snapshot");
    let mut saw_injected = false;
    while let Ok(Ok(Some(frame))) =
        tokio::time::timeout(Duration::from_secs(2), c2.next_frame()).await
    {
        if let DaemonFrame::Notification(n) = frame
            && n.method == "session/update"
            && let Some(params) = n.params
            && params["update"]["sessionUpdate"] == "user_message_chunk"
            && params["update"]["content"]["text"] == injected
        {
            saw_injected = true;
            break;
        }
    }
    assert!(saw_injected, "expected replayed injected user message");

    let mut obs = connect_ready(&socket_path).await;
    _ = obs.initialize(None).await.expect("obs init");
    _ = obs
        .attach(&session_id, DaemonAttachMode::Observer, None)
        .await
        .expect("obs attach");
    assert!(
        obs.session_inject_context(&session_id, "blocked")
            .await
            .is_err()
    );

    shutdown.cancel();
    server_task.await.expect("join").expect("server ok");
}

#[tokio::test]
async fn daemon_session_invoke_plugin_command_roundtrip() -> Result<()> {
    let dir = TempDir::new()?;
    let (plugin, captured_render) = spawn_stats_view_plugin().await;

    let plugin_for_factory = Arc::clone(&plugin);
    let (socket_path, shutdown, _, _, server_join) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            let mut agent = AgentTestBuilder::new(req.cwd.unwrap_or(workdir))
                .wire(Arc::new(ScriptedWire::from_turns([])))
                .build();
            agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
                Arc::clone(&plugin_for_factory),
            ]))));
            Ok(AcpSession::new(agent))
        },
    );

    let mut client =
        ox_daemon::wait_for_daemon_connect(&socket_path, Duration::from_secs(5)).await?;
    _ = client.initialize(None).await?;
    let created = client.call("session/new", json!({})).await?;
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();
    wait_for_available_commands_update(&mut client, &session_id).await;

    let render_ctx = json!({ "width": 110, "height": 32 });
    let result = client
        .session_invoke_plugin_command(SessionInvokePluginCommandParams {
            session_id: session_id.clone(),
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
            args: "7d".to_owned(),
            render: Some(render_ctx.clone()),
        })
        .await?;
    assert_eq!(result.mode, PluginCommandOutputMode::Markdown);
    assert_eq!(result.content, "# Usage");
    assert_eq!(result.view.as_ref().expect("view")["title"], "Usage Stats");
    assert!(!result.manifest_refreshed);
    assert_eq!(*captured_render.lock().expect("lock"), Some(render_ctx));

    let missing_err = client
        .session_invoke_plugin_command(SessionInvokePluginCommandParams {
            session_id: session_id.clone(),
            plugin: "missing-plugin".to_owned(),
            command: "stats".to_owned(),
            args: String::new(),
            render: None,
        })
        .await
        .expect_err("missing plugin should error");
    assert!(
        missing_err
            .to_string()
            .contains("plugin `missing-plugin` is not available"),
        "unexpected error: {missing_err}"
    );

    client.close_connection().await?;
    shutdown.cancel();
    server_join.await??;
    _ = plugin.shutdown().await;
    Ok(())
}

async fn spawn_stats_view_plugin() -> (
    Arc<ox_core::plugin::PluginClient>,
    Arc<Mutex<Option<Value>>>,
) {
    let captured_render = Arc::new(Mutex::new(None::<Value>));
    let captured_plugin = Arc::clone(&captured_render);

    let mut manifest = PluginManifest::new("ox-plugin-stats", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "stats".to_owned(),
        description: "Show usage stats".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let manifest_init = manifest.clone();
    let plugin = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            None,
            Arc::new(NoopHostCallback),
            move |mut peer| {
                let manifest_init = manifest_init.clone();
                let captured_plugin = Arc::clone(&captured_plugin);
                async move {
                    while let Some(msg) = peer.read_message().await {
                        let Some(method) = msg.get("method").and_then(Value::as_str) else {
                            continue;
                        };
                        let id = msg.get("id").cloned().unwrap_or(Value::Null);
                        match method {
                            "initialize" => {
                                peer.respond_ok(
                                    &id,
                                    serde_json::to_value(&manifest_init).expect("manifest"),
                                )
                                .await;
                            }
                            "command/invoke" => {
                                let render = msg["params"]["context"].get("render").cloned();
                                *captured_plugin.lock().expect("lock") = render;
                                peer.respond_ok(
                                    &id,
                                    json!({
                                        "mode": "markdown",
                                        "content": "# Usage",
                                        "view": {
                                            "title": "Usage Stats",
                                            "tabs": [{
                                                "id": "overview",
                                                "label": "Overview",
                                                "lines": ["total: 42"]
                                            }]
                                        }
                                    }),
                                )
                                .await;
                            }
                            "command/list" => {
                                peer.respond_ok(
                                    &id,
                                    serde_json::to_value(&manifest_init.commands)
                                        .expect("commands"),
                                )
                                .await;
                            }
                            "shutdown" => {
                                peer.respond_ok(&id, json!({})).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            },
        )
        .await
        .expect("spawn scripted plugin"),
    );
    (plugin, captured_render)
}
