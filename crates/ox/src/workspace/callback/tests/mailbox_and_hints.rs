use std::sync::Arc;

use ox_core::agent::{SteeringMode, steering_channel};
use ox_core::mailbox::{
    AgentMailbox, PeerRegistry, PeerSessionHandle, PeerSessionRecord, ROOT_PEER_ID,
};
use ox_core::message::ContentBlock;
use ox_core::plugin::{
    HOST_METHOD_EMIT_HINT, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_SEND_MESSAGE,
    HostCallback as _, HostListPeersResult, HostSendMessageResult, RPC_INVALID_PARAMS,
    RPC_METHOD_NOT_FOUND,
};
use ox_core::test_support::{ScriptedWire, TEST_MODEL};
use ox_jsonrpc::INTERNAL_ERROR;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::{ScopedHostCallback, WorkspaceHostCallback};
use super::test_callback;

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
    let scoped = ScopedHostCallback::new("git-helper".to_owned(), inner);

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
    let scoped = ScopedHostCallback::new("git-helper".to_owned(), inner);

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
    let scoped = ScopedHostCallback::new("git-helper".to_owned(), inner);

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

    let scoped = ScopedHostCallback::new("coord-plugin".to_owned(), Arc::clone(&callback));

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
        [ContentBlock::Text { text }] if text.contains("sync schema")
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
async fn workspace_host_callback_standing_state_accumulates_and_resets_on_disconnect() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let workspace_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let daemon_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());

    callback.attach_workspace_standing_hooks(Arc::clone(&workspace_counter));
    callback.attach_shared_standing_hooks(Arc::clone(&daemon_counter), Arc::clone(&notify));

    let goal_cb = ScopedHostCallback::new("goal".to_owned(), Arc::clone(&callback));
    let schedule_cb = ScopedHostCallback::new("schedule".to_owned(), Arc::clone(&callback));

    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    goal_cb
        .handle_notification(
            ox_core::plugin::HOST_METHOD_STANDING_STATE,
            json!({ "active_count": 2 }),
        )
        .await;
    notified.await;

    assert_eq!(callback.active_standing_hooks(), 2);
    assert_eq!(
        workspace_counter.load(std::sync::atomic::Ordering::Acquire),
        2
    );
    assert_eq!(daemon_counter.load(std::sync::atomic::Ordering::Acquire), 2);

    schedule_cb
        .handle_notification(
            ox_core::plugin::HOST_METHOD_STANDING_STATE,
            json!({ "active_count": 3 }),
        )
        .await;
    assert_eq!(callback.active_standing_hooks(), 5);
    assert_eq!(
        workspace_counter.load(std::sync::atomic::Ordering::Acquire),
        5
    );
    assert_eq!(daemon_counter.load(std::sync::atomic::Ordering::Acquire), 5);

    goal_cb.handle_disconnect().await;
    assert_eq!(callback.active_standing_hooks(), 3);
    assert_eq!(
        workspace_counter.load(std::sync::atomic::Ordering::Acquire),
        3
    );
    assert_eq!(daemon_counter.load(std::sync::atomic::Ordering::Acquire), 3);

    schedule_cb
        .handle_notification(
            ox_core::plugin::HOST_METHOD_STANDING_STATE,
            json!({ "active_count": 0 }),
        )
        .await;
    assert_eq!(callback.active_standing_hooks(), 0);
    assert_eq!(
        workspace_counter.load(std::sync::atomic::Ordering::Acquire),
        0
    );
    assert_eq!(daemon_counter.load(std::sync::atomic::Ordering::Acquire), 0);
}

#[tokio::test]
async fn workspace_host_callback_notice_and_enqueue_prompt() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let scoped = ScopedHostCallback::new("goal".to_owned(), Arc::clone(&callback));

    // Notice is a no-op when no listener is attached.
    scoped
        .handle_notification(
            ox_core::plugin::HOST_METHOD_NOTICE,
            json!({ "key": "goal", "message": "Checking..." }),
        )
        .await;

    // Notice forwards once a listener is attached.
    let (notice_tx, mut notice_rx) = tokio::sync::mpsc::unbounded_channel();
    callback.set_notice_sender(Some(notice_tx));
    scoped
        .handle_notification(
            ox_core::plugin::HOST_METHOD_NOTICE,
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
    assert_eq!(
        notice.params.severity,
        ox_core::plugin::PluginNoticeSeverity::Accent
    );

    // Enqueue prompt returns SessionNotFound when no handler is attached.
    let detached_val = scoped
        .handle_request(
            ox_core::plugin::HOST_METHOD_ENQUEUE_PROMPT,
            json!({ "prompt": "Run checks" }),
        )
        .await
        .expect("detached enqueue_prompt should succeed");
    let detached: ox_core::plugin::HostEnqueuePromptResult =
        serde_json::from_value(detached_val).expect("deserialize detached result");
    assert!(!detached.accepted);
    assert_eq!(
        detached.delivery,
        ox_core::plugin::EnqueueDelivery::SessionNotFound
    );

    // Standalone sender accepts and forwards the prompt.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel();
    callback.set_standalone_enqueue_sender(Some(prompt_tx));
    let queued_val = scoped
        .handle_request(
            ox_core::plugin::HOST_METHOD_ENQUEUE_PROMPT,
            json!({ "prompt": "Run checks" }),
        )
        .await
        .expect("standalone enqueue_prompt should succeed");
    let queued: ox_core::plugin::HostEnqueuePromptResult =
        serde_json::from_value(queued_val).expect("deserialize standalone result");
    assert!(queued.accepted);
    assert_eq!(
        queued.delivery,
        ox_core::plugin::EnqueueDelivery::StartedTurn
    );
    assert_eq!(prompt_rx.try_recv().ok().as_deref(), Some("Run checks"));

    // Blank prompt is rejected with invalid params.
    let err = scoped
        .handle_request(
            ox_core::plugin::HOST_METHOD_ENQUEUE_PROMPT,
            json!({ "prompt": "   " }),
        )
        .await
        .expect_err("blank prompt should fail");
    assert_eq!(err.code, RPC_INVALID_PARAMS);
}
