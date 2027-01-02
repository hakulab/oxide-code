use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use ox_acp::{AcpSession, AcpSessionRequest, SessionFactory, SessionHost, SessionHostConfig};
use ox_core::agent::{PermissionHandler, SteeringMode, steering_channel};
use ox_core::hooks::{HookRunner, PermissionDecision};
use ox_core::mailbox::{
    AgentMailbox, PeerRegistry, PeerSessionHandle, PeerSessionRecord, ROOT_PEER_ID,
};
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    EnqueueDelivery, HOST_METHOD_EMIT_HINT, HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_LIST_COMMANDS,
    HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_NOTICE, HOST_METHOD_SELECT,
    HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE, HostCallback as _, HostCommandInfo,
    HostEnqueuePromptParams, HostEnqueuePromptResult, HostListCommandsResult, HostListPeersResult,
    HostSelectResult, HostSendMessageResult, PluginNoticeSeverity, RPC_INVALID_PARAMS,
    RPC_METHOD_NOT_FOUND,
};
use ox_core::subagent::AgentSpawner;
use ox_core::test_support::{AgentTestBuilder, ScriptedWire, TEST_MODEL, text_turn};
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::INTERNAL_ERROR;
use ox_sys::sync::write_unpoisoned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, mpsc};

use super::super::super::pooled_plugins::{
    session_host_enqueue_handler, spawn_session_host_notice_forwarder,
};
use super::super::{
    EnqueuePromptFuture, EnqueuePromptHandler, ScopedHostCallback, SessionContextUpdate,
    WorkspaceHostCallback,
};
use super::{CountingCallbackHandler, test_callback};

#[tokio::test]
async fn workspace_host_callback_handles_log_requests_for_all_levels() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());

    for level in ["trace", "debug", "info", "warn", "error"] {
        let result = callback
            .handle_request(
                HOST_METHOD_LOG,
                json!({
                    "level": level,
                    "target": "test-plugin",
                    "message": format!("msg-{level}"),
                }),
            )
            .await
            .expect("host/log request should succeed");
        assert_eq!(result, json!({}));
    }
}

#[tokio::test]
async fn workspace_host_callback_rejects_invalid_log_params() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());

    let err = callback
        .handle_request(HOST_METHOD_LOG, json!({ "level": "bogus", "message": "x" }))
        .await
        .expect_err("malformed host/log params should fail");
    assert_eq!(err.code, RPC_INVALID_PARAMS);
}

#[tokio::test]
async fn scoped_host_callback_emit_hint_forwards_valid_hint_with_plugin_name() {
    let dir = TempDir::new().expect("create temp workspace");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let inner = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::new(ScriptedWire::from_turns([])),
        TEST_MODEL.to_owned(),
        None,
        Some(tx),
    ));
    let scoped = ScopedHostCallback::new("git-helper".to_owned(), &inner);

    let accepted = scoped
        .handle_request(
            HOST_METHOD_EMIT_HINT,
            json!({ "id": "diff", "text": "Run /diff", "priority": 15 }),
        )
        .await
        .expect("emit_hint valid");
    assert_eq!(accepted["accepted"], true);

    let (plugin_name, hint) = rx.try_recv().expect("forwarded hint");
    assert_eq!(plugin_name, "git-helper");
    assert_eq!(hint.id, "diff");
    assert_eq!(hint.text, "Run /diff");
    assert_eq!(hint.priority, 15);
}

#[tokio::test]
async fn scoped_host_callback_emit_hint_rejects_when_channel_unavailable() {
    let dir = TempDir::new().expect("create temp workspace");
    let inner = Arc::new(test_callback(dir.path()));
    let scoped = ScopedHostCallback::new("git-helper".to_owned(), &inner);

    let unavailable = scoped
        .handle_request(
            HOST_METHOD_EMIT_HINT,
            json!({ "id": "diff", "text": "Run /diff", "priority": 10 }),
        )
        .await
        .expect("emit_hint without channel");
    assert_eq!(unavailable["accepted"], false);
    assert_eq!(unavailable["reason"], "tui hint channel unavailable");
}

#[tokio::test]
async fn scoped_host_callback_emit_hint_rejects_invalid_hints() {
    let dir = TempDir::new().expect("create temp workspace");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let inner = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::new(ScriptedWire::from_turns([])),
        TEST_MODEL.to_owned(),
        None,
        Some(tx),
    ));
    let scoped = ScopedHostCallback::new("git-helper".to_owned(), &inner);

    for (label, params) in [
        ("empty id", json!({ "id": "  ", "text": "Run /diff" })),
        ("empty text", json!({ "id": "diff", "text": "   \n\t " })),
        (
            "control id",
            json!({ "id": "bad\nid", "text": "Run /diff" }),
        ),
        (
            "ansi-only text",
            json!({ "id": "diff", "text": "\x1b[31m\x1b[0m" }),
        ),
    ] {
        let rejected = scoped
            .handle_request(HOST_METHOD_EMIT_HINT, params)
            .await
            .expect("emit_hint invalid");
        assert_eq!(rejected["accepted"], false, "case `{label}`");
        assert_eq!(rejected["reason"], "invalid hint", "case `{label}`");
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn workspace_host_callback_send_message_routes_direct_and_broadcast() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let mailbox = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    let (tx_b, _rx_b) = steering_channel();
    let (tx_plugin, _rx_plugin) = steering_channel();
    mailbox.register("alpha", tx_a);
    mailbox.register("beta", tx_b);
    mailbox.register("coord-plugin", tx_plugin);
    callback.set_mailbox(Some(Arc::clone(&mailbox)));

    let scoped = ScopedHostCallback::new("coord-plugin".to_owned(), &callback);

    let direct_val = scoped
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "alpha", "body": "check tests" }),
        )
        .await
        .expect("direct send should succeed");
    let direct: HostSendMessageResult =
        serde_json::from_value(direct_val).expect("deserialize direct result");
    assert_eq!(direct.delivered_to, vec!["alpha"]);

    let alpha_inbox = mailbox.drain_inbox("alpha");
    assert_eq!(alpha_inbox.len(), 1);
    assert_eq!(alpha_inbox[0].from, "coord-plugin");
    assert_eq!(alpha_inbox[0].body, "check tests");

    let explicit_val = scoped
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "beta", "body": "override sender", "from": "lead" }),
        )
        .await
        .expect("explicit from send should succeed");
    let explicit: HostSendMessageResult =
        serde_json::from_value(explicit_val).expect("deserialize explicit result");
    assert_eq!(explicit.delivered_to, vec!["beta"]);

    let beta_inbox = mailbox.drain_inbox("beta");
    assert_eq!(beta_inbox.len(), 1);
    assert_eq!(beta_inbox[0].from, "lead");
    assert_eq!(beta_inbox[0].body, "override sender");

    let broadcast_val = scoped
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "*", "body": "all hands" }),
        )
        .await
        .expect("broadcast should succeed");
    let broadcast: HostSendMessageResult =
        serde_json::from_value(broadcast_val).expect("deserialize broadcast result");
    assert_eq!(broadcast.delivered_to, vec!["alpha", "beta"]);
    assert_eq!(mailbox.drain_inbox("alpha").len(), 1);
    assert_eq!(mailbox.drain_inbox("beta").len(), 1);
    assert_eq!(mailbox.drain_inbox("coord-plugin"), []);

    let padded_val = scoped
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "*", "body": "trimmed sender", "from": " alpha " }),
        )
        .await
        .expect("padded from broadcast should succeed");
    let padded: HostSendMessageResult =
        serde_json::from_value(padded_val).expect("deserialize padded result");
    assert_eq!(padded.delivered_to, vec!["beta", "coord-plugin"]);
    assert_eq!(mailbox.drain_inbox("alpha"), []);
    let beta_padded = mailbox.drain_inbox("beta");
    assert_eq!(beta_padded.len(), 1);
    assert_eq!(beta_padded[0].from, "alpha");
    let plugin_padded = mailbox.drain_inbox("coord-plugin");
    assert_eq!(plugin_padded.len(), 1);
    assert_eq!(plugin_padded[0].from, "alpha");
}

#[tokio::test]
async fn workspace_host_callback_send_message_rejects_invalid_and_detached_requests() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());

    let detached_err = callback
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "alpha", "body": "hello" }),
        )
        .await
        .expect_err("detached mailbox should return invalid params");
    assert_eq!(detached_err.code, RPC_INVALID_PARAMS);
    assert!(detached_err.message.contains("no active agent mailbox"));

    let mailbox = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    mailbox.register("alpha", tx_a);
    callback.set_mailbox(Some(mailbox));

    for (label, params) in [
        ("empty to", json!({ "to": "   ", "body": "hello" })),
        ("empty body", json!({ "to": "alpha", "body": "  \n " })),
        (
            "empty from",
            json!({ "to": "alpha", "body": "hello", "from": "  \t " }),
        ),
        ("unknown peer", json!({ "to": "ghost", "body": "hello" })),
    ] {
        let err = callback
            .handle_request(HOST_METHOD_SEND_MESSAGE, params)
            .await
            .expect_err("invalid send_message should fail");
        assert_eq!(err.code, RPC_INVALID_PARAMS, "case `{label}`");
    }
}

#[tokio::test]
async fn workspace_host_callback_list_peers_handles_detached_and_attached_mailbox() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());

    let detached_val = callback
        .handle_request(HOST_METHOD_LIST_PEERS, Value::Null)
        .await
        .expect("detached list_peers should succeed");
    let detached: HostListPeersResult =
        serde_json::from_value(detached_val).expect("deserialize detached peers");
    assert_eq!(detached.peers, Vec::<String>::new());

    let mailbox = Arc::new(AgentMailbox::new());
    let (tx_b, _rx_b) = steering_channel();
    let (tx_a, _rx_a) = steering_channel();
    mailbox.register("worker-b", tx_b);
    mailbox.register("worker-a", tx_a);
    callback.set_mailbox(Some(Arc::clone(&mailbox)));

    let attached_val = callback
        .handle_request(HOST_METHOD_LIST_PEERS, json!({}))
        .await
        .expect("attached list_peers should succeed");
    let attached: HostListPeersResult =
        serde_json::from_value(attached_val).expect("deserialize attached peers");
    assert_eq!(attached.peers, vec!["worker-a", "worker-b"]);

    callback.set_mailbox(None);
    let cleared_val = callback
        .handle_request(HOST_METHOD_LIST_PEERS, json!({}))
        .await
        .expect("cleared list_peers should succeed");
    let cleared: HostListPeersResult =
        serde_json::from_value(cleared_val).expect("deserialize cleared peers");
    assert_eq!(cleared.peers, Vec::<String>::new());
}

#[tokio::test]
async fn workspace_host_callback_cross_process_list_peers_and_send_message() {
    let dir = TempDir::new().expect("create temp dir");
    let registry_dir = dir.path().join("peers");
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    std::fs::create_dir_all(repo_a.join(".git")).expect("create repo-a .git");
    std::fs::create_dir_all(repo_b.join(".git")).expect("create repo-b .git");

    let mailbox_a = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    _ = mailbox_a.register(ROOT_PEER_ID, tx_a);

    let mailbox_b = Arc::new(AgentMailbox::new());
    let (tx_b, mut rx_b) = steering_channel();
    _ = mailbox_b.register(ROOT_PEER_ID, tx_b);

    let handle_a = PeerSessionHandle::start(
        PeerRegistry::new(registry_dir.clone()),
        Arc::clone(&mailbox_a),
        ROOT_PEER_ID,
        "session-a",
        repo_a,
        Some("Frontend".to_owned()),
    )
    .expect("start handle_a");

    let handle_b = PeerSessionHandle::start(
        PeerRegistry::new(registry_dir.clone()),
        Arc::clone(&mailbox_b),
        ROOT_PEER_ID,
        "session-b",
        repo_b.clone(),
        Some("Backend".to_owned()),
    )
    .expect("start handle_b");

    let callback = test_callback(dir.path());
    callback.set_mailbox(Some(Arc::clone(&mailbox_a)));

    let list_val = callback
        .handle_request(HOST_METHOD_LIST_PEERS, json!({}))
        .await
        .expect("cross-process host/list_peers should succeed");
    let listed: HostListPeersResult =
        serde_json::from_value(list_val).expect("deserialize list_peers");
    assert_eq!(listed.peers, vec!["root", "session:session-b"]);
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].peer_id, "session:session-b");
    assert_eq!(listed.sessions[0].session_id, "session-b");
    assert_eq!(listed.sessions[0].pid, handle_b.record().pid);
    assert_eq!(listed.sessions[0].cwd, repo_b);
    assert_eq!(listed.sessions[0].repo_root, Some(repo_b));
    assert_eq!(listed.sessions[0].title.as_deref(), Some("Backend"));

    let send_val = callback
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "session:session-b", "body": "sync schema" }),
        )
        .await
        .expect("cross-process host/send_message should succeed");
    let sent: HostSendMessageResult =
        serde_json::from_value(send_val).expect("deserialize send_message");
    assert_eq!(sent.delivered_to, vec!["session:session-b"]);

    let (steering_msg, mode) = rx_b.try_recv().expect("steering message queued");
    assert_eq!(mode, SteeringMode::Queue);
    assert!(matches!(
        steering_msg.content.as_slice(),
        [ContentBlock::Text { text, .. }] if text.contains("sync schema")
    ));
    assert_eq!(mailbox_b.drain_inbox(ROOT_PEER_ID).len(), 1);

    let registry = PeerRegistry::new(registry_dir);
    let stale_sock = registry.socket_path("stale-peer");
    {
        let _listener =
            std::os::unix::net::UnixListener::bind(&stale_sock).expect("bind temp socket");
    }
    let stale_record = PeerSessionRecord {
        session_id: "stale-peer".to_owned(),
        pid: std::process::id(),
        socket_path: stale_sock,
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 1,
    };
    std::fs::write(
        registry.record_path("stale-peer"),
        serde_json::to_vec(&stale_record).expect("serialize stale record"),
    )
    .expect("write stale record");

    let unreachable_err = callback
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({ "to": "session:stale-peer", "body": "ping" }),
        )
        .await
        .expect_err("unreachable peer should fail with internal error");
    assert_eq!(unreachable_err.code, INTERNAL_ERROR);
    assert!(unreachable_err.message.contains("unreachable peer"));

    handle_b.shutdown().await;
    handle_a.shutdown().await;
}

#[tokio::test]
async fn workspace_host_callback_rejects_unknown_methods() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());

    let unknown_err = callback
        .handle_request("host/does_not_exist", json!({}))
        .await
        .expect_err("unknown method should return method not found");
    assert_eq!(unknown_err.code, RPC_METHOD_NOT_FOUND);
}

#[tokio::test]
async fn workspace_host_callback_standing_state_accumulates_clamps_and_resets_on_disconnect() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let workspace_hooks = ox_daemon::WorkspaceStandingHooks::new();
    let daemon_counter = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(Notify::new());

    callback.attach_workspace_standing_hooks(workspace_hooks.clone());
    callback.attach_shared_standing_hooks(Arc::clone(&daemon_counter), Arc::clone(&notify));

    let goal_cb = ScopedHostCallback::new("goal".to_owned(), &callback);
    let schedule_cb = ScopedHostCallback::new("schedule".to_owned(), &callback);

    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    goal_cb
        .handle_notification(HOST_METHOD_STANDING_STATE, json!({ "active_count": 2 }))
        .await;
    notified.await;

    goal_cb.set_manifest_name("goal-renamed-manifest".to_owned());
    assert_eq!(callback.active_standing_hooks(), 2);
    assert_eq!(workspace_hooks.load(), 2);
    assert_eq!(daemon_counter.load(Ordering::Acquire), 2);

    schedule_cb
        .handle_notification(
            HOST_METHOD_STANDING_STATE,
            json!({ "active_count": usize::MAX }),
        )
        .await;
    assert_eq!(callback.active_standing_hooks(), 65_537);
    assert_eq!(workspace_hooks.load(), 65_537);
    assert_eq!(daemon_counter.load(Ordering::Acquire), 65_537);

    goal_cb.handle_disconnect().await;
    assert_eq!(callback.active_standing_hooks(), 65_535);
    assert_eq!(workspace_hooks.load(), 65_535);
    assert_eq!(daemon_counter.load(Ordering::Acquire), 65_535);

    schedule_cb
        .handle_notification(HOST_METHOD_STANDING_STATE, json!({ "active_count": 0 }))
        .await;
    assert_eq!(callback.active_standing_hooks(), 0);
    assert_eq!(workspace_hooks.load(), 0);
    assert_eq!(daemon_counter.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn workspace_host_callback_standing_state_transfers_on_late_attach_and_decrements_on_drop() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let scoped = ScopedHostCallback::new("goal".to_owned(), &callback);
    scoped
        .handle_notification(HOST_METHOD_STANDING_STATE, json!({ "active_count": 3 }))
        .await;

    let first_counter = Arc::new(AtomicUsize::new(0));
    let first_notify = Arc::new(Notify::new());
    callback.attach_shared_standing_hooks(Arc::clone(&first_counter), Arc::clone(&first_notify));
    assert_eq!(first_counter.load(Ordering::Acquire), 3);

    let second_counter = Arc::new(AtomicUsize::new(0));
    let second_notify = Arc::new(Notify::new());
    callback.attach_shared_standing_hooks(Arc::clone(&second_counter), Arc::clone(&second_notify));
    assert_eq!(first_counter.load(Ordering::Acquire), 0);
    assert_eq!(second_counter.load(Ordering::Acquire), 3);

    let drop_wait = second_notify.notified();
    tokio::pin!(drop_wait);
    drop_wait.as_mut().enable();

    drop(scoped);
    drop(callback);
    drop_wait.await;
    assert_eq!(second_counter.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn workspace_host_callback_notice_forwards_clears_and_rejects_blank_key() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let scoped = ScopedHostCallback::new("goal".to_owned(), &callback);

    scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({ "key": "goal", "message": "Checking..." }),
        )
        .await;

    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
    callback.set_notice_sender(Some(notice_tx));
    scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({ "key": "   ", "message": "ignored" }),
        )
        .await;
    assert!(notice_rx.try_recv().is_err());

    let blank_key_err = scoped
        .handle_request(HOST_METHOD_NOTICE, json!({ "key": "  " }))
        .await
        .expect_err("blank notice key should fail");
    assert_eq!(blank_key_err.code, RPC_INVALID_PARAMS);

    scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "goal",
                "message": "Evaluating criteria",
                "started_at_ms": 1234,
                "severity": "accent"
            }),
        )
        .await;
    let notice = notice_rx.try_recv().expect("notice event");
    assert_eq!(notice.plugin_name, "goal");
    assert_eq!(notice.params.key, "goal");
    assert_eq!(
        notice.params.message.as_deref(),
        Some("Evaluating criteria")
    );
    assert_eq!(notice.params.started_at_ms, Some(1234));
    assert_eq!(notice.params.severity, PluginNoticeSeverity::Accent);

    scoped
        .handle_notification(HOST_METHOD_NOTICE, json!({ "key": "goal" }))
        .await;
    let cleared = notice_rx.try_recv().expect("cleared notice event");
    assert_eq!(cleared.params.key, "goal");
    assert_eq!(cleared.params.message, None);
    assert_eq!(cleared.params.severity, PluginNoticeSeverity::Info);
}

#[tokio::test]
async fn workspace_host_callback_enqueue_prompt_defaults_fields_and_maps_outcomes() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    *write_unpoisoned(&callback.session_id_handle()) = Some("session-default".to_owned());
    let scoped = ScopedHostCallback::new("goal".to_owned(), &callback);

    let detached_val = scoped
        .handle_request(
            HOST_METHOD_ENQUEUE_PROMPT,
            json!({ "prompt": "Run checks" }),
        )
        .await
        .expect("detached enqueue_prompt should succeed");
    let detached: HostEnqueuePromptResult =
        serde_json::from_value(detached_val).expect("deserialize detached result");
    assert!(!detached.accepted);
    assert_eq!(detached.delivery, EnqueueDelivery::SessionNotFound);

    let (params_tx, mut params_rx) = mpsc::unbounded_channel();
    let handler: EnqueuePromptHandler = Arc::new(
        move |params: HostEnqueuePromptParams| -> EnqueuePromptFuture {
            let params_tx = params_tx.clone();
            Box::pin(async move {
                let prompt = params.prompt.clone();
                _ = params_tx.send(params);
                if prompt == "missing" {
                    Ok(EnqueueDelivery::SessionNotFound)
                } else if prompt == "boom" {
                    Err("enqueue backend failure".to_owned())
                } else {
                    Ok(EnqueueDelivery::StartedTurn)
                }
            })
        },
    );
    callback.set_enqueue_prompt_handler(Some(handler));

    let queued_val = scoped
        .handle_request(
            HOST_METHOD_ENQUEUE_PROMPT,
            json!({ "prompt": "Run checks" }),
        )
        .await
        .expect("handler enqueue_prompt should succeed");
    let queued: HostEnqueuePromptResult =
        serde_json::from_value(queued_val).expect("deserialize handler result");
    assert!(queued.accepted);
    assert_eq!(queued.delivery, EnqueueDelivery::StartedTurn);
    let captured = params_rx.try_recv().expect("captured enqueue params");
    assert_eq!(captured.prompt, "Run checks");
    assert_eq!(captured.session_id.as_deref(), Some("session-default"));
    assert_eq!(captured.source.as_deref(), Some("goal"));
    assert!(captured.wake_if_idle);

    let not_found_val = scoped
        .handle_request(HOST_METHOD_ENQUEUE_PROMPT, json!({ "prompt": "missing" }))
        .await
        .expect("not found enqueue_prompt should succeed");
    let not_found: HostEnqueuePromptResult =
        serde_json::from_value(not_found_val).expect("deserialize not found result");
    assert!(!not_found.accepted);
    assert_eq!(not_found.delivery, EnqueueDelivery::SessionNotFound);

    let backend_err = scoped
        .handle_request(HOST_METHOD_ENQUEUE_PROMPT, json!({ "prompt": "boom" }))
        .await
        .expect_err("handler error should map to internal error");
    assert_eq!(backend_err.code, INTERNAL_ERROR);

    let blank_err = scoped
        .handle_request(HOST_METHOD_ENQUEUE_PROMPT, json!({ "prompt": "   " }))
        .await
        .expect_err("blank prompt should fail");
    assert_eq!(blank_err.code, RPC_INVALID_PARAMS);
}

#[tokio::test]
async fn workspace_scoped_enqueue_prompt_rejects_foreign_sessions() {
    let dir = TempDir::new().expect("create temp dir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        Arc::new(StaticSessionFactory {
            workdir: dir.path().to_path_buf(),
        }),
    );

    let (mut client_in, server_in) = tokio::io::duplex(16 * 1024);
    let (server_out, client_out) = tokio::io::duplex(16 * 1024);
    let host_for_task = Arc::clone(&host);
    let conn_task = tokio::spawn(async move {
        host_for_task
            .serve_connection(server_in, server_out, None)
            .await
    });
    let mut reader = BufReader::new(client_out);

    for (id, method, params) in [
        (1, "initialize", json!({ "protocolVersion": 1 })),
        (
            2,
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        ),
    ] {
        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .expect("serialize request");
        line.push('\n');
        client_in.write_all(line.as_bytes()).await.expect("write");
        client_in.flush().await.expect("flush");
    }

    let mut session_id = None;
    while session_id.is_none() {
        let mut buf = String::new();
        assert!(reader.read_line(&mut buf).await.expect("read") > 0);
        let frame: Value = serde_json::from_str(&buf).expect("parse frame");
        if frame.get("id") == Some(&json!(2)) {
            session_id = frame["result"]["sessionId"].as_str().map(str::to_owned);
        }
    }
    let session_id = session_id.expect("session id");

    let foreign_cb = Arc::new(test_callback(dir.path()));
    foreign_cb.set_enqueue_prompt_handler(Some(session_host_enqueue_handler(
        Arc::downgrade(&host),
        Some(Arc::downgrade(&foreign_cb)),
    )));
    let foreign_res: HostEnqueuePromptResult = serde_json::from_value(
        foreign_cb
            .handle_request(
                HOST_METHOD_ENQUEUE_PROMPT,
                json!({ "prompt": "injected", "session_id": session_id }),
            )
            .await
            .expect("foreign enqueue_prompt"),
    )
    .expect("parse foreign result");
    assert!(!foreign_res.accepted);
    assert_eq!(foreign_res.delivery, EnqueueDelivery::SessionNotFound);

    let global_cb = Arc::new(test_callback(dir.path()));
    global_cb.set_enqueue_prompt_handler(Some(session_host_enqueue_handler(
        Arc::downgrade(&host),
        None,
    )));
    let global_res: HostEnqueuePromptResult = serde_json::from_value(
        global_cb
            .handle_request(
                HOST_METHOD_ENQUEUE_PROMPT,
                json!({ "prompt": "scheduled", "session_id": session_id }),
            )
            .await
            .expect("global enqueue_prompt"),
    )
    .expect("parse global result");
    assert!(global_res.accepted);
    assert_eq!(global_res.delivery, EnqueueDelivery::StartedTurn);

    drop(client_in);
    drop(reader);
    host.shutdown_all(false).await;
    _ = conn_task.await;
}

#[tokio::test]
async fn scoped_notice_trims_keys_and_clears_active_keys_on_disconnect() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
    callback.set_notice_sender(Some(notice_tx));

    let scoped = ScopedHostCallback::new("goal".to_owned(), &callback);
    scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "  active  ",
                "message": "Goal loop running",
                "started_at_ms": 1_700_000_000_000_i64,
                "severity": "accent",
            }),
        )
        .await;
    scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "transient",
                "message": "Short status",
                "severity": "info",
            }),
        )
        .await;
    scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "transient",
                "severity": "info",
            }),
        )
        .await;

    let first = notice_rx.try_recv().expect("trimmed active notice");
    assert_eq!(first.plugin_name, "goal");
    assert_eq!(first.params.key, "active");
    assert_eq!(first.params.message.as_deref(), Some("Goal loop running"));
    _ = notice_rx.try_recv().expect("transient set");
    _ = notice_rx.try_recv().expect("transient clear");

    // Disconnecting drains only still-active keys ("active"), not already-cleared "transient".
    scoped.handle_disconnect().await;
    let cleared = notice_rx.try_recv().expect("disconnect clear notice");
    assert_eq!(cleared.plugin_name, "goal");
    assert_eq!(cleared.params.key, "active");
    assert_eq!(cleared.params.message, None);
    assert_eq!(cleared.params.started_at_ms, None);
    assert_eq!(cleared.params.severity, PluginNoticeSeverity::Info);
    assert!(notice_rx.try_recv().is_err());
}

#[tokio::test]
async fn session_host_notice_forwarder_isolates_workspaces_broadcasts_globals_and_clears_on_disconnect()
 {
    let dir = TempDir::new().expect("create temp dir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        Arc::new(StaticSessionFactory {
            workdir: dir.path().to_path_buf(),
        }),
    );
    let (session_id, client_in, mut reader, conn_task) =
        connect_daemon_notice_session(&host, dir.path()).await;

    // Empty and foreign workspace callbacks must not deliver notices to our session.
    let foreign_cb = Arc::new(test_callback(dir.path()));
    foreign_cb.set_notice_sender(Some(spawn_session_host_notice_forwarder(
        Arc::downgrade(&host),
        Some(Arc::downgrade(&foreign_cb)),
    )));
    let foreign_scoped = ScopedHostCallback::new("goal".to_owned(), &foreign_cb);
    foreign_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({ "key": "empty", "message": "Empty workspace", "severity": "accent" }),
        )
        .await;
    *write_unpoisoned(&foreign_cb.session_id_handle()) = Some("foreign-session".to_owned());
    foreign_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({ "key": "foreign", "message": "Foreign workspace", "severity": "accent" }),
        )
        .await;

    // Matching workspace callback delivers to registered session and clears on disconnect.
    let local_cb = Arc::new(test_callback(dir.path()));
    *write_unpoisoned(&local_cb.session_id_handle()) = Some(session_id);
    local_cb.set_notice_sender(Some(spawn_session_host_notice_forwarder(
        Arc::downgrade(&host),
        Some(Arc::downgrade(&local_cb)),
    )));
    let local_scoped = ScopedHostCallback::new("goal".to_owned(), &local_cb);
    local_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "loop",
                "message": "Local goal active",
                "started_at_ms": 1_700_000_000_000_i64,
                "severity": "accent",
            }),
        )
        .await;

    let first_notice = read_next_notice_update(&mut reader).await;
    assert_eq!(first_notice["key"], json!("plugin.notice.goal.loop"));
    assert_eq!(first_notice["level"], json!("accent"));
    assert_eq!(first_notice["message"], json!("Local goal active"));
    assert_eq!(first_notice["startedAtMs"], json!(1_700_000_000_000_i64));

    local_scoped.handle_disconnect().await;
    let disconnect_clear = read_next_notice_update(&mut reader).await;
    assert_eq!(disconnect_clear["key"], json!("plugin.notice.goal.loop"));
    assert!(disconnect_clear.get("message").is_none());

    // Global callback broadcasts to all active sessions.
    let global_cb = Arc::new(test_callback(dir.path()));
    global_cb.set_notice_sender(Some(spawn_session_host_notice_forwarder(
        Arc::downgrade(&host),
        None,
    )));
    let global_scoped = ScopedHostCallback::new("schedule".to_owned(), &global_cb);
    global_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({ "key": "cron", "message": "1 timer armed", "severity": "info" }),
        )
        .await;
    let global_notice = read_next_notice_update(&mut reader).await;
    assert_eq!(global_notice["key"], json!("plugin.notice.schedule.cron"));
    assert_eq!(global_notice["message"], json!("1 timer armed"));

    drop(client_in);
    drop(reader);
    host.shutdown_all(false).await;
    _ = conn_task.await;
}

#[tokio::test]
async fn daemon_notice_forwarder_routes_targeted_session_id_and_clears_on_disconnect() {
    let dir = TempDir::new().expect("create temp dir");
    let host = SessionHost::new(
        SessionHostConfig::daemon(1024 * 1024),
        Arc::new(StaticSessionFactory {
            workdir: dir.path().to_path_buf(),
        }),
    );
    let (session_a, client_in_a, mut reader_a, conn_task_a) =
        connect_daemon_notice_session(&host, dir.path()).await;
    let (session_b, client_in_b, mut reader_b, conn_task_b) =
        connect_daemon_notice_session(&host, dir.path()).await;

    let ctx = dummy_session_context(dir.path());
    let perm: Arc<dyn PermissionHandler> = Arc::new(CountingCallbackHandler {
        decision: PermissionDecision::Allow,
        calls: Arc::new(AtomicUsize::new(0)),
    });

    let workspace_cb = Arc::new(test_callback(dir.path()));
    _ = workspace_cb.register_session(session_a.clone(), ctx.clone(), Arc::clone(&perm));
    _ = workspace_cb.register_session(session_b.clone(), ctx.clone(), Arc::clone(&perm));
    workspace_cb.set_notice_sender(Some(spawn_session_host_notice_forwarder(
        Arc::downgrade(&host),
        Some(Arc::downgrade(&workspace_cb)),
    )));
    let workspace_scoped = ScopedHostCallback::new("goal".to_owned(), &workspace_cb);

    // Foreign workspace callback only owns session_b and must not deliver to session_a.
    let foreign_cb = Arc::new(test_callback(dir.path()));
    _ = foreign_cb.register_session(session_b.clone(), ctx, perm);
    foreign_cb.set_notice_sender(Some(spawn_session_host_notice_forwarder(
        Arc::downgrade(&host),
        Some(Arc::downgrade(&foreign_cb)),
    )));
    let foreign_scoped = ScopedHostCallback::new("goal".to_owned(), &foreign_cb);
    foreign_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "foreign-targeted",
                "message": "Blocked cross-workspace notice",
                "severity": "accent",
                "session_id": session_a,
            }),
        )
        .await;

    // Workspace-scoped plugin targeting session_a delivers only to session_a.
    workspace_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "loop",
                "message": "Session A goal active",
                "severity": "accent",
                "session_id": session_a,
            }),
        )
        .await;
    let notice_a = read_next_notice_update(&mut reader_a).await;
    assert_eq!(notice_a["key"], json!("plugin.notice.goal.loop"));
    assert_eq!(notice_a["message"], json!("Session A goal active"));

    // Disconnect emits a targeted clear for session_a without touching session_b.
    workspace_scoped.handle_disconnect().await;
    let clear_a = read_next_notice_update(&mut reader_a).await;
    assert_eq!(clear_a["key"], json!("plugin.notice.goal.loop"));
    assert!(clear_a.get("message").is_none());

    // Global plugin targeting session_b delivers to session_b (proving session_b saw no earlier
    // notices from session_a).
    let global_cb = Arc::new(test_callback(dir.path()));
    global_cb.set_notice_sender(Some(spawn_session_host_notice_forwarder(
        Arc::downgrade(&host),
        None,
    )));
    let global_scoped = ScopedHostCallback::new("schedule".to_owned(), &global_cb);
    global_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            json!({
                "key": "cron",
                "message": "Session B timer",
                "severity": "info",
                "session_id": session_b,
            }),
        )
        .await;
    let notice_b = read_next_notice_update(&mut reader_b).await;
    assert_eq!(notice_b["key"], json!("plugin.notice.schedule.cron"));
    assert_eq!(notice_b["message"], json!("Session B timer"));

    drop(client_in_a);
    drop(reader_a);
    drop(client_in_b);
    drop(reader_b);
    host.shutdown_all(false).await;
    _ = conn_task_a.await;
    _ = conn_task_b.await;
}

#[tokio::test]
async fn workspace_callback_handles_host_select_and_list_commands_default_and_registered() {
    let dir = TempDir::new().expect("create temp dir");
    let cb = test_callback(dir.path());

    // Without UI handlers, host/select returns unsupported and host/list_commands returns empty.
    let select_reply = cb
        .handle_request(
            HOST_METHOD_SELECT,
            json!({
                "title": "Pick",
                "items": [{ "id": "a", "label": "Alpha" }]
            }),
        )
        .await
        .expect("headless host/select should reply cleanly");
    assert_eq!(
        select_reply,
        json!({ "cancelled": true, "unsupported": true })
    );

    let list_reply = cb
        .handle_request(HOST_METHOD_LIST_COMMANDS, json!({}))
        .await
        .expect("headless host/list_commands should reply cleanly");
    assert_eq!(list_reply, json!({ "commands": [] }));

    // With handlers registered, both methods forward cleanly.
    cb.set_select_handler(Some(Arc::new(|params, _| {
        Box::pin(async move {
            Ok(HostSelectResult {
                selected_id: params.items.first().map(|item| item.id.clone()),
                custom_value: None,
                cancelled: false,
                unsupported: false,
            })
        })
    })));
    cb.set_list_commands_handler(Some(Arc::new(|_| {
        Box::pin(async {
            Ok(HostListCommandsResult {
                commands: vec![HostCommandInfo {
                    name: "compact".into(),
                    description: "Compact".into(),
                    usage: None,
                    requires_args: false,
                    source: "built_in".into(),
                    aliases: Vec::new(),
                }],
                actions: Vec::new(),
            })
        })
    })));

    let wired_select = cb
        .handle_request(
            HOST_METHOD_SELECT,
            json!({
                "title": "Pick",
                "items": [{ "id": "cmd:compact", "label": "/compact" }]
            }),
        )
        .await
        .expect("wired host/select");
    assert_eq!(
        wired_select,
        json!({ "selected_id": "cmd:compact", "cancelled": false })
    );

    let wired_list = cb
        .handle_request(HOST_METHOD_LIST_COMMANDS, json!({}))
        .await
        .expect("wired host/list_commands");
    assert_eq!(wired_list["commands"][0]["name"], json!("compact"));
}

fn dummy_session_context(workdir: &std::path::Path) -> SessionContextUpdate {
    let wire: Arc<dyn ox_core::client::Wire> = Arc::new(ScriptedWire::from_turns([]));
    let tools = Arc::new(ToolRegistry::new());
    SessionContextUpdate {
        workdir: workdir.to_path_buf(),
        trusted: Some(true),
        hooks: HookRunner::default(),
        tools: Arc::clone(&tools),
        base_spawner: AgentSpawner::new(Arc::clone(&wire), tools, TEST_MODEL.to_owned()),
        team: None,
        mailbox: None,
        subagent_permission_handler: None,
        session_mode: Arc::new(RwLock::new(SessionMode::Manual)),
        wire,
        model: TEST_MODEL.to_owned(),
        model_resolver: None,
    }
}

async fn connect_daemon_notice_session(
    host: &Arc<SessionHost>,
    workdir: &std::path::Path,
) -> (
    String,
    tokio::io::DuplexStream,
    BufReader<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (mut client_in, server_in) = tokio::io::duplex(16 * 1024);
    let (server_out, client_out) = tokio::io::duplex(16 * 1024);
    let host_for_task = Arc::clone(host);
    let conn_task = tokio::spawn(async move {
        host_for_task
            .serve_connection(server_in, server_out, None)
            .await
    });
    let mut reader = BufReader::new(client_out);

    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": { "session": { "notices": true } }
            }),
        ),
        (
            2,
            "session/new",
            json!({ "cwd": workdir.display().to_string() }),
        ),
    ] {
        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .expect("serialize request");
        line.push('\n');
        client_in.write_all(line.as_bytes()).await.expect("write");
        client_in.flush().await.expect("flush");
    }

    loop {
        let mut buf = String::new();
        assert!(reader.read_line(&mut buf).await.expect("read") > 0);
        let frame: Value = serde_json::from_str(&buf).expect("parse frame");
        if frame.get("id") == Some(&json!(2)) {
            let sid = frame["result"]["sessionId"]
                .as_str()
                .expect("session id")
                .to_owned();
            return (sid, client_in, reader, conn_task);
        }
    }
}

async fn read_next_notice_update(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let mut buf = String::new();
        let read = tokio::time::timeout_at(deadline, reader.read_line(&mut buf))
            .await
            .expect("timed out waiting for notice update")
            .expect("read frame");
        assert!(read > 0, "unexpected EOF before notice update");
        let frame: Value = serde_json::from_str(&buf).expect("parse frame");
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame["params"]["update"]["sessionUpdate"] == json!("notice")
        {
            return frame["params"]["update"].clone();
        }
    }
}

struct StaticSessionFactory {
    workdir: PathBuf,
}

#[async_trait]
impl SessionFactory for StaticSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> anyhow::Result<AcpSession> {
        let cwd = req.cwd.unwrap_or_else(|| self.workdir.clone());
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
        let agent = AgentTestBuilder::new(cwd)
            .wire(wire)
            .build()
            .with_permission_handler(req.permission_handler);
        Ok(AcpSession::new(agent))
    }
}
