use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt as _;
use indoc::indoc;
use ox_core::agent::{AgentConfig, steering_channel};
use ox_core::catalog::ModelPricing;
use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire};
use ox_core::hooks::HookRunner;
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::message::{
    BackgroundNotification, ContentBlock, Message, MessageDisplay, SubagentNotification,
    SubagentNotificationStatus,
};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginCommand, PluginConfig,
    PluginLifecycleEvent, PluginManager, PluginManifest, PluginNoticeEvent,
};
use ox_core::session::{SessionLeaseDir, SessionStore};
use ox_core::subagent::{AgentSpawner, TeamEvent, TeamHandle};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedWire, TEST_MODEL, events_turn, text_turn,
};
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::{
    ConcurrentAction, INVALID_PARAMS, INVALID_REQUEST, IncomingRequest, Response, RpcError,
    parse_params, serve_ndjson_bidirectional,
};
use ox_protocol::plugin::{
    EnqueueDelivery, HOST_METHOD_ENQUEUE_PROMPT, HookErrorPolicy, HookEvent, HookInput,
    HostEnqueuePromptParams, HostEnqueuePromptResult, PluginCommandOutputMode, PluginHookResult,
    PluginHookSubscription,
};
use ox_protocol::session::{
    SESSION_CLOSE_METHOD, SESSION_INJECT_CONTEXT_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
    SESSION_STEERING_METHOD, SessionCloseResult, SessionInjectContextResult,
    SessionInvokePluginCommandResult,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, mpsc};

use super::{
    AttachClientArgs, AttachMode, ConnectionContext, ExtraMethodHandler, ExtraMethodOutcome,
    ReplayMode, SessionFactory, SessionHost, SessionHostConfig,
};
use crate::client_rpc::PendingClientRpcRegistry;
use crate::server::protocol::AcpClientCapabilities;
use crate::session_worker::ClientSessionCapabilities;
use crate::writer::OutboundWriter;
use crate::{AcpSession, AcpSessionRequest};

fn simple_factory(workdir: PathBuf) -> Arc<dyn SessionFactory> {
    Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    }))
}

#[tokio::test]
async fn session_new_rejects_nonexistent_cwd_and_pipelined_close_resume_cleans_up() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let mut cfg = SessionHostConfig::stdio(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(cfg, simple_factory(dir.path().to_path_buf()));

    let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);

    let init = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        }),
    )
    .await;
    assert!(init.get("result").is_some());

    let missing_cwd = dir.path().join("does-not-exist");
    let bad = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": missing_cwd.display().to_string() }
        }),
    )
    .await;
    assert!(bad.get("error").is_some(), "expected error for missing cwd");

    let relative_cwd = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "session/new",
            "params": { "cwd": "." }
        }),
    )
    .await;
    assert!(
        relative_cwd["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("absolute")),
        "expected absolute-path error for relative cwd: {relative_cwd}"
    );

    let cwd_str = dir.path().display().to_string();
    store
        .lock()
        .expect("lock")
        .create_session("persisted-1", "test", TEST_MODEL, &cwd_str)
        .expect("create");
    let r1 = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/resume",
            "params": { "sessionId": "persisted-1", "cwd": cwd_str }
        }),
    )
    .await;
    assert!(r1.get("result").is_some(), "first resume failed: {r1}");

    let closed = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/close",
            "params": { "sessionId": "persisted-1" }
        }),
    )
    .await;
    assert!(closed.get("result").is_some(), "close failed: {closed}");

    let r2 = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session/resume",
            "params": { "sessionId": "persisted-1", "cwd": cwd_str }
        }),
    )
    .await;
    assert!(r2.get("result").is_some(), "second resume failed: {r2}");

    drop(writer);
    host_task.await.expect("join").expect("serve ok");
    assert_eq!(host.live_session_count(), 0);
}

#[tokio::test]
async fn observer_clients_are_rejected_on_all_mutating_session_rpcs() {
    let dir = TempDir::new().expect("tempdir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        simple_factory(dir.path().to_path_buf()),
    );

    let (mut owner_w, mut owner_r, owner_task) = spawn_test_connection(&host, None);
    let (mut obs_w, mut obs_r, obs_task) =
        spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

    let created = send_test_rpc(
        &mut owner_w,
        &mut owner_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let attached = send_test_rpc(
        &mut obs_w,
        &mut obs_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "test/attach_observer",
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    assert!(attached.get("result").is_some());

    let mutating_cases = [
        (
            2,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "hi" }] }),
        ),
        (
            3,
            "session/set_mode",
            json!({ "sessionId": session_id, "modeId": "plan" }),
        ),
        (
            4,
            "session/set_config_option",
            json!({ "sessionId": session_id, "configId": "model", "value": "other" }),
        ),
        (
            5,
            SESSION_STEERING_METHOD,
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "steer" }] }),
        ),
        (6, "session/cancel", json!({ "sessionId": session_id })),
        (7, SESSION_CLOSE_METHOD, json!({ "sessionId": session_id })),
        (
            8,
            SESSION_CLOSE_METHOD,
            json!({ "sessionId": session_id, "ifLastClient": true }),
        ),
        (
            9,
            SESSION_INJECT_CONTEXT_METHOD,
            json!({ "sessionId": session_id, "content": "blocked" }),
        ),
    ];

    for (req_id, method, params) in mutating_cases {
        let resp = send_test_rpc(
            &mut obs_w,
            &mut obs_r,
            json!({ "jsonrpc": "2.0", "id": req_id, "method": method, "params": params }),
        )
        .await;
        assert_eq!(
            resp["error"]["code"],
            json!(INVALID_REQUEST),
            "observer must be rejected on {method}: {resp}"
        );
    }

    assert_eq!(host.live_session_count(), 1);

    drop(obs_w);
    drop(owner_w);
    obs_task.await.expect("obs join").expect("obs ok");
    owner_task.await.expect("owner join").expect("owner ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn client_connection_drop_detaches_client_from_host() {
    let dir = TempDir::new().expect("tempdir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        simple_factory(dir.path().to_path_buf()),
    );

    let (mut client_w, mut client_r, conn_task) = spawn_test_connection(&host, None);
    let created = send_test_rpc(
        &mut client_w,
        &mut client_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    assert!(created.get("result").is_some());

    assert_eq!(host.connected_client_count(), 1);
    assert_eq!(host.list_live_sessions(None)[0].attached_clients, 1);

    conn_task.abort();
    _ = conn_task.await;

    assert_eq!(host.connected_client_count(), 0);
    assert_eq!(host.list_live_sessions(None)[0].attached_clients, 0);
    host.shutdown_all(false).await;
}

struct BarrierFactory {
    workdir: PathBuf,
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl SessionFactory for BarrierFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let cwd = req.cwd.unwrap_or_else(|| self.workdir.clone());
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("shared-worker")]));
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    }
}

#[tokio::test]
async fn concurrent_session_resume_and_load_single_flight_share_live_worker() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session(
            "offline-1",
            "test",
            TEST_MODEL,
            &dir.path().display().to_string(),
        )
        .expect("seed persisted session");

    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(
        cfg,
        Arc::new(BarrierFactory {
            workdir: dir.path().to_path_buf(),
            calls: Arc::clone(&calls),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }),
    );

    let (mut w1, mut r1, t1) = spawn_test_connection(&host, None);
    let (mut w2, mut r2, t2) = spawn_test_connection(&host, None);
    let cwd_str = dir.path().display().to_string();

    let c1_req = tokio::spawn({
        let cwd_str = cwd_str.clone();
        async move {
            let resp = send_test_rpc(
                &mut w1,
                &mut r1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "session/resume",
                    "params": { "sessionId": "offline-1", "cwd": cwd_str }
                }),
            )
            .await;
            (w1, r1, resp)
        }
    });
    entered.notified().await;

    let c2_req = tokio::spawn(async move {
        let resp = send_test_rpc(
            &mut w2,
            &mut r2,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/load",
                "params": { "sessionId": "offline-1", "cwd": cwd_str }
            }),
        )
        .await;
        (w2, r2, resp)
    });

    // Wait until Client 2 is genuinely queued on the per-session activation lock
    // (map entry + Client 1 + Client 2 => strong_count >= 3).
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let queued = lock_unpoisoned(&host.activation_locks)
                .get("offline-1")
                .is_some_and(|lock| Arc::strong_count(lock) >= 3);
            if queued {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("client 2 should queue behind activation lock");
    release.notify_one();

    let (w1, _r1, resp1) = c1_req.await.expect("join c1");
    let (w2, _r2, resp2) = c2_req.await.expect("join c2");
    assert!(resp1.get("result").is_some(), "c1 resume failed: {resp1}");
    assert!(resp2.get("result").is_some(), "c2 load failed: {resp2}");
    assert_eq!(
        calls.load(Ordering::Acquire),
        1,
        "single-flight activation must construct the session worker exactly once"
    );
    assert_eq!(host.live_session_count(), 1);
    assert_eq!(host.list_live_sessions(None)[0].attached_clients, 2);
    assert!(
        lock_unpoisoned(&host.activation_locks).is_empty(),
        "unused activation locks must be pruned after callers finish"
    );

    drop(w1);
    drop(w2);
    _ = t1.await;
    _ = t2.await;
    host.shutdown_all(false).await;
}

fn cost_session_factory(
    workdir: PathBuf,
    team_tx_slot: Arc<Mutex<Option<mpsc::UnboundedSender<TeamEvent>>>>,
) -> Arc<dyn SessionFactory> {
    Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::TextDelta("priced".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ])]));
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.pricing = Some(ModelPricing {
            input: 0.01,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        });
        let agent = AgentTestBuilder::new(cwd)
            .wire(Arc::clone(&wire))
            .config(cfg)
            .build()
            .with_permission_handler(req.permission_handler);
        let (team_tx, team_rx) = mpsc::unbounded_channel();
        *team_tx_slot.lock().expect("lock team_tx") = Some(team_tx.clone());
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
        let team = Arc::new(
            TeamHandle::with_mailbox(spawner, Arc::new(AgentMailbox::new()))
                .with_event_sender(team_tx),
        );
        Ok(AcpSession::new(agent).with_team(team, team_rx))
    }))
}

#[tokio::test]
async fn session_cost_seeded_from_store_and_accumulates_team_turn_cost() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                "cost-session",
                "cost",
                TEST_MODEL,
                &dir.path().display().to_string(),
            )
            .expect("create session");
        guard
            .add_session_cost_micros("cost-session", 25_000)
            .expect("seed cost");
    }

    let team_tx_slot = Arc::new(Mutex::new(None));
    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(
        cfg,
        cost_session_factory(dir.path().to_path_buf(), Arc::clone(&team_tx_slot)),
    );

    let (mut w, mut r, conn_task) = spawn_test_connection(&host, None);
    let resumed = send_test_rpc(
        &mut w,
        &mut r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/resume",
            "params": { "sessionId": "cost-session", "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    assert!(resumed.get("result").is_some());

    // Emit a subagent TeamEvent::TurnCost (+15_000 micros -> 40_000 micros = $0.04).
    let team_tx = team_tx_slot.lock().expect("lock").clone().expect("team tx");
    team_tx
        .send(TeamEvent::TurnCost {
            name: "sub-1".to_owned(),
            cost_micros: 15_000,
        })
        .expect("send team cost");

    let team_cost = loop {
        let v = read_test_frame(&mut r).await;
        if v["params"]["update"]["sessionUpdate"] == "usage_update" {
            break v["params"]["update"]["cost"]["amount"]
                .as_f64()
                .expect("amount");
        }
    };
    assert!((team_cost - 0.04).abs() < 1e-9, "got {team_cost}");

    // Now run a root prompt (+10_000 micros -> 50_000 micros = $0.05).
    write_test_rpc(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": { "sessionId": "cost-session", "prompt": [{ "type": "text", "text": "hi" }] }
        }),
    )
    .await;

    let mut last_cost = None;
    loop {
        let v = read_test_frame(&mut r).await;
        if v["params"]["update"]["sessionUpdate"] == "usage_update" {
            last_cost = v["params"]["update"]["cost"]["amount"].as_f64();
        }
        if v.get("id") == Some(&json!(2)) {
            break;
        }
    }
    let final_cost = last_cost.expect("root usage_update cost");
    assert!((final_cost - 0.05).abs() < 1e-9, "got {final_cost}");

    drop(w);
    _ = conn_task.await;
    host.shutdown_all(false).await;
}

fn lifecycle_session_factory(
    workdir_with_guard: PathBuf,
    guard_plugin: Arc<PluginClient>,
    with_guard_refreshes: Arc<AtomicUsize>,
    without_guard_refreshes: Arc<AtomicUsize>,
) -> Arc<dyn SessionFactory> {
    Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir_with_guard.clone());
        let attach_guard = cwd == workdir_with_guard;
        let mut cfg = AgentConfig::new(TEST_MODEL);
        if attach_guard {
            cfg.session_mode = SessionMode::Auto;
        }
        let mut agent = AgentTestBuilder::new(cwd)
            .wire(Arc::new(ScriptedWire::from_turns([])))
            .config(cfg)
            .build()
            .with_permission_handler(req.permission_handler);
        let counter = if attach_guard {
            let plugin = Arc::clone(&guard_plugin);
            agent = agent
                .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&plugin)]));
            agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![plugin]))));
            Arc::clone(&with_guard_refreshes)
        } else {
            Arc::clone(&without_guard_refreshes)
        };
        Ok(
            AcpSession::new(agent).with_on_plugin_manifest_refresh(
                move |_agent, plugin_name, _| {
                    if plugin_name == "guard" {
                        counter.fetch_add(1, Ordering::AcqRel);
                    }
                },
            ),
        )
    }))
}

#[tokio::test]
async fn plugin_lifecycle_unavailable_downgrades_auto_mode_and_restarted_refreshes_manifest() {
    let dir = TempDir::new().expect("tempdir");
    let work_a = dir.path().join("with-guard");
    let work_b = dir.path().join("without-guard");
    std::fs::create_dir_all(&work_a).expect("create work_a");
    std::fs::create_dir_all(&work_b).expect("create work_b");

    let (lifecycle_tx, lifecycle_rx) = mpsc::unbounded_channel();
    let fail_marker = dir.path().join("fail-guard");
    let guard_plugin = spawn_mock_guard_plugin(dir.path(), &fail_marker, lifecycle_tx).await;

    let refreshed_a = Arc::new(AtomicUsize::new(0));
    let refreshed_b = Arc::new(AtomicUsize::new(0));
    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.plugin_lifecycle_rx = Some(lifecycle_rx);
    let host = SessionHost::new(
        cfg,
        lifecycle_session_factory(
            work_a.clone(),
            Arc::clone(&guard_plugin),
            Arc::clone(&refreshed_a),
            Arc::clone(&refreshed_b),
        ),
    );

    let (mut wa, mut ra, task_a) = spawn_test_connection(&host, None);
    let (mut wb, mut rb, task_b) = spawn_test_connection(&host, None);
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": { "session": { "notices": true } }
        }
    });
    _ = send_test_rpc(&mut wa, &mut ra, init_req.clone()).await;
    _ = send_test_rpc(&mut wb, &mut rb, init_req).await;

    let created_a = send_test_rpc(
        &mut wa,
        &mut ra,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": work_a.display().to_string() }
        }),
    )
    .await;
    assert_eq!(created_a["result"]["modes"]["currentModeId"], "auto");
    let sid_b = send_test_rpc(
        &mut wb,
        &mut rb,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": work_b.display().to_string() }
        }),
    )
    .await["result"]["sessionId"]
        .as_str()
        .expect("sid_b")
        .to_owned();
    _ = read_test_frame(&mut ra).await;
    _ = read_test_frame(&mut rb).await;

    std::fs::write(&fail_marker, "fail").expect("write fail marker");
    assert!(guard_plugin.reload().await.is_err());
    assert!(guard_plugin.is_unavailable());

    let (saw_mode, saw_cfg, notice_msg) = collect_unavailable_updates(&mut ra).await;
    assert!(saw_mode && saw_cfg, "expected mode and config updates");
    assert!(
        notice_msg.contains("Plugin `guard` is unavailable")
            && notice_msg.contains("Session mode downgraded from auto to manual."),
        "unexpected notice: {notice_msg}"
    );
    assert_eq!(host.list_live_sessions(Some(&work_a))[0].mode, "manual");

    std::fs::remove_file(&fail_marker).expect("remove fail marker");
    guard_plugin.reload().await.expect("reload guard plugin");
    while read_test_frame(&mut ra).await["params"]["update"]["sessionUpdate"]
        != "available_commands_update"
    {}
    assert_eq!(refreshed_a.load(Ordering::Acquire), 1);

    // Fence session B via a round-trip RPC to ensure no spurious notice or refresh arrived.
    assert!(
        !saw_spurious_lifecycle_updates(&mut wb, &mut rb, &sid_b).await,
        "unrelated session B must not receive guard updates"
    );
    assert_eq!(refreshed_b.load(Ordering::Acquire), 0);

    _ = guard_plugin.shutdown().await;
    drop(wa);
    drop(wb);
    _ = task_a.await;
    _ = task_b.await;
    host.shutdown_all(false).await;
}

async fn spawn_mock_guard_plugin(
    dir: &Path,
    fail_marker: &Path,
    lifecycle_tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
) -> Arc<PluginClient> {
    let manifest_path = dir.join("guard-manifest.json");
    let mut manifest = PluginManifest::new("guard", "0.1.0");
    manifest.capabilities.permission_classifier = true;
    std::fs::write(
        &manifest_path,
        serde_json::to_string(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");

    Arc::new(
        PluginClient::spawn(
            &PluginConfig {
                name: "guard".to_owned(),
                command: vec![
                    "sh".to_owned(),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mock_guard.sh").to_owned(),
                    fail_marker.display().to_string(),
                    manifest_path.display().to_string(),
                ],
                enabled: Some(true),
                timeout_ms: Some(5_000),
                startup_timeout_ms: Some(5_000),
                env: BTreeMap::new(),
                config: Value::Null,
            },
            None,
            Arc::new(NoopHostCallback),
            None,
        )
        .await
        .expect("spawn mock guard plugin")
        .with_lifecycle_sender(lifecycle_tx),
    )
}

async fn collect_unavailable_updates(
    reader: &mut BufReader<tokio::io::DuplexStream>,
) -> (bool, bool, String) {
    let mut saw_mode = false;
    let mut saw_cfg = false;
    let mut notice = None;
    while !(saw_mode && saw_cfg && notice.is_some()) {
        let frame = read_test_frame(reader).await;
        match frame["params"]["update"]["sessionUpdate"].as_str() {
            Some("current_mode_update")
                if frame["params"]["update"]["currentModeId"] == "manual" =>
            {
                saw_mode = true;
            }
            Some("config_option_update") => saw_cfg = true,
            Some("notice") => {
                notice = frame["params"]["update"]["message"]
                    .as_str()
                    .map(str::to_owned);
            }
            _ => {}
        }
    }
    (saw_mode, saw_cfg, notice.expect("notice"))
}

async fn saw_spurious_lifecycle_updates(
    writer: &mut tokio::io::DuplexStream,
    reader: &mut BufReader<tokio::io::DuplexStream>,
    session_id: &str,
) -> bool {
    let mut saw_update = false;
    write_test_rpc(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/set_mode",
            "params": { "sessionId": session_id, "modeId": "manual" }
        }),
    )
    .await;
    loop {
        let frame = read_test_frame(reader).await;
        if frame.get("id") == Some(&json!(3)) {
            return saw_update;
        }
        if matches!(
            frame["params"]["update"]["sessionUpdate"].as_str(),
            Some("notice" | "available_commands_update")
        ) {
            saw_update = true;
        }
    }
}

fn spawn_test_connection(
    host: &Arc<SessionHost>,
    extra: Option<Arc<dyn ExtraMethodHandler>>,
) -> (
    tokio::io::DuplexStream,
    BufReader<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (client_in, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_out) = tokio::io::duplex(64 * 1024);
    let host = Arc::clone(host);
    let task =
        tokio::spawn(async move { host.serve_connection(server_in, server_out, extra).await });
    (client_in, BufReader::new(client_out), task)
}

struct TestAttachHandler;

#[async_trait]
impl ExtraMethodHandler for TestAttachHandler {
    async fn handle_method(
        &self,
        ctx: &ConnectionContext<'_>,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<ExtraMethodOutcome> {
        if method == "test/attach_observer" || method == "test/attach_interactive" {
            let sid = params
                .as_ref()
                .and_then(|p| p.get("sessionId"))
                .and_then(Value::as_str)
                .expect("sessionId");
            let mode = if method == "test/attach_observer" {
                AttachMode::Observer
            } else {
                AttachMode::Interactive
            };
            _ = ctx
                .attach_session(sid, mode, ReplayMode::None)
                .await
                .expect("attach client");
            if let Some(id) = id {
                _ = ctx.writer.send_result(id, json!({ "ok": true })).await?;
            }
            return Ok(ExtraMethodOutcome::Handled);
        }
        Ok(ExtraMethodOutcome::NotFound)
    }
}

async fn send_test_rpc(
    writer: &mut tokio::io::DuplexStream,
    reader: &mut BufReader<tokio::io::DuplexStream>,
    req: Value,
) -> Value {
    write_test_rpc(writer, &req).await;
    loop {
        let v = read_test_frame(reader).await;
        if v.get("id").is_some() {
            return v;
        }
    }
}

async fn write_test_rpc(writer: &mut tokio::io::DuplexStream, req: &Value) {
    let mut line = serde_json::to_string(req).expect("json");
    line.push('\n');
    writer.write_all(line.as_bytes()).await.expect("write");
    writer.flush().await.expect("flush");
}

async fn read_test_frame(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
    let mut buf = String::new();
    let n = reader.read_line(&mut buf).await.expect("read");
    assert!(n > 0, "unexpected EOF");
    serde_json::from_str(&buf).expect("parse")
}

#[tokio::test]
async fn session_host_enqueue_prompt_wakes_idle_steers_busy_and_handles_missing() {
    let dir = TempDir::new().expect("tempdir");
    let first_entered = Arc::new(Notify::new());
    let first_release = Arc::new(Notify::new());

    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        enqueue_test_factory(
            dir.path().to_path_buf(),
            Arc::clone(&first_entered),
            Arc::clone(&first_release),
        ),
    );

    assert_eq!(
        host.enqueue_prompt("missing-session", "hi".to_owned(), None, true, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );

    let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);
    _ = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        }),
    )
    .await;
    let created = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    assert_eq!(
        host.enqueue_prompt(
            &session_id,
            "skip".to_owned(),
            Some("schedule".to_owned()),
            false,
            true,
        )
        .await,
        EnqueueDelivery::SessionNotFound
    );

    let entered_wait = first_entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    assert_eq!(
        host.enqueue_prompt(
            &session_id,
            "scheduled task".to_owned(),
            Some("schedule".to_owned()),
            true,
            true,
        )
        .await,
        EnqueueDelivery::StartedTurn
    );
    entered_wait.await;

    assert_eq!(
        host.enqueue_prompt(
            &session_id,
            "follow-up steering".to_owned(),
            Some("schedule".to_owned()),
            false,
            true,
        )
        .await,
        EnqueueDelivery::QueuedSteering
    );

    first_release.notify_one();
    wait_for_broadcast_texts(&mut reader, &["woke-turn", "steered-turn"]).await;

    drop(writer);
    drop(reader);
    host.shutdown_all(false).await;
    _ = host_task.await;
}

#[tokio::test]
async fn stop_hook_enqueue_prompt_with_steer_if_busy_false_runs_next_turn() {
    let dir = TempDir::new().expect("tempdir");
    let host_slot: Arc<OnceLock<Weak<SessionHost>>> = Arc::new(OnceLock::new());
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let second_stop_done = Arc::new(Notify::new());
    let wire_calls = Arc::new(AtomicUsize::new(0));

    let (plugin_client, plugin_server) = spawn_stop_enqueue_plugin(
        Arc::clone(&host_slot),
        Arc::clone(&stop_calls),
        Arc::clone(&second_stop_done),
    )
    .await;

    let factory_dir = dir.path().to_path_buf();
    let factory_wire_calls = Arc::clone(&wire_calls);
    let factory_plugin = Arc::clone(&plugin_client);
    let factory: Arc<dyn SessionFactory> =
        Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.unwrap_or_else(|| factory_dir.clone());
            let wire = Arc::new(ScriptedWire::from_turns([
                text_turn("round-1-reply"),
                text_turn("round-2-reply"),
            ]));
            factory_wire_calls.fetch_add(1, Ordering::SeqCst);
            let hooks = HookRunner::new(Vec::new()).with_plugins(vec![Arc::clone(&factory_plugin)]);
            let agent = AgentTestBuilder::new(cwd)
                .wire(wire)
                .build()
                .with_hooks(hooks)
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        }));

    let host = SessionHost::new(SessionHostConfig::daemon(1024 * 1024), factory);
    _ = host_slot.set(Arc::downgrade(&host));

    let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);
    _ = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        }),
    )
    .await;
    let created = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let second_stop_wait = second_stop_done.notified();
    tokio::pin!(second_stop_wait);
    second_stop_wait.as_mut().enable();

    write_test_rpc(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "start round 1" }]
            }
        }),
    )
    .await;

    wait_for_broadcast_texts(&mut reader, &["round-1-reply", "round-2-reply"]).await;
    tokio::time::timeout(Duration::from_secs(5), second_stop_wait)
        .await
        .expect("timed out waiting for second Stop hook");
    assert_eq!(stop_calls.load(Ordering::SeqCst), 2);
    assert_eq!(wire_calls.load(Ordering::SeqCst), 1);

    drop(writer);
    drop(reader);
    host.shutdown_all(false).await;
    _ = host_task.await;
    plugin_client.shutdown().await.expect("shutdown plugin");
    plugin_server.await.expect("join plugin server");
}

struct StopEnqueueHostCallback {
    host: Arc<OnceLock<Weak<SessionHost>>>,
}

#[async_trait]
impl HostCallback for StopEnqueueHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        if method != HOST_METHOD_ENQUEUE_PROMPT {
            return Err(RpcError::method_not_found(method));
        }
        let req: HostEnqueuePromptParams = parse_params(method, params)?;
        let host = self
            .host
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| RpcError::internal_error("host dropped"))?;
        let sid = req
            .session_id
            .as_deref()
            .ok_or_else(|| RpcError::invalid_params("missing session_id"))?;
        let delivery = host
            .enqueue_prompt(
                sid,
                req.prompt,
                req.source,
                req.wake_if_idle,
                req.steer_if_busy,
            )
            .await;
        let result = HostEnqueuePromptResult {
            accepted: delivery != EnqueueDelivery::SessionNotFound,
            delivery,
        };
        serde_json::to_value(result).map_err(|err| RpcError::internal_error(err.to_string()))
    }
}

async fn spawn_stop_enqueue_plugin(
    host_slot: Arc<OnceLock<Weak<SessionHost>>>,
    stop_calls: Arc<AtomicUsize>,
    second_stop_done: Arc<Notify>,
) -> (Arc<PluginClient>, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);

    let plugin_server = tokio::spawn(async move {
        serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(2),
            "test-goal",
            move |req, cancel, peer| {
                let IncomingRequest { id, method, params } = req;
                match method.as_str() {
                    "initialize" => {
                        let manifest = PluginManifest {
                            hooks: vec![PluginHookSubscription {
                                event: HookEvent::Stop,
                                matchers: Vec::new(),
                                on_error: HookErrorPolicy::Allow,
                                stage: None,
                            }],
                            ..PluginManifest::new("test-goal", "0.1.0")
                        };
                        ConcurrentAction::Reply(Response::ok_serialize(id, &manifest))
                    }
                    "hook/invoke" => {
                        let stops = Arc::clone(&stop_calls);
                        let second_stop_done = Arc::clone(&second_stop_done);
                        let peer = peer.clone();
                        ConcurrentAction::Spawn(Box::pin(async move {
                            let input: HookInput =
                                serde_json::from_value(params).expect("decode hook input");
                            let call_num = stops.fetch_add(1, Ordering::SeqCst);
                            if call_num == 0 {
                                let enq = HostEnqueuePromptParams {
                                    prompt: "continue round 2".to_owned(),
                                    session_id: input.session_id,
                                    source: Some("goal:test".to_owned()),
                                    wake_if_idle: true,
                                    steer_if_busy: false,
                                };
                                let reply: HostEnqueuePromptResult = peer
                                    .call(HOST_METHOD_ENQUEUE_PROMPT, &enq, Some(&cancel))
                                    .await
                                    .expect("enqueue_prompt ok");
                                assert!(reply.accepted);
                                assert_eq!(reply.delivery, EnqueueDelivery::StartedTurn);
                            } else if call_num == 1 {
                                second_stop_done.notify_one();
                            }
                            Response::ok_serialize(id, &PluginHookResult::default())
                        }))
                    }
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        )
        .await
        .expect("plugin server ok");
    });

    let plugin_client = Arc::new(
        PluginClient::from_io(
            client_read,
            client_write,
            json!({}),
            None,
            Arc::new(StopEnqueueHostCallback { host: host_slot }),
        )
        .await
        .expect("connect test-goal plugin"),
    );

    (plugin_client, plugin_server)
}

#[tokio::test]
async fn enqueue_prompt_hydrates_stopped_session_persists_turn_and_auto_closes() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));

    let session_id = "hydrated-auto-close";
    {
        let guard = lock_unpoisoned(&store);
        guard
            .create_session(
                session_id,
                "Prior session",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create session");
        guard
            .append_message(
                session_id,
                &ox_core::message::Message::user("prior question"),
            )
            .expect("append user");
        guard
            .append_message(
                session_id,
                &ox_core::message::Message::assistant("prior answer"),
            )
            .expect("append assistant");
    }

    let wire = Arc::new(ScriptedWire::from_turns([text_turn("hydrated reply")]));
    let wire_for_factory = Arc::clone(&wire);
    let shutdown_called = Arc::new(AtomicBool::new(false));
    let shutdown_for_factory = Arc::clone(&shutdown_called);

    let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.expect("hydrated session receives persisted cwd");
        let agent = AgentTestBuilder::new(cwd)
            .wire(Arc::clone(&wire_for_factory) as Arc<dyn Wire>)
            .build()
            .with_permission_handler(req.permission_handler);
        let flag = Arc::clone(&shutdown_for_factory);
        Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
            flag.store(true, Ordering::SeqCst);
        }))
    }));

    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(cfg, factory);
    assert_eq!(host.live_session_count(), 0);

    let closed_notify = host.session_closed_notify();
    let closed_wait = closed_notify.notified();
    tokio::pin!(closed_wait);
    closed_wait.as_mut().enable();

    assert_eq!(
        host.enqueue_prompt(
            session_id,
            "scheduled wake-up".to_owned(),
            Some("schedule:schedule-1".to_owned()),
            true,
            true,
        )
        .await,
        EnqueueDelivery::StartedTurn
    );

    tokio::time::timeout(Duration::from_secs(5), closed_wait)
        .await
        .expect("hydrated detached session should auto-close after idle");
    assert_eq!(host.live_session_count(), 0);
    assert!(
        shutdown_called.load(Ordering::SeqCst),
        "hydrated session shutdown hook must run before exiting"
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    let texts: Vec<String> = requests[0].messages.iter().map(message_text).collect();
    assert_eq!(
        texts,
        vec!["prior question", "prior answer", "scheduled wake-up"]
    );

    let persisted = lock_unpoisoned(&store)
        .load_hydrated_active_messages(session_id)
        .expect("load persisted messages");
    let persisted_texts: Vec<String> = persisted.iter().map(message_text).collect();
    assert_eq!(
        persisted_texts,
        vec![
            "prior question",
            "prior answer",
            "scheduled wake-up",
            "hydrated reply",
        ]
    );
}

#[tokio::test]
async fn enqueue_prompt_hydrated_session_promotes_to_persistent_when_client_attaches_mid_turn() {
    let session_id = "hydrated-promoted";
    let (_dir, store, host, first_release) =
        setup_hydrated_session_host(session_id, "Promoted session").await;

    // Attach a client mid-turn, then detach before the turn finishes. Promotion must persist so
    // the session stays live after the turn completes.
    let (writer, _rx, _closed) = OutboundWriter::channel_with_capacity(32);
    let client_rpc = Arc::new(PendingClientRpcRegistry::new());
    let attached = host
        .attach_client(AttachClientArgs {
            client_id: 99,
            session_id,
            mode: AttachMode::Interactive,
            replay: ReplayMode::Snapshot,
            writer: &writer,
            caps: AcpClientCapabilities::default(),
            client_rpc: &client_rpc,
        })
        .await
        .expect("attach to hydrated session");
    assert_eq!(attached.session_id, session_id);
    host.detach_client(99, session_id).expect("detach client");

    first_release.notify_one();

    wait_until_host(
        Duration::from_secs(5),
        "timed out waiting for promoted hydrated session to settle idle",
        || {
            let sessions = host.list_live_sessions(None);
            sessions.len() == 1
                && sessions[0].session_id == session_id
                && sessions[0].state == crate::client_router::SessionActivityState::Idle
        },
    )
    .await;
    assert_eq!(host.live_session_count(), 1);

    // Sending a follow-up prompt reuses the same promoted worker without re-hydrating.
    assert_eq!(
        host.enqueue_prompt(
            session_id,
            "follow-up after promotion".to_owned(),
            Some("schedule:schedule-2".to_owned()),
            true,
            true,
        )
        .await,
        EnqueueDelivery::StartedTurn
    );
    wait_until_host(
        Duration::from_secs(5),
        "timed out waiting for persisted message count >= 4",
        || {
            lock_unpoisoned(&store)
                .load_hydrated_active_messages(session_id)
                .expect("load messages")
                .len()
                >= 4
        },
    )
    .await;
    assert_eq!(host.live_session_count(), 1);

    host.shutdown_all(false).await;
}

#[tokio::test]
async fn failed_attach_to_hydrated_session_preserves_auto_close() {
    let session_id = "hydrated-failed-attach";
    let (_dir, _store, host, first_release) =
        setup_hydrated_session_host(session_id, "Failed attach session").await;

    // Drop the receiver so the outbound writer is closed and `attach_client` fails during replay.
    let (writer, rx, _closed) = OutboundWriter::channel_with_capacity(32);
    drop(rx);
    let client_rpc = Arc::new(PendingClientRpcRegistry::new());
    let attach_err = host
        .attach_client(AttachClientArgs {
            client_id: 101,
            session_id,
            mode: AttachMode::Interactive,
            replay: ReplayMode::Snapshot,
            writer: &writer,
            caps: AcpClientCapabilities::default(),
            client_rpc: &client_rpc,
        })
        .await
        .expect_err("attach with closed writer must fail");
    assert_eq!(attach_err.code, ox_jsonrpc::INTERNAL_ERROR);

    first_release.notify_one();

    // Because attach failed, `auto_close_when_idle_detached` must stay enabled and the session
    // must auto-close once the turn completes.
    wait_until_host(
        Duration::from_secs(5),
        "hydrated session must auto-close after a failed attach attempt",
        || host.live_session_count() == 0,
    )
    .await;

    host.shutdown_all(false).await;
}

#[tokio::test]
async fn hydrated_turn_completing_during_suspended_attach_stays_pinned_then_auto_closes_on_failure()
{
    let session_id = "hydrated-suspended-attach";
    let (_dir, _store, host, first_release) =
        setup_hydrated_session_host(session_id, "Suspended attach session").await;

    // Pre-fill a capacity-1 outbound writer so `attach_client` acquires `AttachPin` and suspends
    // mid-replay waiting for buffer space.
    let (writer, rx, _closed) = OutboundWriter::channel_with_capacity(1);
    assert_eq!(
        writer.send_raw_line("{}".to_owned()).await,
        crate::WriteStatus::Written
    );
    let client_rpc = Arc::new(PendingClientRpcRegistry::new());
    let host_for_attach = Arc::clone(&host);
    let attach_task = tokio::spawn(async move {
        host_for_attach
            .attach_client(AttachClientArgs {
                client_id: 102,
                session_id,
                mode: AttachMode::Interactive,
                replay: ReplayMode::Snapshot,
                writer: &writer,
                caps: AcpClientCapabilities::default(),
                client_rpc: &client_rpc,
            })
            .await
    });

    // Wait until the attach task holds `attach_pin` (`strong_count > 1`).
    wait_until_host(
        Duration::from_secs(2),
        "attach_client should acquire attach_pin before suspending on replay",
        || {
            lock_unpoisoned(&host.state)
                .sessions
                .get(session_id)
                .is_some_and(|hosted| Arc::strong_count(&hosted.attach_pin) > 1)
        },
    )
    .await;

    // Complete the hydrated turn while `attach_client` is suspended mid-replay. The worker must
    // settle Idle without auto-closing while the attach pin is held.
    first_release.notify_one();
    wait_until_host(
        Duration::from_secs(5),
        "hydrated session must stay pinned and settle Idle while attach is in flight",
        || {
            let sessions = host.list_live_sessions(None);
            sessions.len() == 1
                && sessions[0].session_id == session_id
                && sessions[0].state == crate::client_router::SessionActivityState::Idle
        },
    )
    .await;
    assert_eq!(host.live_session_count(), 1);

    // Fail the suspended attach by dropping the client receiver. Dropping `AttachPin` must wake
    // the idle worker via `CheckAutoClose` so the session auto-closes cleanly.
    drop(rx);
    let attach_err = attach_task
        .await
        .expect("join attach task")
        .expect_err("attach with dropped receiver must fail");
    assert_eq!(attach_err.code, ox_jsonrpc::INTERNAL_ERROR);

    wait_until_host(
        Duration::from_secs(5),
        "idle hydrated session must auto-close once failed attach drops its pin",
        || host.live_session_count() == 0,
    )
    .await;

    host.shutdown_all(false).await;
}

#[tokio::test]
async fn failed_session_load_on_live_hydrated_session_preserves_auto_close() {
    let session_id = "hydrated-failed-session-load";
    let (_dir, _store, host, first_release) =
        setup_hydrated_session_host(session_id, "Failed session/load").await;

    // Pre-fill a capacity-1 outbound channel so `session/load` acquires `AttachPin` in
    // `lookup_live_session_for_open` and suspends mid-replay in `attach_existing_live_session`.
    let (outbound, out_rx, output_closed) = OutboundWriter::channel_with_capacity(1);
    assert_eq!(
        outbound.send_raw_line("{}".to_owned()).await,
        crate::WriteStatus::Written
    );
    let (mut client_w, server_r) = tokio::io::duplex(4096);
    let conn = super::connection::ClientConnection::new(
        103,
        Arc::clone(&host),
        server_r,
        outbound,
        output_closed,
        None,
    );
    let conn_task = tokio::spawn(conn.run());

    let load_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/load",
        "params": { "sessionId": session_id },
    });
    let mut line = serde_json::to_string(&load_req).expect("serialize load req");
    line.push('\n');
    client_w
        .write_all(line.as_bytes())
        .await
        .expect("write load req");
    drop(client_w);

    // Wait until `lookup_live_session_for_open` and `attach_client` hold `attach_pin`.
    wait_until_host(
        Duration::from_secs(2),
        "session/load should acquire attach_pin before suspending on replay",
        || {
            lock_unpoisoned(&host.state)
                .sessions
                .get(session_id)
                .is_some_and(|hosted| Arc::strong_count(&hosted.attach_pin) > 1)
        },
    )
    .await;

    // Complete the hydrated turn while `session/load` is suspended. The worker must settle Idle
    // without auto-closing while pinned.
    first_release.notify_one();
    wait_until_host(
        Duration::from_secs(5),
        "hydrated session must stay pinned and settle Idle while session/load is in flight",
        || {
            let sessions = host.list_live_sessions(None);
            sessions.len() == 1
                && sessions[0].session_id == session_id
                && sessions[0].state == crate::client_router::SessionActivityState::Idle
        },
    )
    .await;
    assert_eq!(host.live_session_count(), 1);

    // Dropping `out_rx` fails replay inside `attach_existing_live_session`. Dropping `AttachPin`
    // must wake the idle worker via `CheckAutoClose` so the session auto-closes cleanly.
    drop(out_rx);
    tokio::time::timeout(Duration::from_secs(5), conn_task)
        .await
        .expect("connection should exit after failed session/load")
        .expect("conn join")
        .expect("conn ok");

    wait_until_host(
        Duration::from_secs(5),
        "hydrated session must auto-close once failed session/load drops its pin",
        || host.live_session_count() == 0,
    )
    .await;

    host.shutdown_all(false).await;
}

async fn setup_hydrated_session_host(
    session_id: &str,
    title: &str,
) -> (
    TempDir,
    Arc<Mutex<SessionStore>>,
    Arc<SessionHost>,
    Arc<Notify>,
) {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    lock_unpoisoned(&store)
        .create_session(
            session_id,
            title,
            TEST_MODEL,
            &workdir.display().to_string(),
        )
        .expect("create session");

    let first_entered = Arc::new(Notify::new());
    let first_release = Arc::new(Notify::new());
    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(
        cfg,
        enqueue_test_factory(
            workdir,
            Arc::clone(&first_entered),
            Arc::clone(&first_release),
        ),
    );

    let entered_wait = first_entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    assert_eq!(
        host.enqueue_prompt(
            session_id,
            "scheduled wake".to_owned(),
            Some("schedule:schedule-1".to_owned()),
            true,
            true,
        )
        .await,
        EnqueueDelivery::StartedTurn
    );
    entered_wait.await;
    assert_eq!(host.live_session_count(), 1);
    (dir, store, host, first_release)
}

async fn wait_until_host(timeout: Duration, message: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{message}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn enqueue_prompt_concurrent_hydration_serializes_into_single_worker() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let session_id = "hydrated-concurrent";
    lock_unpoisoned(&store)
        .create_session(
            session_id,
            "Concurrent hydration",
            TEST_MODEL,
            &workdir.display().to_string(),
        )
        .expect("create session");

    let factory_calls = Arc::new(AtomicUsize::new(0));
    let factory_entered = Arc::new(Notify::new());
    let factory_release = Arc::new(Notify::new());
    let turn_entered = Arc::new(Notify::new());
    let turn_release = Arc::new(Notify::new());

    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(
        cfg,
        Arc::new(ConcurrentHydrationFactory {
            calls: Arc::clone(&factory_calls),
            factory_entered: Arc::clone(&factory_entered),
            factory_release: Arc::clone(&factory_release),
            turn_entered: Arc::clone(&turn_entered),
            turn_release: Arc::clone(&turn_release),
        }),
    );

    let factory_wait = factory_entered.notified();
    tokio::pin!(factory_wait);
    factory_wait.as_mut().enable();

    let host_a = Arc::clone(&host);
    let task_a = tokio::spawn(async move {
        host_a
            .enqueue_prompt(session_id, "first prompt".to_owned(), None, true, true)
            .await
    });
    factory_wait.await;
    assert_eq!(host.live_session_count(), 1);

    let host_b = Arc::clone(&host);
    let task_b = tokio::spawn(async move {
        host_b
            .enqueue_prompt(session_id, "second prompt".to_owned(), None, true, true)
            .await
    });
    tokio::task::yield_now().await;

    let turn_wait = turn_entered.notified();
    tokio::pin!(turn_wait);
    turn_wait.as_mut().enable();
    factory_release.notify_one();

    let delivery_a = task_a.await.expect("join a");
    turn_wait.await;
    let delivery_b = task_b.await.expect("join b");
    assert_eq!(factory_calls.load(Ordering::Acquire), 1);
    assert_eq!(delivery_a, EnqueueDelivery::StartedTurn);
    assert!(
        matches!(
            delivery_b,
            EnqueueDelivery::StartedTurn | EnqueueDelivery::QueuedSteering
        ),
        "second concurrent enqueue must reuse the hydrated worker: {delivery_b:?}"
    );

    let closed = host.session_closed_notify();
    let closed_wait = closed.notified();
    tokio::pin!(closed_wait);
    closed_wait.as_mut().enable();
    turn_release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), closed_wait)
        .await
        .expect("hydrated worker should auto-close after completing both prompts");
    assert_eq!(host.live_session_count(), 0);
}

#[tokio::test]
async fn enqueue_prompt_hydration_lease_failure_runs_shutdown_and_clears_live_count() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let session_id = "hydrated-lease-fail";
    lock_unpoisoned(&store)
        .create_session(
            session_id,
            "Lease failure",
            TEST_MODEL,
            &workdir.display().to_string(),
        )
        .expect("create session");
    let lease_dir = SessionLeaseDir::for_db(&db_path);
    std::fs::write(lease_dir.dir(), b"not a directory").expect("obstruct lease dir");

    let shutdown_called = Arc::new(AtomicBool::new(false));
    let shutdown_flag = Arc::clone(&shutdown_called);
    let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.expect("hydrated cwd");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("never")]));
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        let flag = Arc::clone(&shutdown_flag);
        Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
            flag.store(true, Ordering::SeqCst);
        }))
    }));

    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(store);
    let host = SessionHost::new(cfg, factory);

    assert_eq!(
        host.enqueue_prompt(session_id, "wake".to_owned(), None, true, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );
    assert!(shutdown_called.load(Ordering::SeqCst));
    assert_eq!(host.live_session_count(), 0);
}

#[tokio::test]
async fn enqueue_prompt_in_flight_hydration_counts_as_live_and_bails_cleanly_on_shutdown() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let session_id = "hydrated-shutdown-race";
    lock_unpoisoned(&store)
        .create_session(
            session_id,
            "Shutdown race",
            TEST_MODEL,
            &workdir.display().to_string(),
        )
        .expect("create session");

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let shutdown_called = Arc::new(AtomicBool::new(false));

    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(store);
    let host = SessionHost::new(
        cfg,
        Arc::new(SlowHydrationFactory {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            shutdown_called: Arc::clone(&shutdown_called),
        }),
    );

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    let host_for_enqueue = Arc::clone(&host);
    let enqueue_task = tokio::spawn(async move {
        host_for_enqueue
            .enqueue_prompt(
                session_id,
                "wake during shutdown".to_owned(),
                None,
                true,
                true,
            )
            .await
    });
    entered_wait.await;
    assert_eq!(host.live_session_count(), 1);

    host.shutdown_all(false).await;
    release.notify_one();

    let delivery = enqueue_task.await.expect("join enqueue");
    assert_eq!(delivery, EnqueueDelivery::SessionNotFound);
    assert!(shutdown_called.load(Ordering::SeqCst));
    assert_eq!(host.live_session_count(), 0);
}

#[tokio::test]
async fn enqueue_prompt_refuses_archived_missing_workdir_wake_false_and_stdio_mode() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("project");
    let deleted_dir = dir.path().join("deleted");
    std::fs::create_dir_all(&workdir).expect("create project dir");
    std::fs::create_dir_all(&deleted_dir).expect("create deleted dir");

    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let archived_child_id = {
        let guard = lock_unpoisoned(&store);
        guard
            .create_session(
                "stopped-ok",
                "Stopped",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create stopped-ok");
        guard
            .create_session(
                "archived-root",
                "Archived root",
                TEST_MODEL,
                &workdir.display().to_string(),
            )
            .expect("create archived-root");
        let child = guard
            .fork_session("archived-root", ox_core::session::ForkPoint::Head, None)
            .expect("fork child");
        guard
            .archive_session("archived-root")
            .expect("archive root");
        guard
            .create_session(
                "missing-cwd",
                "Missing cwd",
                TEST_MODEL,
                &deleted_dir.display().to_string(),
            )
            .expect("create missing-cwd");
        child.id
    };
    std::fs::remove_dir(&deleted_dir).expect("remove deleted dir");

    let mut daemon_cfg = SessionHostConfig::daemon(1024 * 1024);
    daemon_cfg.session_store = Some(Arc::clone(&store));
    let daemon_host = SessionHost::new(daemon_cfg, simple_factory(workdir.clone()));

    assert_eq!(
        daemon_host
            .enqueue_prompt("stopped-ok", "skip".to_owned(), None, false, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );
    assert_eq!(
        daemon_host
            .enqueue_prompt("archived-root", "wake".to_owned(), None, true, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );
    assert_eq!(
        daemon_host
            .enqueue_prompt(&archived_child_id, "wake".to_owned(), None, true, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );
    assert_eq!(
        daemon_host
            .enqueue_prompt("missing-cwd", "wake".to_owned(), None, true, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );
    assert_eq!(daemon_host.live_session_count(), 0);

    let mut stdio_cfg = SessionHostConfig::stdio(1024 * 1024);
    stdio_cfg.session_store = Some(Arc::clone(&store));
    let stdio_host = SessionHost::new(stdio_cfg, simple_factory(workdir));
    assert_eq!(
        stdio_host
            .enqueue_prompt("stopped-ok", "wake".to_owned(), None, true, true)
            .await,
        EnqueueDelivery::SessionNotFound
    );
    assert_eq!(stdio_host.live_session_count(), 0);
}

struct ConcurrentHydrationFactory {
    calls: Arc<AtomicUsize>,
    factory_entered: Arc<Notify>,
    factory_release: Arc<Notify>,
    turn_entered: Arc<Notify>,
    turn_release: Arc<Notify>,
}

#[async_trait]
impl SessionFactory for ConcurrentHydrationFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.factory_entered.notify_one();
        self.factory_release.notified().await;
        let cwd = req.cwd.expect("hydrated cwd");
        let wire: Arc<dyn Wire> = Arc::new(EnqueueGatedWire {
            calls: AtomicUsize::new(0),
            first_entered: Arc::clone(&self.turn_entered),
            first_release: Arc::clone(&self.turn_release),
        });
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    }
}

struct SlowHydrationFactory {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    shutdown_called: Arc<AtomicBool>,
}

#[async_trait]
impl SessionFactory for SlowHydrationFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        self.entered.notify_one();
        self.release.notified().await;
        let cwd = req.cwd.expect("hydrated cwd");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("never")]));
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        let flag = Arc::clone(&self.shutdown_called);
        Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
            flag.store(true, Ordering::SeqCst);
        }))
    }
}

fn message_text(msg: &ox_core::message::Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ox_core::message::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>()
}

struct EnqueueGatedWire {
    calls: AtomicUsize,
    first_entered: Arc<Notify>,
    first_release: Arc<Notify>,
}

#[async_trait]
impl Wire for EnqueueGatedWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        let entered = Arc::clone(&self.first_entered);
        let release = Arc::clone(&self.first_release);
        let text = if call == 0 {
            "woke-turn"
        } else {
            "steered-turn"
        };
        let first = futures_util::stream::once(async move {
            if call == 0 {
                entered.notify_one();
                release.notified().await;
            }
            Ok(ResponseEvent::TextDelta(text.to_owned()))
        });
        let done = futures_util::stream::iter(vec![Ok(ResponseEvent::Done(StopReason::EndTurn))]);
        Ok(Box::pin(first.chain(done)))
    }
}

fn enqueue_test_factory(
    workdir: PathBuf,
    first_entered: Arc<Notify>,
    first_release: Arc<Notify>,
) -> Arc<dyn SessionFactory> {
    Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
        let wire: Arc<dyn Wire> = Arc::new(EnqueueGatedWire {
            calls: AtomicUsize::new(0),
            first_entered: Arc::clone(&first_entered),
            first_release: Arc::clone(&first_release),
        });
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    }))
}

async fn wait_for_broadcast_texts(
    reader: &mut BufReader<tokio::io::DuplexStream>,
    expected: &[&str],
) {
    let mut seen = vec![false; expected.len()];
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    while !seen.iter().all(|flag| *flag) {
        tokio::select! {
            frame = read_test_frame(reader) => {
                if let Some(text) = frame["params"]["update"]["content"]["text"].as_str() {
                    for (idx, needle) in expected.iter().enumerate() {
                        if text.contains(needle) {
                            seen[idx] = true;
                        }
                    }
                }
            }
            () = &mut deadline => {
                panic!("timed out waiting for broadcast turn updates (expected={expected:?}, seen={seen:?})");
            }
        }
    }
}

#[tokio::test]
async fn session_shutdown_runs_when_lease_acquisition_fails() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open store"),
    ));
    // Obstruct the lease directory with a regular file so SessionLeaseDir::acquire fails.
    let lease_dir = SessionLeaseDir::for_db(&db_path);
    std::fs::write(lease_dir.dir(), b"not a directory").expect("obstruct lease dir");

    let shutdown_called = Arc::new(AtomicBool::new(false));
    let shutdown_flag = Arc::clone(&shutdown_called);
    let workdir = dir.path().to_path_buf();
    let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
        let flag = Arc::clone(&shutdown_flag);
        let agent = AgentTestBuilder::new(cwd)
            .wire(Arc::new(ScriptedWire::new(vec![])))
            .build();
        Ok(AcpSession::new(agent).with_on_shutdown(move || async move {
            flag.store(true, Ordering::Release);
        }))
    }));

    let mut config = SessionHostConfig::stdio(1024 * 1024);
    config.session_store = Some(store);
    let host = SessionHost::new(config, factory);
    let (mut writer, mut reader, conn_task) = spawn_test_connection(&host, None);

    write_test_rpc(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    _ = read_test_frame(&mut reader).await;

    write_test_rpc(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    )
    .await;
    let resp = read_test_frame(&mut reader).await;
    assert_eq!(resp["id"], 2);
    assert!(
        resp["error"].is_object(),
        "obstructed lease dir must return an RPC error: {resp}"
    );
    assert!(
        shutdown_called.load(Ordering::Acquire),
        "on_shutdown must run when lease acquisition fails"
    );

    drop(writer);
    conn_task.await.expect("join").expect("ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn late_attaching_notices_client_receives_notice_updates() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().to_path_buf();
    let factory = Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
        let agent = AgentTestBuilder::new(cwd)
            .wire(Arc::new(ScriptedWire::new(vec![])))
            .build();
        Ok(AcpSession::new(agent))
    }));

    let config = SessionHostConfig::daemon(1024 * 1024);
    let host = SessionHost::new(config, factory);

    // Client 1 creates the session with `session.notices = false`.
    let (mut w1, mut r1, conn1) = spawn_test_connection(&host, None);
    write_test_rpc(
        &mut w1,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientCapabilities": {
                    "_meta": { "session": { "notices": false } }
                }
            }
        }),
    )
    .await;
    _ = read_test_frame(&mut r1).await;

    write_test_rpc(
        &mut w1,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    )
    .await;
    let new_resp = read_test_frame(&mut r1).await;
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    // Drain initial `available_commands_update`.
    _ = read_test_frame(&mut r1).await;

    // Client 2 attaches later with `session.notices = true`.
    let (c2_writer, mut c2_rx, _c2_closed) = OutboundWriter::channel();
    let c2_rpc = Arc::new(PendingClientRpcRegistry::new());
    let c2_caps = AcpClientCapabilities {
        session: ClientSessionCapabilities {
            notices: true,
            ..ClientSessionCapabilities::default()
        },
        ..AcpClientCapabilities::default()
    };
    host.attach_client(AttachClientArgs {
        client_id: 99,
        session_id: &session_id,
        mode: AttachMode::Observer,
        replay: ReplayMode::None,
        writer: &c2_writer,
        caps: c2_caps,
        client_rpc: &c2_rpc,
    })
    .await
    .expect("attach client 2");

    // Publish a plugin notice: worker must query attached capabilities dynamically and emit it.
    host.publish_plugin_notice(
        Some(std::slice::from_ref(&session_id)),
        &PluginNoticeEvent {
            plugin_name: "demo".to_owned(),
            params: ox_protocol::plugin::HostNoticeParams {
                key: "status".to_owned(),
                severity: ox_core::plugin::PluginNoticeSeverity::Info,
                message: Some("late notice".to_owned()),
                session_id: Some(session_id.clone()),
                started_at_ms: None,
            },
        },
    );

    let raw = tokio::time::timeout(Duration::from_secs(2), c2_rx.recv())
        .await
        .expect("client 2 receives notice before timeout")
        .expect("notice frame");
    let frame: Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(frame["params"]["update"]["sessionUpdate"], "notice");
    assert_eq!(frame["params"]["update"]["message"], "late notice");

    drop(w1);
    conn1.await.expect("join").expect("ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn session_close_if_last_client_detaches_multi_client_and_closes_when_last() {
    let dir = TempDir::new().expect("tempdir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        simple_factory(dir.path().to_path_buf()),
    );

    let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
    let (mut c2_w, mut c2_r, c2_task) =
        spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

    let created = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let attached = send_test_rpc(
        &mut c2_w,
        &mut c2_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "test/attach_interactive",
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    assert!(attached.get("result").is_some());
    assert_eq!(host.live_session_count(), 1);
    assert_eq!(host.list_live_sessions(None)[0].attached_clients, 2);

    // Client 1 closes with `ifLastClient: true`: detaches only, leaving session live for c2.
    let close1 = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": SESSION_CLOSE_METHOD,
            "params": { "sessionId": session_id, "ifLastClient": true }
        }),
    )
    .await;
    let res1: SessionCloseResult =
        serde_json::from_value(close1["result"].clone()).expect("decode close1");
    assert_eq!(
        res1,
        SessionCloseResult {
            closed: false,
            detached: true,
            remaining_clients: 1,
        }
    );
    assert_eq!(host.live_session_count(), 1);
    assert_eq!(host.list_live_sessions(None)[0].attached_clients, 1);

    // Client 2 is now the last attached client: `ifLastClient: true` closes the session.
    let close2 = send_test_rpc(
        &mut c2_w,
        &mut c2_r,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": SESSION_CLOSE_METHOD,
            "params": { "sessionId": session_id, "ifLastClient": true }
        }),
    )
    .await;
    let res2: SessionCloseResult =
        serde_json::from_value(close2["result"].clone()).expect("decode close2");
    assert_eq!(
        res2,
        SessionCloseResult {
            closed: true,
            detached: false,
            remaining_clients: 0,
        }
    );
    assert_eq!(host.live_session_count(), 0);

    drop(c1_w);
    drop(c2_w);
    c1_task.await.expect("c1 join").expect("c1 ok");
    c2_task.await.expect("c2 join").expect("c2 ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn session_close_without_if_last_client_closes_unconditionally() {
    let dir = TempDir::new().expect("tempdir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        simple_factory(dir.path().to_path_buf()),
    );

    let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
    let (mut c2_w, mut c2_r, c2_task) =
        spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

    let created = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let attached = send_test_rpc(
        &mut c2_w,
        &mut c2_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "test/attach_interactive",
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    assert!(attached.get("result").is_some());

    let close = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": SESSION_CLOSE_METHOD,
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    let res: SessionCloseResult =
        serde_json::from_value(close["result"].clone()).expect("decode close");
    assert_eq!(
        res,
        SessionCloseResult {
            closed: true,
            detached: false,
            remaining_clients: 0,
        }
    );
    assert_eq!(host.live_session_count(), 0);

    drop(c1_w);
    drop(c2_w);
    c1_task.await.expect("c1 join").expect("c1 ok");
    c2_task.await.expect("c2 join").expect("c2 ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn session_inject_context_persists_replays_and_feeds_next_prompt() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
    ));
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("explained")]));
    let host = scripted_wire_host(&dir, &store, &wire);
    let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);

    let init = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        rpc_req(1, "initialize", &json!({ "protocolVersion": 1 })),
    )
    .await;
    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"]["injectContext"],
        json!(true)
    );

    let cwd = dir.path().display().to_string();
    let created = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        rpc_req(2, "session/new", &json!({ "cwd": cwd })),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let empty_err = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        rpc_req(
            3,
            SESSION_INJECT_CONTEXT_METHOD,
            &json!({ "sessionId": session_id, "content": "  \n\t " }),
        ),
    )
    .await;
    assert_eq!(empty_err["error"]["code"], INVALID_PARAMS);

    let injected_text = indoc! {"
        $ echo hi
        (exit 0)
        hi"
    };
    let resp = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        rpc_req(
            4,
            SESSION_INJECT_CONTEXT_METHOD,
            &json!({ "sessionId": session_id, "content": injected_text }),
        ),
    )
    .await;
    let result: SessionInjectContextResult =
        serde_json::from_value(resp["result"].clone()).expect("decode inject result");
    assert_eq!(result, SessionInjectContextResult { message_count: 1 });
    assert_session_title(&store, &session_id, super::DEFAULT_ACP_SESSION_TITLE);
    assert_eq!(host.list_live_sessions(None)[0].title, None);

    assert_snapshot_replays_user_message(&host, &session_id, injected_text).await;

    let prompt_resp = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        rpc_req(
            5,
            "session/prompt",
            &json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "explain this" }]
            }),
        ),
    )
    .await;
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![
            ox_core::message::Message::user(injected_text),
            ox_core::message::Message::user("explain this"),
        ]
    );
    let persisted = lock_unpoisoned(&store)
        .load_hydrated_active_messages(&session_id)
        .expect("load persisted");
    assert_eq!(
        persisted,
        vec![
            ox_core::message::Message::user(injected_text),
            ox_core::message::Message::user("explain this"),
            ox_core::message::Message::assistant("explained"),
        ]
    );
    assert_session_title(&store, &session_id, "explain this");

    drop(c1_w);
    c1_task.await.expect("c1 join").expect("c1 ok");
    host.shutdown_all(false).await;
}

fn scripted_wire_host(
    dir: &TempDir,
    store: &Arc<Mutex<SessionStore>>,
    wire: &Arc<ScriptedWire>,
) -> Arc<SessionHost> {
    let wire_for_factory = Arc::clone(wire);
    let workdir = dir.path().to_path_buf();
    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(store));
    SessionHost::new(
        cfg,
        Arc::new(ClosureSessionFactory(move |_req| {
            let agent = AgentTestBuilder::new(workdir.clone())
                .wire(Arc::clone(&wire_for_factory) as Arc<dyn Wire>)
                .build();
            Ok(AcpSession::new(agent))
        })),
    )
}

fn rpc_req(id: u64, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn assert_session_title(store: &Mutex<SessionStore>, session_id: &str, expected: &str) {
    let title = lock_unpoisoned(store)
        .get_session(session_id)
        .expect("get session")
        .expect("session record")
        .title;
    assert_eq!(title, expected);
}

async fn assert_snapshot_replays_user_message(
    host: &SessionHost,
    session_id: &str,
    expected_text: &str,
) {
    let (writer, mut rx, _closed) = OutboundWriter::channel();
    let rpc = Arc::new(PendingClientRpcRegistry::new());
    let outcome = host
        .attach_client(AttachClientArgs {
            client_id: 99,
            session_id,
            mode: AttachMode::Observer,
            replay: ReplayMode::Snapshot,
            writer: &writer,
            caps: AcpClientCapabilities::default(),
            client_rpc: &rpc,
        })
        .await
        .expect("snapshot attach");
    assert_eq!(outcome.replayed_from, "snapshot");
    let raw = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("replay frame timeout")
        .expect("replay frame");
    let frame: Value = serde_json::from_str(&raw).expect("parse replay frame");
    assert_eq!(
        frame["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(frame["params"]["update"]["content"]["text"], expected_text);
}

#[tokio::test]
async fn session_inject_context_rejects_while_turn_is_running() {
    struct BlockingWire {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl Wire for BlockingWire {
        async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let stream = futures_util::stream::once(async move {
                started.notify_one();
                release.notified().await;
                Ok(ResponseEvent::Done(StopReason::EndTurn))
            });
            Ok(Box::pin(stream))
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let wire_started = Arc::clone(&started);
    let wire_release = Arc::clone(&release);
    let workdir = dir.path().to_path_buf();

    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        Arc::new(ClosureSessionFactory(move |_req| {
            let wire = Arc::new(BlockingWire {
                started: Arc::clone(&wire_started),
                release: Arc::clone(&wire_release),
            });
            let agent = AgentTestBuilder::new(workdir.clone()).wire(wire).build();
            Ok(AcpSession::new(agent))
        })),
    );

    let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
    let created = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": dir.path().display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    write_test_rpc(
        &mut c1_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "hold turn" }]
            }
        }),
    )
    .await;
    started.notified().await;

    let busy_err = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": SESSION_INJECT_CONTEXT_METHOD,
            "params": { "sessionId": session_id, "content": "while busy" }
        }),
    )
    .await;
    assert_eq!(busy_err["error"]["code"], INVALID_REQUEST);
    assert_eq!(
        busy_err["error"]["message"],
        "cannot inject context while a turn is running"
    );

    release.notify_one();
    loop {
        let frame = read_test_frame(&mut c1_r).await;
        if frame.get("id") == Some(&json!(2)) {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }

    drop(c1_w);
    c1_task.await.expect("c1 join").expect("c1 ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn invoke_plugin_command_forwards_render_context_privately_for_interactive_and_observer() {
    let dir = TempDir::new().expect("tempdir");
    let (plugin, captured) = spawn_stats_view_plugin().await;
    let host = build_stats_plugin_host(dir.path().to_path_buf(), Arc::clone(&plugin), None);

    let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
    let (mut obs_w, mut obs_r, obs_task) =
        spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

    let session_id =
        open_session_with_observer(dir.path(), &mut c1_w, &mut c1_r, &mut obs_w, &mut obs_r).await;

    let render_c1 = json!({ "width": 100, "height": 28 });
    let result1 = invoke_stats_rpc(&mut c1_w, &mut c1_r, &session_id, "week", &render_c1).await;
    assert_eq!(result1.mode, PluginCommandOutputMode::Markdown);
    assert_eq!(result1.content, "# Stats");
    assert_eq!(result1.description.as_deref(), Some("Usage Stats"));
    assert_eq!(result1.view.as_ref().expect("view")["title"], "Stats");
    assert!(!result1.manifest_refreshed);

    // Observer can invoke `_session/invoke_plugin_command` privately, and the very next frame on
    // `obs_r` must be its own response (proving c1's call emitted zero broadcasts).
    let render_obs = json!({ "width": 80, "height": 20 });
    write_test_rpc(
        &mut obs_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            "params": {
                "sessionId": session_id,
                "plugin": "ox-plugin-stats",
                "command": "/stats",
                "args": "day",
                "render": render_obs,
            }
        }),
    )
    .await;
    let first_obs_frame = read_test_frame(&mut obs_r).await;
    assert_eq!(
        first_obs_frame["id"], 2,
        "expected direct observer response with no prior broadcast, got {first_obs_frame}"
    );
    let result_obs: SessionInvokePluginCommandResult =
        serde_json::from_value(first_obs_frame["result"].clone()).expect("decode observer result");
    assert_eq!(result_obs.description.as_deref(), Some("Usage Stats"));
    assert_eq!(result_obs.view.as_ref().expect("view")["title"], "Stats");

    let calls = lock_unpoisoned(&captured).clone();
    assert_eq!(
        calls,
        vec![
            ("week".to_owned(), Some(render_c1)),
            ("day".to_owned(), Some(render_obs)),
        ]
    );

    drop(c1_w);
    drop(obs_w);
    c1_task.await.expect("c1 join").expect("c1 ok");
    obs_task.await.expect("obs join").expect("obs ok");
    host.shutdown_all(false).await;
    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn invoke_plugin_command_handles_validation_errors_manifest_refresh_and_observer_cancel() {
    let dir = TempDir::new().expect("tempdir");
    let started_slow = Arc::new(Notify::new());
    let release_slow = Arc::new(Notify::new());
    let (plugin, _) = spawn_stats_view_plugin_with_hooks(
        Some(Arc::clone(&started_slow)),
        Some(Arc::clone(&release_slow)),
    )
    .await;
    let refreshed_count = Arc::new(AtomicUsize::new(0));
    let host = build_stats_plugin_host(
        dir.path().to_path_buf(),
        Arc::clone(&plugin),
        Some(Arc::clone(&refreshed_count)),
    );
    let (mut c1_w, mut c1_r, c1_task) = spawn_test_connection(&host, None);
    let (mut obs_w, mut obs_r, obs_task) =
        spawn_test_connection(&host, Some(Arc::new(TestAttachHandler)));

    let session_id =
        open_session_with_observer(dir.path(), &mut c1_w, &mut c1_r, &mut obs_w, &mut obs_r).await;

    assert_invoke_plugin_validation_and_error(&mut c1_w, &mut c1_r, &session_id).await;

    // Manifest refresh triggers RefreshPluginManifest and broadcasts available_commands_update
    // before the RPC response is sent.
    write_test_rpc(
        &mut c1_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            "params": {
                "sessionId": session_id,
                "plugin": "ox-plugin-stats",
                "command": "stats",
                "args": "refresh",
                "render": Value::Null,
            }
        }),
    )
    .await;
    let update = read_test_frame(&mut c1_r).await;
    assert_eq!(
        update["params"]["update"]["sessionUpdate"],
        "available_commands_update"
    );
    let refresh_resp = read_test_frame(&mut c1_r).await;
    assert_eq!(refresh_resp["id"], 2);
    let refresh: SessionInvokePluginCommandResult =
        serde_json::from_value(refresh_resp["result"].clone()).expect("decode refresh result");
    assert!(refresh.manifest_refreshed);
    assert_eq!(refreshed_count.load(Ordering::Acquire), 1);

    // Observer `$/cancel_request` cancels its own in-flight plugin command.
    write_test_rpc(
        &mut obs_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            "params": {
                "sessionId": session_id,
                "plugin": "ox-plugin-stats",
                "command": "stats",
                "args": "slow"
            }
        }),
    )
    .await;
    started_slow.notified().await;
    write_test_rpc(
        &mut obs_w,
        &json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": 42 }
        }),
    )
    .await;
    let cancel_resp = loop {
        let frame = read_test_frame(&mut obs_r).await;
        if frame.get("id") == Some(&json!(42)) {
            break frame;
        }
    };
    assert!(
        cancel_resp["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("cancelled")),
        "expected cancellation error, got {cancel_resp}"
    );
    release_slow.notify_one();

    drop(c1_w);
    drop(obs_w);
    c1_task.await.expect("c1 join").expect("c1 ok");
    obs_task.await.expect("obs join").expect("obs ok");
    host.shutdown_all(false).await;
    _ = plugin.shutdown().await;
}

fn build_stats_plugin_host(
    workdir: PathBuf,
    plugin: Arc<PluginClient>,
    refreshed_count: Option<Arc<AtomicUsize>>,
) -> Arc<SessionHost> {
    SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let mut agent = AgentTestBuilder::new(req.cwd.unwrap_or_else(|| workdir.clone()))
                .wire(Arc::new(ScriptedWire::from_turns([])))
                .build();
            agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
                Arc::clone(&plugin),
            ]))));
            let mut session = AcpSession::new(agent);
            if let Some(ref counter) = refreshed_count {
                let refreshed = Arc::clone(counter);
                session = session.with_on_plugin_manifest_refresh(move |_, name, _| {
                    if name == "ox-plugin-stats" {
                        refreshed.fetch_add(1, Ordering::AcqRel);
                    }
                });
            }
            Ok(session)
        })),
    )
}

async fn open_session_with_observer(
    cwd: &Path,
    c1_w: &mut tokio::io::DuplexStream,
    c1_r: &mut BufReader<tokio::io::DuplexStream>,
    obs_w: &mut tokio::io::DuplexStream,
    obs_r: &mut BufReader<tokio::io::DuplexStream>,
) -> String {
    let created = send_test_rpc(
        c1_w,
        c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": cwd.display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    _ = read_test_frame(c1_r).await;
    _ = send_test_rpc(
        obs_w,
        obs_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "test/attach_observer",
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    session_id
}

async fn assert_invoke_plugin_validation_and_error(
    writer: &mut tokio::io::DuplexStream,
    reader: &mut BufReader<tokio::io::DuplexStream>,
    session_id: &str,
) {
    for (bad_plugin, bad_cmd, expected_substr) in [
        ("   ", "stats", "plugin name must not be empty"),
        ("ox-plugin-stats", " / ", "command name must not be empty"),
    ] {
        let err_resp = send_test_rpc(
            writer,
            reader,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                "params": { "sessionId": session_id, "plugin": bad_plugin, "command": bad_cmd }
            }),
        )
        .await;
        let msg = err_resp["error"]["message"].as_str().unwrap_or("");
        assert!(msg.contains(expected_substr), "got {err_resp}");
    }
    let fail_resp = send_test_rpc(
        writer,
        reader,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            "params": {
                "sessionId": session_id,
                "plugin": "ox-plugin-stats",
                "command": "stats",
                "args": "fail"
            }
        }),
    )
    .await;
    assert!(
        fail_resp["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("plugin boom")),
        "got {fail_resp}"
    );
}

async fn invoke_stats_rpc(
    writer: &mut tokio::io::DuplexStream,
    reader: &mut BufReader<tokio::io::DuplexStream>,
    session_id: &str,
    args: &str,
    render_ctx: &Value,
) -> SessionInvokePluginCommandResult {
    let resp = send_test_rpc(
        writer,
        reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            "params": {
                "sessionId": session_id,
                "plugin": "ox-plugin-stats",
                "command": "stats",
                "args": args,
                "render": render_ctx,
            }
        }),
    )
    .await;
    serde_json::from_value(resp["result"].clone()).expect("decode invoke result")
}

async fn spawn_stats_view_plugin() -> (Arc<PluginClient>, Arc<Mutex<Vec<(String, Option<Value>)>>>)
{
    spawn_stats_view_plugin_with_hooks(None, None).await
}

async fn spawn_stats_view_plugin_with_hooks(
    started_slow: Option<Arc<Notify>>,
    release_slow: Option<Arc<Notify>>,
) -> (Arc<PluginClient>, Arc<Mutex<Vec<(String, Option<Value>)>>>) {
    let captured = Arc::new(Mutex::new(Vec::<(String, Option<Value>)>::new()));
    let captured_plugin = Arc::clone(&captured);

    let mut manifest = PluginManifest::new("ox-plugin-stats", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "stats".to_owned(),
        description: "Show usage stats".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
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
                let started_slow = started_slow.clone();
                let release_slow = release_slow.clone();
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
                                    serde_json::to_value(&manifest_init)
                                        .expect("serialize manifest"),
                                )
                                .await;
                            }
                            "command/invoke" => {
                                handle_stats_view_invoke(
                                    &mut peer,
                                    &id,
                                    &msg,
                                    &manifest_init,
                                    &captured_plugin,
                                    started_slow.as_ref(),
                                    release_slow.as_ref(),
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
    (plugin, captured)
}

async fn handle_stats_view_invoke(
    peer: &mut ox_core::test_support::PluginPeer,
    id: &Value,
    msg: &Value,
    manifest: &PluginManifest,
    captured: &Mutex<Vec<(String, Option<Value>)>>,
    started_slow: Option<&Arc<Notify>>,
    release_slow: Option<&Arc<Notify>>,
) {
    let args = msg["params"]["args"].as_str().unwrap_or("").to_owned();
    let render = msg["params"]["context"].get("render").cloned();
    lock_unpoisoned(captured).push((args.clone(), render.clone()));
    match args.as_str() {
        "fail" => {
            peer.respond_err(id, &RpcError::new(-32000, "plugin boom"))
                .await;
        }
        "refresh" => {
            peer.respond_ok(
                id,
                json!({
                    "mode": "system",
                    "content": "Refreshed",
                    "manifest": manifest,
                }),
            )
            .await;
        }
        "slow" => {
            if let Some(notify) = started_slow {
                notify.notify_one();
            }
            if let Some(gate) = release_slow {
                gate.notified().await;
            }
            peer.respond_ok(id, json!({ "mode": "system", "content": "late" }))
                .await;
        }
        _ => {
            peer.respond_ok(
                id,
                json!({
                    "mode": "markdown",
                    "content": "# Stats",
                    "description": "Usage Stats",
                    "view": {
                        "title": "Stats",
                        "tabs": [{
                            "id": "overview",
                            "label": "Overview",
                            "lines": [format!("render={render:?}")]
                        }]
                    }
                }),
            )
            .await;
        }
    }
}

struct ClosureSessionFactory<F>(F);

#[async_trait]
impl<F> SessionFactory for ClosureSessionFactory<F>
where
    F: Fn(AcpSessionRequest) -> Result<AcpSession> + Send + Sync + 'static,
{
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        (self.0)(req)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn session_list_does_not_block_current_thread_runtime_while_store_mutex_is_held() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    lock_unpoisoned(&store)
        .create_session(
            "listed-1",
            "Listed",
            TEST_MODEL,
            &dir.path().to_string_lossy(),
        )
        .expect("seed session");

    let mut cfg = SessionHostConfig::stdio(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(cfg, simple_factory(dir.path().to_path_buf()));

    let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);
    let init = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        }),
    )
    .await;
    assert!(init.get("result").is_some());

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let held_store = Arc::clone(&store);
    let blocker = std::thread::spawn(move || {
        let _guard = lock_unpoisoned(&held_store);
        locked_tx.send(()).expect("signal store locked");
        release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wait for release");
    });
    locked_rx.recv().expect("store mutex locked");

    write_test_rpc(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/list",
            "params": {}
        }),
    )
    .await;

    let (sibling_tx, sibling_rx) = tokio::sync::oneshot::channel();
    let sibling = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        _ = sibling_tx.send(());
    });

    tokio::time::timeout(Duration::from_secs(2), sibling_rx)
        .await
        .expect("sibling task must complete while store mutex is held")
        .expect("sibling task sent completion");
    sibling.await.expect("join sibling task");

    release_tx.send(()).expect("release store mutex");
    blocker.join().expect("join blocker thread");

    let listed = tokio::time::timeout(Duration::from_secs(2), read_test_frame(&mut reader))
        .await
        .expect("session/list must complete after store mutex is released");
    assert_eq!(listed["id"], json!(2));
    let sessions = listed["result"]["sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["sessionId"], json!("listed-1"));

    drop(writer);
    drop(reader);
    host_task.await.expect("join host task").expect("host ok");
}

#[tokio::test]
async fn session_steering_validates_actions_and_rejects_idle_session() {
    let dir = TempDir::new().expect("tempdir");
    let host = SessionHost::new(
        SessionHostConfig::stdio(1024 * 1024),
        simple_factory(dir.path().to_path_buf()),
    );
    let (mut writer, mut reader, host_task) = spawn_test_connection(&host, None);

    let _init = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    let new_resp = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    )
    .await;
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let unknown_action = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": SESSION_STEERING_METHOD,
            "params": { "sessionId": session_id, "action": "bogus" }
        }),
    )
    .await;
    assert_eq!(unknown_action["error"]["code"], json!(INVALID_PARAMS));

    let missing_prompt = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": SESSION_STEERING_METHOD,
            "params": { "sessionId": session_id, "action": "enqueue" }
        }),
    )
    .await;
    assert_eq!(missing_prompt["error"]["code"], json!(INVALID_PARAMS));

    let idle_pop = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": SESSION_STEERING_METHOD,
            "params": { "sessionId": session_id, "action": "pop_last" }
        }),
    )
    .await;
    assert_eq!(idle_pop["error"]["code"], json!(INVALID_REQUEST));

    let idle_promote = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": SESSION_STEERING_METHOD,
            "params": { "sessionId": session_id, "action": "promote" }
        }),
    )
    .await;
    assert_eq!(idle_promote["error"]["code"], json!(INVALID_REQUEST));

    drop(writer);
    drop(reader);
    host_task.await.expect("join host task").expect("host ok");
}

#[tokio::test]
async fn daemon_idle_root_session_wakes_on_mailbox_notification_and_persists_turn() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let mailbox = Arc::new(AgentMailbox::new());
    let (initial_tx, _initial_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, initial_tx);

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn("handled background result"),
        text_turn("handled plain peer mail"),
    ]));
    // A blocking `UserPromptSubmit` hook proves `PeerMail` propagates `SteeringOrigin::PeerMail`
    // even for plain peer messages without `BackgroundNotifications` metadata.
    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(Arc::clone(&store));
    let host = SessionHost::new(
        cfg,
        mailbox_team_factory(
            dir.path().to_path_buf(),
            wire,
            Arc::clone(&mailbox),
            Some(blocking_user_prompt_submit_hooks()),
        ),
    );
    let (writer, mut reader, host_task, session_id) =
        open_initialized_daemon_session(&host, dir.path()).await;

    let notification = BackgroundNotification::Subagent(SubagentNotification {
        agent_name: "worker-1".to_owned(),
        description: "scan".to_owned(),
        status: SubagentNotificationStatus::Completed,
        summary: "worker finished".to_owned(),
        detail: "full details".to_owned(),
    });
    _ = mailbox
        .send_background_notification("worker-1", ROOT_PEER_ID, "worker finished", notification)
        .expect("send background notification");

    let updates = read_updates_through_turn_complete(&mut reader).await;
    let user_chunk = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "user_message_chunk")
        .expect("user_message_chunk broadcast for mailbox turn");
    assert_eq!(
        user_chunk["display"]["kind"],
        json!("background_notifications")
    );
    assert!(
        user_chunk["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("worker finished")),
        "unexpected mailbox user_message_chunk: {user_chunk}"
    );
    assert!(updates.iter().any(|u| {
        u["sessionUpdate"] == "agent_message_chunk"
            && u["content"]["text"] == json!("handled background result")
    }));
    assert_eq!(
        updates.last().map(|u| &u["sessionUpdate"]),
        Some(&json!("turn_complete"))
    );
    assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), Vec::new());

    // Plain peer mail without `BackgroundNotifications` must also bypass `UserPromptSubmit` hooks
    // and preserve the default untitled session state.
    _ = mailbox
        .send("worker-2", ROOT_PEER_ID, "plain peer ping")
        .expect("send plain peer mail");
    let plain_updates = read_updates_through_turn_complete(&mut reader).await;
    assert!(plain_updates.iter().any(|u| {
        u["sessionUpdate"] == "agent_message_chunk"
            && u["content"]["text"] == json!("handled plain peer mail")
    }));

    assert_eq!(host.list_live_sessions(None)[0].title, None);
    let record = lock_unpoisoned(&store)
        .get_session(&session_id)
        .expect("get session")
        .expect("session record");
    assert_eq!(record.title, super::DEFAULT_ACP_SESSION_TITLE);

    let persisted = lock_unpoisoned(&store)
        .load_hydrated_active_messages(&session_id)
        .expect("load persisted messages");
    assert_eq!(persisted.len(), 4);
    assert!(matches!(
        persisted[0].content.first(),
        Some(ContentBlock::Text { text, .. }) if text.contains("worker finished")
    ));
    assert!(matches!(
        persisted[0].display_metadata(),
        Some(MessageDisplay::BackgroundNotifications { .. })
    ));
    assert_eq!(
        persisted[1],
        Message::assistant("handled background result")
    );
    assert_eq!(persisted[3], Message::assistant("handled plain peer mail"));

    drop(writer);
    drop(reader);
    host_task.await.expect("join host task").expect("host ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn daemon_mailbox_notification_during_close_exits_without_spurious_turn() {
    struct GatedWire {
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
    }

    #[async_trait]
    impl Wire for GatedWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            Ok(Box::pin(futures_util::stream::pending()))
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let wire_calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let mailbox = Arc::new(AgentMailbox::new());
    let (initial_tx, _initial_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, initial_tx);

    let wire: Arc<dyn Wire> = Arc::new(GatedWire {
        calls: Arc::clone(&wire_calls),
        started: Arc::clone(&started),
    });
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        mailbox_team_factory(dir.path().to_path_buf(), wire, Arc::clone(&mailbox), None),
    );
    let (mut writer, mut reader, host_task, session_id) =
        open_initialized_daemon_session(&host, dir.path()).await;

    write_test_rpc(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "hold open" }]
            }
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first turn should start");

    _ = mailbox
        .send("worker-1", ROOT_PEER_ID, "concurrent mail during close")
        .expect("deliver concurrent mail");
    write_test_rpc(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": SESSION_CLOSE_METHOD,
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frame = read_test_frame(&mut reader).await;
            if frame.get("id") == Some(&json!(4)) {
                return frame;
            }
        }
    })
    .await
    .expect("session/close response");
    assert_eq!(closed["result"]["closed"], json!(true));
    assert!(
        mailbox
            .send("worker-1", ROOT_PEER_ID, "late mail after close")
            .is_err()
    );
    assert_eq!(wire_calls.load(Ordering::SeqCst), 1);
    assert_eq!(host.live_session_count(), 0);

    drop(writer);
    drop(reader);
    host_task.await.expect("join host task").expect("host ok");
}

#[tokio::test]
async fn live_session_resume_and_post_refresh_snapshot_attach_emit_latest_commands() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let refreshed = Arc::new(AtomicBool::new(false));
    let (plugin, factory) =
        dynamic_command_plugin_factory(dir.path().to_path_buf(), Arc::clone(&refreshed)).await;

    let mut cfg = SessionHostConfig::daemon(1024 * 1024);
    cfg.session_store = Some(store);
    let host = SessionHost::new(cfg, factory);
    let cwd_str = dir.path().display().to_string();

    let (w1, mut r1, t1, session_id) = open_initialized_daemon_session(&host, dir.path()).await;

    let (mut w2, mut r2, t2) = spawn_test_connection(&host, None);
    _ = send_test_rpc(
        &mut w2,
        &mut r2,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    let resumed = send_test_rpc(
        &mut w2,
        &mut r2,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/resume",
            "params": { "sessionId": session_id, "cwd": cwd_str }
        }),
    )
    .await;
    assert!(resumed.get("result").is_some(), "resume failed: {resumed}");
    let resume_cmds = read_available_commands_update(&mut r2).await;
    assert!(
        resume_cmds.iter().any(|name| name == "demo:ping"),
        "expected demo:ping on live session/resume: {resume_cmds:?}"
    );

    refreshed.store(true, Ordering::Release);
    host.refresh_all_commands();
    let refreshed_cmds = read_available_commands_update(&mut r1).await;
    assert!(
        refreshed_cmds.iter().any(|name| name == "demo:pong"),
        "expected demo:pong after refresh_all_commands: {refreshed_cmds:?}"
    );

    let (mut w3, mut r3, t3) = spawn_test_connection(&host, None);
    _ = send_test_rpc(
        &mut w3,
        &mut r3,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    write_test_rpc(
        &mut w3,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/load",
            "params": { "sessionId": session_id, "cwd": cwd_str }
        }),
    )
    .await;
    let load_cmds = read_available_commands_update(&mut r3).await;
    assert!(
        load_cmds.iter().any(|name| name == "demo:pong"),
        "expected refreshed demo:pong on snapshot attach: {load_cmds:?}"
    );
    assert!(
        !load_cmds.iter().any(|name| name == "demo:ping"),
        "stale demo:ping must not remain after refresh: {load_cmds:?}"
    );

    drop((w1, r1, w2, r2, w3, r3));
    t1.await.expect("join t1").expect("t1 ok");
    t2.await.expect("join t2").expect("t2 ok");
    t3.await.expect("join t3").expect("t3 ok");
    host.shutdown_all(false).await;
    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn session_fork_respects_non_head_fork_point() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session(
                "s-src",
                "src",
                TEST_MODEL,
                &dir.path().display().to_string(),
            )
            .expect("create session");
        for msg in [
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
            Message::assistant("reply 1"),
        ] {
            _ = guard.append_message("s-src", &msg).expect("append message");
        }
    }

    let mut config = SessionHostConfig::daemon(1024 * 1024);
    config.session_store = Some(Arc::clone(&store));
    let workdir = dir.path().to_path_buf();
    let host = SessionHost::new(
        config,
        Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
            let agent = AgentTestBuilder::new(cwd)
                .wire(Arc::new(ScriptedWire::from_turns([])))
                .build();
            Ok(AcpSession::new(agent))
        })),
    );

    let (mut client_w, mut client_r, task) = spawn_test_connection(&host, None);

    let fork_resp = send_test_rpc(
        &mut client_w,
        &mut client_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/fork",
            "params": {
                "sessionId": "s-src",
                "cwd": dir.path().display().to_string(),
                "forkPoint": { "kind": "activeUserTurn", "turnIndex": 0 }
            }
        }),
    )
    .await;
    let forked_id = fork_resp["result"]["sessionId"]
        .as_str()
        .expect("forked sessionId")
        .to_owned();

    let forked_msgs = store
        .lock()
        .expect("lock store")
        .load_active_messages(&forked_id)
        .expect("load forked messages");
    assert_eq!(
        forked_msgs,
        vec![Message::user("turn 0")],
        "fork at ActiveUserTurn(0) must copy up to and including turn 0 only"
    );

    let bad_resp = send_test_rpc(
        &mut client_w,
        &mut client_r,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/fork",
            "params": {
                "sessionId": "s-src",
                "cwd": dir.path().display().to_string(),
                "forkPoint": { "kind": "activeUserTurn", "turnIndex": 9 }
            }
        }),
    )
    .await;
    assert_eq!(
        bad_resp["error"]["code"],
        json!(-32602),
        "out-of-range forkPoint must return INVALID_PARAMS: {bad_resp}"
    );

    drop(client_w);
    task.await.expect("join").expect("serve ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn hosted_session_untrusted_tracks_effective_agent_trust() {
    let dir = TempDir::new().expect("tempdir");
    let cwd_str = dir.path().display().to_string();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
    {
        let guard = store.lock().expect("lock store");
        for sid in ["s-untrusted-ws", "s-trusted-ws"] {
            guard
                .create_session(sid, sid, TEST_MODEL, &cwd_str)
                .expect("create session");
        }
    }

    let mut config = SessionHostConfig::daemon(1024 * 1024);
    config.session_store = Some(Arc::clone(&store));
    let workdir = dir.path().to_path_buf();
    let host = SessionHost::new(
        config,
        Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
            let effective_trusted = req.session_id == "s-trusted-ws" && !req.untrusted;
            let agent = ox_core::agent::Agent::new(
                Arc::new(ScriptedWire::from_turns([])),
                Arc::new(ToolRegistry::new()),
                ox_core::tools::ToolContext::new(cwd).with_trusted(effective_trusted),
                ox_core::agent::AgentConfig::new(TEST_MODEL),
            );
            Ok(AcpSession::new(agent))
        })),
    );

    let resume_req = |id: u64, sid: &str, untrusted: bool| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/resume",
            "params": { "sessionId": sid, "cwd": cwd_str, "untrusted": untrusted }
        })
    };

    let (mut c1_w, mut c1_r, t1) = spawn_test_connection(&host, None);
    let r1 = send_test_rpc(&mut c1_w, &mut c1_r, resume_req(1, "s-untrusted-ws", false)).await;
    assert!(r1.get("error").is_none(), "resume untrusted ws: {r1}");
    let r2 = send_test_rpc(&mut c1_w, &mut c1_r, resume_req(2, "s-trusted-ws", false)).await;
    assert!(r2.get("error").is_none(), "resume trusted ws: {r2}");

    let (mut c2_w, mut c2_r, t2) = spawn_test_connection(&host, None);
    let ok_untrusted =
        send_test_rpc(&mut c2_w, &mut c2_r, resume_req(3, "s-untrusted-ws", true)).await;
    assert!(
        ok_untrusted.get("error").is_none(),
        "untrusted client must attach to effectively-untrusted live session: {ok_untrusted}"
    );
    let err_trusted =
        send_test_rpc(&mut c2_w, &mut c2_r, resume_req(4, "s-trusted-ws", true)).await;
    assert!(
        err_trusted["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("already running as trusted")),
        "untrusted client must be rejected for effectively-trusted live session: {err_trusted}"
    );

    drop(c1_w);
    drop(c2_w);
    t1.await.expect("join c1").expect("c1 ok");
    t2.await.expect("join c2").expect("c2 ok");
    host.shutdown_all(false).await;
}

#[tokio::test]
async fn live_session_resume_rejects_mismatched_cwd_and_allows_omitted_cwd() {
    let dir_a = TempDir::new().expect("dir_a");
    let dir_b = TempDir::new().expect("dir_b");
    let cwd_a = dir_a.path().display().to_string();
    let cwd_b = dir_b.path().display().to_string();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
    store
        .lock()
        .expect("lock store")
        .create_session("s-live-cwd", "live", TEST_MODEL, &cwd_a)
        .expect("create session");

    let mut config = SessionHostConfig::daemon(1024 * 1024);
    config.session_store = Some(Arc::clone(&store));
    let workdir = dir_a.path().to_path_buf();
    let host = SessionHost::new(config, simple_factory(workdir));

    let (mut c1_w, mut c1_r, t1) = spawn_test_connection(&host, None);
    let opened = send_test_rpc(
        &mut c1_w,
        &mut c1_r,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/resume",
            "params": { "sessionId": "s-live-cwd", "cwd": cwd_a }
        }),
    )
    .await;
    assert!(opened.get("error").is_none(), "initial resume: {opened}");

    let (mut c2_w, mut c2_r, t2) = spawn_test_connection(&host, None);
    let mismatch = send_test_rpc(
        &mut c2_w,
        &mut c2_r,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/resume",
            "params": { "sessionId": "s-live-cwd", "cwd": cwd_b }
        }),
    )
    .await;
    assert_eq!(mismatch["error"]["code"], json!(-32600));
    assert!(
        mismatch["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("already running in") && m.contains("does not match")),
        "mismatched cwd must be rejected: {mismatch}"
    );

    let omitted = send_test_rpc(
        &mut c2_w,
        &mut c2_r,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/resume",
            "params": { "sessionId": "s-live-cwd" }
        }),
    )
    .await;
    assert!(
        omitted.get("error").is_none(),
        "resume without cwd must attach to live session: {omitted}"
    );

    drop(c1_w);
    drop(c2_w);
    t1.await.expect("join c1").expect("c1 ok");
    t2.await.expect("join c2").expect("c2 ok");
    host.shutdown_all(false).await;
}

fn mailbox_team_factory(
    workdir: PathBuf,
    wire: Arc<dyn Wire>,
    mailbox: Arc<AgentMailbox>,
    hooks: Option<HookRunner>,
) -> Arc<dyn SessionFactory> {
    Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
        let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
        let mut agent = AgentTestBuilder::new(cwd)
            .wire(Arc::clone(&wire))
            .build()
            .with_permission_handler(req.permission_handler);
        if let Some(hooks) = hooks.clone() {
            agent = agent.with_hooks(hooks);
        }
        let (team_tx, team_rx) = mpsc::unbounded_channel();
        let spawner =
            AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL);
        let team = Arc::new(
            TeamHandle::with_mailbox(spawner, Arc::clone(&mailbox)).with_event_sender(team_tx),
        );
        Ok(AcpSession::new(agent).with_team(team, team_rx))
    }))
}

fn blocking_user_prompt_submit_hooks() -> HookRunner {
    HookRunner::new(vec![ox_core::hooks::HookConfig {
        event: ox_core::hooks::HookEvent::UserPromptSubmit,
        matchers: Vec::new(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"printf '%s' '{"decision":"block","reason":"user prompts blocked"}'"#.to_owned(),
        ],
        timeout_ms: Some(5_000),
        on_error: ox_core::hooks::HookErrorPolicy::default(),
    }])
}

async fn open_initialized_daemon_session(
    host: &Arc<SessionHost>,
    cwd: &Path,
) -> (
    tokio::io::DuplexStream,
    BufReader<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<Result<()>>,
    String,
) {
    let (mut writer, mut reader, host_task) = spawn_test_connection(host, None);
    _ = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": { "session": { "notices": true, "team": true } }
            }
        }),
    )
    .await;
    let created = send_test_rpc(
        &mut writer,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": cwd.display().to_string() }
        }),
    )
    .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    let initial_update = tokio::time::timeout(Duration::from_secs(2), read_test_frame(&mut reader))
        .await
        .expect("initial available_commands_update");
    assert_eq!(
        initial_update["params"]["update"]["sessionUpdate"],
        json!("available_commands_update")
    );
    (writer, reader, host_task, session_id)
}

async fn read_updates_through_turn_complete(
    reader: &mut BufReader<tokio::io::DuplexStream>,
) -> Vec<Value> {
    let mut updates = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frame = read_test_frame(reader).await;
            if frame["method"] == "session/update" {
                let update = frame["params"]["update"].clone();
                let is_done = update["sessionUpdate"] == "turn_complete";
                updates.push(update);
                if is_done {
                    break;
                }
            }
        }
    })
    .await
    .expect("session should emit updates through turn_complete");
    updates
}

async fn dynamic_command_plugin_factory(
    workdir: PathBuf,
    refreshed: Arc<AtomicBool>,
) -> (Arc<PluginClient>, Arc<dyn SessionFactory>) {
    let manifest: PluginManifest = serde_json::from_value(json!({
        "name": "demo",
        "version": "0.1.0",
        "protocol_version": 1,
        "commands": [{ "name": "ping", "description": "initial command" }],
    }))
    .expect("manifest");
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/list", move |_| {
                let name = if refreshed.load(Ordering::Acquire) {
                    "pong"
                } else {
                    "ping"
                };
                ox_core::test_support::ScriptedReply::Result(json!({
                    "commands": [{ "name": name, "description": "dynamic command" }]
                }))
            })
            .connect()
            .await
            .expect("connect plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![Arc::clone(&plugin)]));
    let factory: Arc<dyn SessionFactory> =
        Arc::new(ClosureSessionFactory(move |req: AcpSessionRequest| {
            let cwd = req.cwd.unwrap_or_else(|| workdir.clone());
            let agent = AgentTestBuilder::new(cwd)
                .build()
                .with_plugins(Arc::clone(&plugins))
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        }));
    (plugin, factory)
}

async fn read_available_commands_update(
    reader: &mut BufReader<tokio::io::DuplexStream>,
) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let frame = read_test_frame(reader).await;
            if frame["method"] == "session/update"
                && frame["params"]["update"]["sessionUpdate"] == "available_commands_update"
            {
                return frame["params"]["update"]["availableCommands"]
                    .as_array()
                    .expect("availableCommands array")
                    .iter()
                    .filter_map(|cmd| cmd["name"].as_str().map(str::to_owned))
                    .collect();
            }
        }
    })
    .await
    .expect("available_commands_update timeout")
}
