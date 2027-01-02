#![cfg(feature = "server")]

//! Hermetic integration tests for `ox-daemon`.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use ox_acp::{
    AcpSession, AcpSessionRequest, DetachedPermissionPolicy, SessionFactory, SessionHost,
    SessionHostConfig,
};
use ox_core::agent::{AgentConfig, SessionMode};
use ox_core::catalog::ModelPricing;
use ox_core::client::{ResponseEvent, StopReason, Usage};
use ox_core::config::CompactionConfig;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use ox_core::plugin::{
    PluginCommand, PluginCommandOutputMode, PluginLifecycleEvent, PluginManager, PluginManifest,
};
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, RecordingSubscriber, ScriptedPlugin, ScriptedReply, ScriptedWire, StubTool,
    TEST_MODEL, events_turn, text_turn, tool_call_turn,
};
use ox_core::tools::{Tool, ToolOutput, ToolRegistry};
use ox_daemon::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD,
    DAEMON_SHUTDOWN_METHOD, DaemonAttachMode, DaemonClient, DaemonFrame, DaemonServer,
    DaemonServerConfig, SESSION_BTW_METHOD, SESSION_COMPACT_METHOD, SESSION_DETACH_TASK_METHOD,
    SESSION_INJECT_CONTEXT_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD,
    SessionBtwParams, SessionBtwResult, SessionCloseResult, SessionCompactParams,
    SessionCompactResult, SessionDetachTaskParams, SessionDetachTaskResult, SessionForkParams,
    SessionInjectContextParams, SessionInjectContextResult, SessionInvokePluginCommandParams,
    SessionInvokePluginCommandResult, SessionRewindParams, SessionRewindResult,
};
use ox_sys::socket::bind_private_unix_listener;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn gated_tool(name: &'static str, started: Arc<Notify>, release: Arc<Notify>) -> Arc<StubTool> {
    Arc::new(StubTool::new(name).read_only().on_execute(move |_| {
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        async move {
            started.notify_one();
            release.notified().await;
            Ok(ToolOutput::ok("gated-ok"))
        }
    }))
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
    let join = tokio::spawn(async move { server.bind()?.run_with_cleanup(|| async {}).await });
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
            tools.register(gated_tool(
                "wait_tool",
                Arc::clone(&started_clone),
                Arc::clone(&release_clone),
            ));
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
    let danger_tool = Arc::new(StubTool::new("danger_tool").with_output("ran"));
    let danger_for_factory = Arc::clone(&danger_tool);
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
            tools.register(Arc::clone(&danger_for_factory) as Arc<dyn Tool>);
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
        danger_tool.call_count(),
        1,
        "detached timeout must deny call_2 without executing danger_tool"
    );
    c_obs.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("exit")
        .expect("join")
        .expect("ok");
}

#[tokio::test]
async fn readonly_tools_pass_through_without_permission_prompts_in_auto_and_manual_modes() {
    for mode in [SessionMode::Auto, SessionMode::Manual] {
        let read_tool = Arc::new(StubTool::new("read").read_only().with_output("file-body"));
        let wire = Arc::new(ScriptedWire::from_turns([
            tool_call_turn("call_read", "read", json!({ "path": "note.txt" })),
            text_turn("all-done"),
        ]));

        let prompted = run_daemon_readonly_case(
            mode,
            vec![Arc::clone(&read_tool)],
            wire,
            Vec::new(),
            "reject_once",
        )
        .await;

        assert!(
            prompted.is_empty(),
            "unspecified read-only tools must not prompt in daemon mode {mode:?}, got {prompted:?}"
        );
        assert_eq!(
            read_tool.call_count(),
            1,
            "read tool must execute in mode {mode:?}"
        );
    }
}

#[tokio::test]
async fn explicit_permission_hook_on_readonly_tool_still_prompts_and_denies() {
    let read_tool = Arc::new(StubTool::new("read").read_only().with_output("secret"));
    let load_skill_tool = Arc::new(
        StubTool::new("load_skill")
            .read_only()
            .with_output("blocked"),
    );
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_read", "read", json!({ "path": ".env" })),
        tool_call_turn("call_skill", "load_skill", json!({ "name": "blocked" })),
        text_turn("checked"),
    ]));
    let hooks = vec![
        permission_decision_hook("read", "ask", "confirm sensitive read"),
        permission_decision_hook("load_skill", "deny", "skill blocked by policy"),
    ];

    let prompted = run_daemon_readonly_case(
        SessionMode::Auto,
        vec![Arc::clone(&read_tool), Arc::clone(&load_skill_tool)],
        wire,
        hooks,
        "allow_once",
    )
    .await;

    assert_eq!(
        prompted,
        vec!["call_read"],
        "explicit ask hook on read-only tool must prompt while deny hook must block without prompting"
    );
    assert_eq!(
        read_tool.call_count(),
        1,
        "approved read tool must execute once"
    );
    assert_eq!(
        load_skill_tool.call_count(),
        0,
        "denied load_skill tool must not execute"
    );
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
                Arc::new(
                    StubTool::new("read")
                        .read_only()
                        .with_output("from-workspace-fallback"),
                ),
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
async fn run_with_cleanup_invokes_cleanup_on_socket_bind_failure() {
    let (subscriber, events) = RecordingSubscriber::new();
    let _subscriber = tracing::subscriber::set_default(subscriber);

    let dir = TempDir::new().expect("tempdir");
    let socket_path = dir.path().join("already-bound.sock");
    let (_listener, _guard) = bind_private_unix_listener(&socket_path).expect("bind existing");

    let host_cfg = SessionHostConfig::daemon(1024 * 1024);
    let factory = Arc::new(TestSessionFactory {
        workdir: dir.path().to_path_buf(),
        builder: Arc::new(|_req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([]));
            Ok(AcpSession::new(
                AgentTestBuilder::new(&workdir).wire(wire).build(),
            ))
        }),
    });
    let host = SessionHost::new(host_cfg, factory);
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path: socket_path.clone(),
            config_path: None,
            auto_started: false,
            idle_timeout: None,
            shutdown: CancellationToken::new(),
        },
        host,
    );

    let err = server
        .bind()
        .err()
        .expect("binding an already-held daemon socket must fail");

    assert!(
        err.to_string()
            .contains("failed to bind daemon Unix socket"),
        "unexpected bind error: {err:#}"
    );
    let recorded = events.lock().expect("lock events");
    assert!(
        recorded
            .iter()
            .any(|msg| msg.contains("ox daemon failed to bind socket")),
        "expected bind-failure tracing event, got: {recorded:?}"
    );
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
            tools.register(gated_tool(
                "wait_tool",
                Arc::clone(&started_clone),
                Arc::clone(&release_clone),
            ));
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
    let join = tokio::spawn(async move { server.bind()?.run_with_cleanup(|| async {}).await });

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
            tools.register(gated_tool(
                "wait_tool",
                Arc::clone(&started_clone),
                Arc::clone(&release_clone),
            ));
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
async fn run_with_cleanup_unlinks_socket_before_cleanup_and_holds_lock_until_after() {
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
            .bind()?
            .run_with_cleanup(move || async move {
                assert!(
                    !cleanup_sock.exists(),
                    "socket path should be unlinked before on_shutdown runs"
                );
                assert!(
                    DaemonClient::connect(&cleanup_sock).await.is_err(),
                    "new client connects must fail once socket is unlinked before on_shutdown"
                );
                let rebind_err = bind_private_unix_listener(&cleanup_sock)
                    .expect_err("companion lock must remain held while on_shutdown runs");
                assert_eq!(rebind_err.kind(), ErrorKind::AddrInUse);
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
        !socket_path.exists(),
        "socket path should remain unlinked while on_shutdown is blocked"
    );
    assert!(
        DaemonClient::connect(&socket_path).await.is_err(),
        "connect must fail while on_shutdown is running"
    );
    let rebind_err = bind_private_unix_listener(&socket_path)
        .expect_err("rebind must fail while on_shutdown holds the companion lock");
    assert_eq!(rebind_err.kind(), ErrorKind::AddrInUse);

    release_cleanup.notify_one();
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should finish after on_shutdown")
        .expect("join server")
        .expect("server ok");
    assert!(
        !socket_path.exists(),
        "socket path must remain unlinked after run_with_cleanup returns"
    );
    let (rebound_listener, rebound_guard) = bind_private_unix_listener(&socket_path)
        .expect("rebind must succeed after run_with_cleanup releases the companion lock");
    drop(rebound_listener);
    drop(rebound_guard);
}

#[tokio::test]
async fn shutdown_unlinks_socket_before_session_drain_finishes() {
    let dir = TempDir::new().expect("tempdir");
    let shutdown_entered = Arc::new(Notify::new());
    let shutdown_release = Arc::new(Notify::new());
    let entered_clone = Arc::clone(&shutdown_entered);
    let release_clone = Arc::clone(&shutdown_release);

    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, default_dir| {
            let cwd = req.cwd.unwrap_or(default_dir);
            let agent = AgentTestBuilder::new(cwd).build();
            let entered = Arc::clone(&entered_clone);
            let release = Arc::clone(&release_clone);
            Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
                entered.notify_one();
                release.notified().await;
            }))
        },
    );

    let mut client = connect_ready(&socket_path).await;
    _ = client.initialize(None).await.expect("init");
    _ = client
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");

    client
        .shutdown(false)
        .await
        .expect("request graceful shutdown");
    drop(client);

    tokio::time::timeout(Duration::from_secs(2), shutdown_entered.notified())
        .await
        .expect("session on_shutdown hook entered during shutdown_all_with_force");

    // While `shutdown_all_with_force` is still running, the socket must already be unlinked and
    // reject new connections while keeping the companion lock held.
    assert!(
        !socket_path.exists(),
        "socket must be unlinked before shutdown_all_with_force finishes"
    );
    assert!(
        DaemonClient::connect(&socket_path).await.is_err(),
        "new client connects must fail while sessions are shutting down"
    );
    let rebind_err = bind_private_unix_listener(&socket_path)
        .expect_err("companion lock must remain held while sessions shut down");
    assert_eq!(rebind_err.kind(), ErrorKind::AddrInUse);

    shutdown_release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should finish after session shutdown completes")
        .expect("join server")
        .expect("server ok");
}

#[tokio::test]
async fn daemon_client_session_extension_helpers_roundtrip() -> Result<()> {
    let dir = TempDir::new()?;
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory()?));
    let plugin = spawn_stats_scripted_plugin().await?;
    let plugin_for_factory = Arc::clone(&plugin);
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
            let mut agent = AgentTestBuilder::new(req.cwd.unwrap_or(workdir))
                .wire(Arc::clone(&wire))
                .config(cfg)
                .tools(tools)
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

    let meta = client.session_context_metadata(&session_id).await?;
    assert_eq!(meta.tool_count, 2);
    assert_eq!(meta.auto_compact_threshold_pct, Some(75));

    for prompt in ["hello 1", "hello 2"] {
        _ = client
            .call(
                "session/prompt",
                json!({ "sessionId": session_id, "prompt": prompt }),
            )
            .await?;
    }

    assert_btw_and_rewind_helpers(&mut client, &session_id).await?;
    assert_inject_invoke_and_close_helpers(&mut client, &socket_path, &session_id).await?;

    client.close_connection().await?;
    shutdown.cancel();
    server_join.await??;
    _ = plugin.shutdown().await;
    Ok(())
}

async fn spawn_stats_scripted_plugin() -> Result<Arc<ox_core::plugin::PluginClient>> {
    let mut manifest = PluginManifest::new("ox-plugin-stats", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "stats".to_owned(),
        description: "Show usage stats".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    Ok(Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/invoke", |params| {
                ScriptedReply::Result(json!({
                    "mode": "markdown",
                    "content": "# Usage",
                    "view": { "title": "Usage Stats", "render": params["context"]["render"] }
                }))
            })
            .connect()
            .await?,
    ))
}

async fn assert_btw_and_rewind_helpers(client: &mut DaemonClient, session_id: &str) -> Result<()> {
    let btw: SessionBtwResult = client
        .call_typed(
            SESSION_BTW_METHOD,
            serde_json::to_value(SessionBtwParams {
                session_id: session_id.to_owned(),
                prompt: "side check".to_owned(),
                btw_id: "btw-daemon-1".to_owned(),
            })?,
        )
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
            break;
        }
    }
    assert!(saw_btw_tag);

    let rewound: SessionRewindResult = client
        .call_typed(
            SESSION_REWIND_METHOD,
            serde_json::to_value(SessionRewindParams::new(session_id, 1))?,
        )
        .await?;
    assert_eq!(rewound.turn_index, 1);
    assert_eq!(rewound.message_count, 2);

    let compact: SessionCompactResult = client
        .call_typed(
            SESSION_COMPACT_METHOD,
            serde_json::to_value(SessionCompactParams {
                session_id: session_id.to_owned(),
                focus: None,
            })?,
        )
        .await?;
    assert!(!compact.compacted);
    assert_eq!(compact.reason.as_deref(), Some("nothing_to_compact"));

    let detach_params = serde_json::to_value(SessionDetachTaskParams {
        session_id: session_id.to_owned(),
    })?;
    let detach: SessionDetachTaskResult = client
        .call_typed(SESSION_DETACH_TASK_METHOD, detach_params.clone())
        .await?;
    assert!(!detach.detached);
    client
        .send_notification(SESSION_DETACH_TASK_METHOD, detach_params)
        .await?;

    let forked = client
        .session_fork(SessionForkParams::new(session_id).with_read_only(true))
        .await?;
    let forked_meta = client.session_context_metadata(&forked.session_id).await?;
    assert_eq!(forked_meta.tool_count, 1);
    assert!(client.session_context_metadata("missing").await.is_err());
    Ok(())
}

async fn assert_inject_invoke_and_close_helpers(
    client: &mut DaemonClient,
    socket_path: &std::path::Path,
    session_id: &str,
) -> Result<()> {
    let inject: SessionInjectContextResult = client
        .call_typed(
            SESSION_INJECT_CONTEXT_METHOD,
            serde_json::to_value(SessionInjectContextParams {
                session_id: session_id.to_owned(),
                content: "$ pwd\n/work".to_owned(),
            })?,
        )
        .await?;
    assert_eq!(inject, SessionInjectContextResult { message_count: 3 });

    let render_ctx = json!({ "width": 110, "height": 32 });
    let cmd: SessionInvokePluginCommandResult = client
        .call_typed(
            SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            serde_json::to_value(SessionInvokePluginCommandParams {
                session_id: session_id.to_owned(),
                plugin: "ox-plugin-stats".to_owned(),
                command: "stats".to_owned(),
                args: "7d".to_owned(),
                render: Some(render_ctx.clone()),
            })?,
        )
        .await?;
    assert_eq!(cmd.mode, PluginCommandOutputMode::Markdown);
    assert_eq!(cmd.content, "# Usage");
    assert_eq!(cmd.view.as_ref().expect("view")["render"], render_ctx);
    assert!(!cmd.manifest_refreshed);
    let missing_err = client
        .call_typed::<SessionInvokePluginCommandResult>(
            SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            serde_json::to_value(SessionInvokePluginCommandParams {
                session_id: session_id.to_owned(),
                plugin: "missing-plugin".to_owned(),
                command: "stats".to_owned(),
                args: String::new(),
                render: None,
            })?,
        )
        .await
        .expect_err("missing plugin should error");
    assert!(
        missing_err
            .to_string()
            .contains("plugin `missing-plugin` is not available"),
        "unexpected error: {missing_err}"
    );

    assert_observer_session_extension_access(socket_path, session_id).await?;

    let close = client.session_close(session_id, true).await?;
    assert_eq!(
        close,
        SessionCloseResult {
            closed: true,
            detached: false,
            remaining_clients: 0,
        }
    );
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

    let mutation_cases = [
        (
            SESSION_REWIND_METHOD,
            serde_json::to_value(SessionRewindParams::new(session_id, 0))?,
        ),
        (
            SESSION_COMPACT_METHOD,
            serde_json::to_value(SessionCompactParams {
                session_id: session_id.to_owned(),
                focus: None,
            })?,
        ),
        (
            SESSION_BTW_METHOD,
            serde_json::to_value(SessionBtwParams {
                session_id: session_id.to_owned(),
                prompt: "blocked".to_owned(),
                btw_id: "btw-obs".to_owned(),
            })?,
        ),
        (
            SESSION_DETACH_TASK_METHOD,
            serde_json::to_value(SessionDetachTaskParams {
                session_id: session_id.to_owned(),
            })?,
        ),
        (
            SESSION_INJECT_CONTEXT_METHOD,
            serde_json::to_value(SessionInjectContextParams {
                session_id: session_id.to_owned(),
                content: "blocked".to_owned(),
            })?,
        ),
    ];
    for (method, params) in mutation_cases {
        let err = observer
            .call(method, params)
            .await
            .expect_err("observer mutation must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("(-32600)") && msg.contains("observer clients cannot mutate"),
            "expected -32600 observer rejection for {method}, got: {msg}"
        );
    }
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

async fn run_daemon_readonly_case(
    mode: SessionMode,
    tools: Vec<Arc<StubTool>>,
    wire: Arc<ScriptedWire>,
    hooks: Vec<HookConfig>,
    option_id: &str,
) -> Vec<String> {
    let dir = TempDir::new().expect("tempdir");
    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            let mut registry = ToolRegistry::new();
            for tool in &tools {
                registry.register(Arc::clone(tool) as Arc<dyn Tool>);
            }
            let mut agent = AgentTestBuilder::new(&workdir)
                .wire(Arc::clone(&wire) as Arc<dyn ox_core::client::Wire>)
                .tools(registry)
                .session_mode(mode)
                .build()
                .with_permission_handler(req.permission_handler);
            if !hooks.is_empty() {
                agent = agent.with_hooks(HookRunner::new(hooks.clone()));
            }
            Ok(AcpSession::new(agent))
        },
    );

    let mut client = connect_ready(&socket_path).await;
    _ = client.initialize(None).await.expect("init");
    let created = client
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sessionId").to_owned();

    let prompted =
        run_prompt_collecting_permissions(&mut client, &session_id, "run tools", option_id).await;

    client.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("exit")
        .expect("join")
        .expect("ok");

    prompted
}

fn permission_decision_hook(tool_matcher: &str, decision: &str, reason: &str) -> HookConfig {
    let payload = json!({
        "hookSpecificOutput": {
            "permissionDecision": decision,
            "permissionDecisionReason": reason,
        }
    });
    HookConfig {
        event: HookEvent::PermissionRequest,
        matchers: vec![tool_matcher.to_owned()],
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("printf '%s' '{payload}'"),
        ],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }
}

async fn run_prompt_collecting_permissions(
    client: &mut DaemonClient,
    session_id: &str,
    text: &str,
    option_id: &str,
) -> Vec<String> {
    let prompt_id = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": text }]
            }),
        )
        .await
        .expect("send prompt");

    let mut prompted_tools = Vec::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), client.next_frame())
            .await
            .expect("frame timeout")
            .expect("frame ok")
            .expect("some frame");
        match frame {
            DaemonFrame::Request(req) if req.method == "session/request_permission" => {
                let tool_call_id = req
                    .params
                    .as_ref()
                    .and_then(|p| p["toolCall"]["toolCallId"].as_str())
                    .unwrap_or_default()
                    .to_owned();
                prompted_tools.push(tool_call_id);
                client
                    .send_response(
                        req.id.expect("request id"),
                        json!({
                            "outcome": { "outcome": "selected", "optionId": option_id }
                        }),
                    )
                    .await
                    .expect("send permission response");
            }
            DaemonFrame::Response(resp) if resp.id == prompt_id => {
                assert_eq!(
                    resp.result.expect("prompt result")["stopReason"],
                    "end_turn"
                );
                return prompted_tools;
            }
            _ => {}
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
async fn snapshot_attach_replays_usage_and_commands_without_broadcasting_duplicates() {
    let dir = TempDir::new().expect("tempdir");
    let (socket_path, compactor, server_task) = spawn_priced_compacting_daemon(&dir).await;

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
    wait_for_available_commands_update(&mut c1, &session_id).await;

    let (mut c_empty, empty_updates) = attach_snapshot_updates(&socket_path, &session_id).await;
    assert!(
        !empty_updates
            .iter()
            .any(|u| u["sessionUpdate"] == "usage_update"),
        "empty session attach must not emit usage_update: {empty_updates:?}"
    );
    let empty_cmds = empty_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "available_commands_update")
        .expect("available_commands_update on empty attach");
    assert!(
        empty_cmds["availableCommands"]
            .as_array()
            .is_some_and(|cmds| cmds.iter().any(|cmd| cmd["name"] == "compact"))
    );
    assert_no_pending_updates(&mut c1).await;
    c_empty.close_connection().await.expect("close c_empty");

    run_prompt_through_turn_complete(&mut c1, &session_id, "hello").await;
    run_prompt_through_turn_complete(&mut c1, &session_id, "follow-up").await;

    let (mut c_priced, priced_updates) = attach_snapshot_updates(&socket_path, &session_id).await;
    assert_snapshot_usage(&priced_updates, 1_500, 0.03);
    assert!(
        priced_updates
            .iter()
            .any(|u| u["sessionUpdate"] == "available_commands_update")
    );
    assert_no_pending_updates(&mut c1).await;
    c_priced.close_connection().await.expect("close c_priced");

    let compacted: SessionCompactResult = c1
        .call_typed(
            SESSION_COMPACT_METHOD,
            serde_json::to_value(SessionCompactParams {
                session_id: session_id.clone(),
                focus: None,
            })
            .expect("serialize compact params"),
        )
        .await
        .expect("session/compact");
    assert!(compacted.compacted, "expected compaction to succeed");

    let (mut c_compacted, compacted_updates) =
        attach_snapshot_updates(&socket_path, &session_id).await;
    assert_snapshot_usage(&compacted_updates, 0, 0.03);
    assert!(
        compacted_updates
            .iter()
            .any(|u| u["sessionUpdate"] == "available_commands_update")
    );

    c_compacted.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server exits")
        .expect("join")
        .expect("server ok");
    _ = compactor.shutdown().await;
}

#[tokio::test]
async fn daemon_status_attached_clients_excludes_unattached_status_probes() {
    let dir = TempDir::new().expect("tempdir");
    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            let agent = AgentTestBuilder::new(&workdir)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("init c1");
    let cwd = dir.path().display().to_string();
    let created_1 = c1
        .call("session/new", json!({ "cwd": cwd }))
        .await
        .expect("session/new 1");
    let sid_1 = created_1["sessionId"]
        .as_str()
        .expect("sessionId 1")
        .to_owned();

    let mut probe = connect_ready(&socket_path).await;
    let status_one = probe.status().await.expect("status while c1 attached to 1");
    let expected_exe = ox_sys::fs::current_exe_canonical()
        .and_then(|path| path.into_os_string().into_string().ok());
    assert_eq!(status_one.exe_path, expected_exe);
    assert_eq!(status_one.live_sessions, 1);
    assert_eq!(status_one.attached_clients, 1);

    let created_2 = c1
        .call("session/new", json!({ "cwd": cwd }))
        .await
        .expect("session/new 2");
    let sid_2 = created_2["sessionId"]
        .as_str()
        .expect("sessionId 2")
        .to_owned();
    let status_two = probe.status().await.expect("status while c1 attached to 2");
    assert_eq!(status_two.live_sessions, 2);
    assert_eq!(status_two.attached_clients, 1);

    c1.detach(&sid_1).await.expect("detach sid_1");
    c1.detach(&sid_2).await.expect("detach sid_2");
    let status_detached = probe.status().await.expect("status after c1 detaches both");
    assert_eq!(status_detached.live_sessions, 2);
    assert_eq!(status_detached.attached_clients, 0);

    _ = c1
        .attach(&sid_1, DaemonAttachMode::Interactive, None)
        .await
        .expect("reattach sid_1");
    assert_eq!(
        probe
            .status()
            .await
            .expect("status after reattach")
            .attached_clients,
        1
    );
    c1.close_connection().await.expect("close c1");
    drop(c1);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let status_after = probe.status().await.expect("status after c1 disconnect");
        assert_eq!(status_after.live_sessions, 2);
        let attached_clients = status_after.attached_clients;
        if attached_clients == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected attached_clients to drop to 0 after c1 disconnected, got {attached_clients}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    probe.shutdown(false).await.expect("shutdown");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server exits")
        .expect("join")
        .expect("server ok");
}

#[tokio::test]
async fn daemon_shutdown_only_if_idle_refuses_when_live_session_exists_and_succeeds_when_idle() {
    let dir = TempDir::new().expect("tempdir");
    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            let agent = AgentTestBuilder::new(&workdir)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        },
    );

    let mut c1 = connect_ready(&socket_path).await;
    _ = c1.initialize(None).await.expect("init c1");
    let cwd = dir.path().display().to_string();
    let created = c1
        .call("session/new", json!({ "cwd": cwd }))
        .await
        .expect("session/new");
    let sid = created["sessionId"].as_str().expect("sessionId").to_owned();

    let mut probe = connect_ready(&socket_path).await;
    let refused = probe.shutdown_if_idle().await.expect("shutdown_if_idle");
    assert!(
        !refused.ok,
        "shutdown_if_idle must refuse with live session"
    );
    assert_eq!(refused.live_sessions, 1);
    assert_eq!(
        probe
            .status()
            .await
            .expect("daemon stays alive")
            .live_sessions,
        1
    );

    _ = c1.session_close(&sid, false).await.expect("close session");
    let accepted = probe.shutdown_if_idle().await.expect("shutdown_if_idle");
    assert!(accepted.ok, "shutdown_if_idle must accept once idle");
    assert_eq!(accepted.live_sessions, 0);

    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server exits")
        .expect("join")
        .expect("server ok");
}

#[tokio::test]
async fn daemon_server_bind_fails_fast_when_socket_lock_is_already_held() -> Result<()> {
    let dir = TempDir::new()?;
    let sock = dir.path().join("daemon.sock");
    let make_server = |auto_started| {
        let factory = Arc::new(TestSessionFactory {
            workdir: dir.path().to_path_buf(),
            builder: Arc::new(|_req, cwd| Ok(AcpSession::new(AgentTestBuilder::new(cwd).build()))),
        });
        let host = SessionHost::new(SessionHostConfig::daemon(1024 * 1024), factory);
        DaemonServer::new(
            DaemonServerConfig {
                socket_path: sock.clone(),
                config_path: None,
                auto_started,
                idle_timeout: None,
                shutdown: CancellationToken::new(),
            },
            host,
        )
    };

    let bound1 = make_server(false).bind()?;

    let Err(err) = make_server(true).bind() else {
        panic!("second daemon bind must fail while first holds .sock.lock");
    };
    let io_err = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .expect("underlying io::Error");
    assert_eq!(io_err.kind(), std::io::ErrorKind::AddrInUse);

    bound1
        .shutdown_with_cleanup(|| async {
            assert!(
                !sock.exists(),
                "socket path must be unlinked before on_shutdown runs"
            );
            let Err(cleanup_err) = make_server(true).bind() else {
                panic!(".sock.lock must remain held while on_shutdown is running");
            };
            let cleanup_io = cleanup_err
                .chain()
                .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                .expect("underlying io::Error during cleanup");
            assert_eq!(cleanup_io.kind(), std::io::ErrorKind::AddrInUse);
        })
        .await;

    let rebound = make_server(false).bind()?;
    rebound.shutdown_with_cleanup(|| async {}).await;
    Ok(())
}

async fn spawn_priced_compacting_daemon(
    dir: &TempDir,
) -> (
    PathBuf,
    Arc<ox_core::plugin::PluginClient>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let manifest: PluginManifest = serde_json::from_value(json!({
        "name": "compactor",
        "version": "0.1.0",
        "protocol_version": 1,
        "compaction": true,
    }))
    .expect("compactor manifest");
    let compactor = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("compaction/compact", |_| {
                ScriptedReply::Result(json!({ "summary": "compacted summary" }))
            })
            .connect()
            .await
            .expect("connect compactor plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![Arc::clone(&compactor)]));
    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        dir,
        Some(store),
        DetachedPermissionPolicy::Deny,
        false,
        None,
        move |req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([
                events_turn([
                    ResponseEvent::Usage(Usage {
                        input_tokens: 500,
                        output_tokens: 250,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    }),
                    ResponseEvent::TextDelta("first reply".to_owned()),
                    ResponseEvent::Done(StopReason::EndTurn),
                ]),
                events_turn([
                    ResponseEvent::Usage(Usage {
                        input_tokens: 1_000,
                        output_tokens: 500,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    }),
                    ResponseEvent::TextDelta("second reply".to_owned()),
                    ResponseEvent::Done(StopReason::EndTurn),
                ]),
            ]));
            let mut cfg = AgentConfig::new(TEST_MODEL);
            cfg.context_window = Some(128_000);
            cfg.pricing = Some(ModelPricing {
                input: 10.0,
                output: 20.0,
                cache_read: 0.0,
                cache_write: 0.0,
            });
            cfg.compaction = CompactionConfig {
                enabled: true,
                keep_recent_tokens: 0,
                ..CompactionConfig::default()
            };
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .config(cfg)
                .build()
                .with_plugins(Arc::clone(&plugins))
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        },
    );
    (socket_path, compactor, server_task)
}

async fn attach_snapshot_updates(
    socket_path: &std::path::Path,
    session_id: &str,
) -> (DaemonClient, Vec<Value>) {
    let mut client = connect_ready(socket_path).await;
    _ = client.initialize(None).await.expect("init observer");
    let snap = client
        .attach(session_id, DaemonAttachMode::Observer, None)
        .await
        .expect("snapshot attach");
    assert_eq!(snap.replayed_from, "snapshot");
    let updates = collect_snapshot_updates(&mut client, session_id).await;
    (client, updates)
}

async fn collect_snapshot_updates(client: &mut DaemonClient, session_id: &str) -> Vec<Value> {
    let mut updates = Vec::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), client.next_frame())
            .await
            .expect("snapshot replay frame timeout")
            .expect("frame ok")
            .expect("some frame");
        if let DaemonFrame::Notification(n) = frame
            && n.method == "session/update"
            && let Some(params) = n.params
            && params["sessionId"] == session_id
        {
            let update = params["update"].clone();
            let done = update["sessionUpdate"] == "available_commands_update";
            updates.push(update);
            if done {
                return updates;
            }
        }
    }
}

async fn assert_no_pending_updates(client: &mut DaemonClient) {
    // Round-trip a status RPC so any frames queued ahead of it on this client's writer are read
    // and buffered before we assert the stream is quiet.
    _ = client.status().await.expect("status fence");
    let unexpected = tokio::time::timeout(Duration::from_millis(50), client.next_frame()).await;
    assert!(
        unexpected.is_err(),
        "concurrently attached client must not receive duplicate attach updates: {unexpected:?}"
    );
}

async fn run_prompt_through_turn_complete(
    client: &mut DaemonClient,
    session_id: &str,
    prompt_text: &str,
) {
    let prompt_resp = client
        .call(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": prompt_text }]
            }),
        )
        .await
        .expect("session/prompt");
    assert_eq!(prompt_resp["stopReason"], "end_turn");
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), client.next_frame())
            .await
            .expect("turn_complete timeout")
            .expect("frame ok")
            .expect("some frame");
        if let DaemonFrame::Notification(n) = frame
            && n.method == "session/update"
            && n.params
                .as_ref()
                .is_some_and(|p| p["update"]["sessionUpdate"] == "turn_complete")
        {
            return;
        }
    }
}

fn assert_snapshot_usage(updates: &[Value], expected_used: u64, expected_cost_usd: f64) {
    let usage = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "usage_update")
        .expect("usage_update on snapshot attach");
    assert_eq!(usage["used"], json!(expected_used));
    assert_eq!(usage["size"], json!(128_000));
    assert_eq!(usage["cost"]["currency"], json!("USD"));
    assert!(
        (usage["cost"]["amount"].as_f64().expect("cost amount") - expected_cost_usd).abs() < 1e-9,
        "unexpected cost payload: {usage}"
    );
}

#[tokio::test]
async fn daemon_extra_methods_reject_unknown_sessions_and_invalid_params() {
    let dir = TempDir::new().expect("tempdir");
    let (socket_path, _shutdown, _, _, server_task) = spawn_test_daemon(
        &dir,
        None,
        DetachedPermissionPolicy::Deny,
        false,
        None,
        |req, workdir| {
            let wire = Arc::new(ScriptedWire::from_turns([]));
            Ok(AcpSession::new(
                AgentTestBuilder::new(&workdir)
                    .wire(wire)
                    .build()
                    .with_permission_handler(req.permission_handler),
            ))
        },
    );

    let mut client = connect_ready(&socket_path).await;
    _ = client.initialize(None).await.expect("initialize");

    let cases = [
        (
            "attach unknown session",
            DAEMON_ATTACH_METHOD,
            json!({ "sessionId": "does-not-exist", "mode": "interactive" }),
            "(-32602)",
            "unknown live session",
        ),
        (
            "attach invalid params",
            DAEMON_ATTACH_METHOD,
            json!({ "mode": "bogus" }),
            "(-32602)",
            "",
        ),
        (
            "detach unknown session",
            DAEMON_DETACH_METHOD,
            json!({ "sessionId": "does-not-exist" }),
            "(-32602)",
            "unknown live session",
        ),
        (
            "detach missing sessionId",
            DAEMON_DETACH_METHOD,
            json!({}),
            "(-32602)",
            "",
        ),
        (
            "list_sessions invalid cwd type",
            DAEMON_LIST_SESSIONS_METHOD,
            json!({ "cwd": 123 }),
            "(-32602)",
            "",
        ),
        (
            "shutdown invalid force type",
            DAEMON_SHUTDOWN_METHOD,
            json!({ "force": "yes" }),
            "(-32602)",
            "",
        ),
    ];

    for (label, method, params, expected_code, expected_substr) in cases {
        let err = client
            .call(method, params)
            .await
            .expect_err("expected RPC error");
        let msg = err.to_string();
        assert!(
            msg.contains(expected_code) && msg.contains(expected_substr),
            "case `{label}`: expected `{expected_code}` and `{expected_substr}`, got: {msg}"
        );
    }

    client.shutdown(false).await.expect("shutdown");
    server_task.await.expect("join").expect("server ok");
}
