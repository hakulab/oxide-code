use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::agent::steering_channel;
use crate::tools::{Tool as _, ToolContext, ToolError};

#[tokio::test]
async fn register_send_delivers_to_inbox_steering_and_notify() {
    let mailbox = AgentMailbox::new();
    let (tx, mut rx) = steering_channel();
    let notify = mailbox.register("bob", tx);

    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    let sent = mailbox.send("alice", "bob", "check the logs").unwrap();
    assert_eq!(sent.id, 1);
    assert_eq!(sent.from, "alice");
    assert_eq!(sent.to, "bob");
    assert_eq!(sent.body, "check the logs");
    assert!(sent.timestamp_ms > 0);

    tokio::time::timeout(Duration::from_secs(1), notified)
        .await
        .expect("send should wake peer Notify");

    let (steering_msg, mode) = rx.try_recv().expect("send should enqueue steering message");
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(steering_msg.text, "[Message from alice]: check the logs");

    let drained = mailbox.drain_inbox("bob");
    assert_eq!(drained, vec![sent]);
    assert_eq!(mailbox.drain_inbox("bob"), Vec::<PeerMessage>::new());
}

#[test]
fn unregister_removes_peer_and_subsequent_send_fails() {
    let mailbox = AgentMailbox::new();
    let (tx, _rx) = steering_channel();
    _ = mailbox.register("bob", tx);
    assert_eq!(mailbox.list_peers(), vec!["bob"]);

    mailbox.unregister("bob");
    assert_eq!(mailbox.list_peers(), Vec::<String>::new());
    assert_eq!(
        mailbox.send("alice", "bob", "still there?"),
        Err(MailboxError::UnknownPeer("bob".to_owned()))
    );
}

#[test]
fn reregister_preserves_notify_and_unread_inbox() {
    let mailbox = AgentMailbox::new();
    let (tx1, _rx1) = steering_channel();
    let notify1 = mailbox.register("bob", tx1);

    let first = mailbox.send("alice", "bob", "unread").unwrap();

    let (tx2, mut rx2) = steering_channel();
    let notify2 = mailbox.register("bob", tx2);
    assert!(Arc::ptr_eq(&notify1, &notify2));

    let second = mailbox.send("alice", "bob", "after reregister").unwrap();
    let (steering_msg, _) = rx2
        .try_recv()
        .expect("new steering sender should receive subsequent messages");
    assert_eq!(steering_msg.text, "[Message from alice]: after reregister");

    let drained = mailbox.drain_inbox("bob");
    assert_eq!(drained, vec![first, second]);
}

#[test]
fn rebind_and_drain_atomically_swaps_steering_and_drains_inbox() {
    let mailbox = AgentMailbox::new();
    let (tx1, _rx1) = steering_channel();
    _ = mailbox.register("bob", tx1);

    let pending = mailbox.send("alice", "bob", "before rebind").unwrap();

    let (tx2, mut rx2) = steering_channel();
    let drained = mailbox.rebind_and_drain("bob", tx2);
    assert_eq!(drained, vec![pending]);
    assert_eq!(mailbox.drain_inbox("bob"), Vec::<PeerMessage>::new());

    let after = mailbox.send("alice", "bob", "after rebind").unwrap();
    let (steering_msg, mode) = rx2
        .try_recv()
        .expect("rebound steering sender should receive subsequent messages");
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(steering_msg.text, "[Message from alice]: after rebind");
    assert_eq!(mailbox.drain_inbox("bob"), vec![after]);
}

#[test]
fn send_rejects_empty_body_and_unknown_peer() {
    let mailbox = AgentMailbox::new();
    let (tx, _rx) = steering_channel();
    _ = mailbox.register("bob", tx);

    assert_eq!(
        mailbox.send("alice", "bob", "   \n\t  "),
        Err(MailboxError::EmptyBody)
    );
    assert_eq!(
        mailbox.send("alice", "missing", "hello"),
        Err(MailboxError::UnknownPeer("missing".to_owned()))
    );
}

#[test]
fn broadcast_skips_sender_and_delivers_in_sorted_order() {
    let mailbox = AgentMailbox::new();
    let (tx_c, mut rx_c) = steering_channel();
    let (tx_a, mut rx_a) = steering_channel();
    let (tx_b, mut rx_b) = steering_channel();
    _ = mailbox.register("carol", tx_c);
    _ = mailbox.register("alice", tx_a);
    _ = mailbox.register("bob", tx_b);

    let sent = mailbox.broadcast("bob", "sync up");
    let recipients: Vec<&str> = sent.iter().map(|m| m.to.as_str()).collect();
    assert_eq!(recipients, vec!["alice", "carol"]);
    assert_eq!(mailbox.drain_inbox("bob"), Vec::<PeerMessage>::new());
    assert!(rx_b.try_recv().is_none());

    assert_eq!(mailbox.drain_inbox("alice").len(), 1);
    assert_eq!(mailbox.drain_inbox("carol").len(), 1);
    assert_eq!(
        rx_a.try_recv().unwrap().0.text,
        "[Message from bob]: sync up"
    );
    assert_eq!(
        rx_c.try_recv().unwrap().0.text,
        "[Message from bob]: sync up"
    );
    assert_eq!(mailbox.broadcast("bob", "   "), Vec::<PeerMessage>::new());
}

#[test]
fn list_peers_returns_sorted_names() {
    let mailbox = AgentMailbox::new();
    for name in ["zoe", "alice", "mike"] {
        let (tx, _rx) = steering_channel();
        _ = mailbox.register(name, tx);
    }
    assert_eq!(mailbox.list_peers(), vec!["alice", "mike", "zoe"]);
}

#[tokio::test]
async fn send_message_tool_supports_direct_broadcast_and_errors() {
    let mailbox = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    let (tx_b, _rx_b) = steering_channel();
    let (tx_c, _rx_c) = steering_channel();
    _ = mailbox.register("alice", tx_a);
    _ = mailbox.register("bob", tx_b);
    _ = mailbox.register("carol", tx_c);

    let tool = SendMessageTool::new(Arc::clone(&mailbox), "alice");
    let ctx = ToolContext::new(".");
    assert_eq!(tool.spec().name, SEND_MESSAGE_TOOL_NAME);

    let direct = tool
        .execute(&ctx, json!({ "to": "bob", "body": "hello bob" }))
        .await
        .unwrap();
    assert!(!direct.is_error);
    assert!(direct.content.contains("bob"));
    assert_eq!(mailbox.drain_inbox("bob").len(), 1);

    let broadcast = tool
        .execute(&ctx, json!({ "to": "*", "body": "hello all" }))
        .await
        .unwrap();
    assert!(!broadcast.is_error);
    assert!(broadcast.content.contains("bob, carol"));
    assert_eq!(mailbox.drain_inbox("alice"), Vec::<PeerMessage>::new());
    assert_eq!(mailbox.drain_inbox("bob").len(), 1);
    assert_eq!(mailbox.drain_inbox("carol").len(), 1);

    let unknown = tool
        .execute(&ctx, json!({ "to": "ghost", "body": "boo" }))
        .await
        .unwrap();
    assert!(unknown.is_error);
    assert!(unknown.content.contains("unknown peer `ghost`"));

    let blank = tool
        .execute(&ctx, json!({ "to": "bob", "body": "   " }))
        .await;
    assert!(matches!(blank, Err(ToolError::InvalidArgs(_))));
}

#[tokio::test]
async fn list_peers_tool_returns_sorted_peers_and_validates_args() {
    let mailbox = Arc::new(AgentMailbox::new());
    let tool = ListPeersTool::new(Arc::clone(&mailbox));
    let ctx = ToolContext::new(".");
    assert_eq!(tool.spec().name, LIST_PEERS_TOOL_NAME);

    let empty = tool.execute(&ctx, json!({})).await.unwrap();
    assert!(!empty.is_error);
    assert!(empty.content.contains("No peers"));

    for name in ["charlie", "alpha", "bravo"] {
        let (tx, _rx) = steering_channel();
        _ = mailbox.register(name, tx);
    }

    let listed = tool.execute(&ctx, json!({})).await.unwrap();
    assert!(!listed.is_error);
    assert_eq!(listed.content, "alpha\nbravo\ncharlie");

    let bad = tool.execute(&ctx, json!({ "extra": true })).await;
    assert!(matches!(bad, Err(ToolError::InvalidArgs(_))));
}

#[test]
fn peer_registry_socket_path_guards_sun_path_limit() {
    let short_dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(short_dir.path().to_path_buf());
    let short = registry.socket_path("session-1");
    assert!(short.ends_with("session-1.sock"));

    let long_id = "s".repeat(120);
    let hashed = registry.socket_path(&long_id);
    assert!(
        hashed.as_os_str().as_encoded_bytes().len() <= 104,
        "hashed socket path should fit within macOS sun_path limit: {}",
        hashed.display()
    );
    let file_name = hashed
        .file_name()
        .and_then(|name| name.to_str())
        .expect("utf8 socket filename");
    assert_eq!(
        hashed.extension().and_then(|ext| ext.to_str()),
        Some("sock")
    );
    assert_eq!(file_name.len(), 16 + ".sock".len());
}

#[test]
fn detect_repo_root_handles_git_dir_worktree_file_and_non_git() {
    let dir = tempfile::tempdir().expect("tempdir");
    let non_git = dir.path().join("plain").join("nested");
    std::fs::create_dir_all(&non_git).expect("create plain dir");
    assert_eq!(detect_repo_root(&non_git), None);

    let repo_dir = dir.path().join("repo");
    let nested = repo_dir.join("a").join("b");
    std::fs::create_dir_all(repo_dir.join(".git")).expect("create .git dir");
    std::fs::create_dir_all(&nested).expect("create nested dir");
    assert_eq!(detect_repo_root(&nested), Some(repo_dir));

    let wt_dir = dir.path().join("worktree");
    let wt_nested = wt_dir.join("src");
    std::fs::create_dir_all(&wt_nested).expect("create worktree subdir");
    std::fs::write(wt_dir.join(".git"), "gitdir: /tmp/fake\n").expect("write .git file");
    assert_eq!(detect_repo_root(&wt_nested), Some(wt_dir));
}

fn assert_unix_mode(path: &std::path::Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt as _;

    let mode = std::fs::metadata(path)
        .expect("path metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, expected, "unexpected mode for {}", path.display());
}

#[tokio::test]
async fn cross_process_ipc_sets_private_modes_discovers_and_cleans_up() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry_dir = dir.path().join("peers");
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    std::fs::create_dir_all(repo_a.join(".git")).expect("create repo-a .git");
    std::fs::create_dir_all(repo_b.join(".git")).expect("create repo-b .git");

    let mailbox_a = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    let (tx_teammate, _rx_teammate) = steering_channel();
    _ = mailbox_a.register(ROOT_PEER_ID, tx_a);
    _ = mailbox_a.register("teammate", tx_teammate);

    let mailbox_b = Arc::new(AgentMailbox::new());
    let (tx_b, _rx_b) = steering_channel();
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

    let registry = PeerRegistry::new(registry_dir);
    assert_unix_mode(registry.dir(), 0o700);
    assert_unix_mode(&handle_a.record().socket_path, 0o600);
    assert_unix_mode(&registry.record_path("session-a"), 0o600);

    let ctx = ToolContext::new(".");
    let listed = ListPeersTool::new(Arc::clone(&mailbox_a))
        .execute(&ctx, json!({}))
        .await
        .expect("list_peers tool");
    assert!(!listed.is_error);
    assert!(listed.content.contains("root"));
    assert!(listed.content.contains("teammate"));
    assert!(listed.content.contains("session:session-b"));
    assert!(listed.content.contains("repo: repo-b"));
    assert!(
        listed
            .content
            .contains(&format!("cwd: {}", repo_b.display()))
    );
    assert!(
        listed
            .content
            .contains(&format!("pid: {}", handle_b.record().pid))
    );
    assert!(listed.content.contains("title: Backend"));

    let record_b_path = registry.record_path("session-b");
    let socket_b_path = handle_b.record().socket_path.clone();
    handle_b.shutdown().await;
    assert!(!record_b_path.exists());
    assert!(!socket_b_path.exists());

    let gone_out = SendMessageTool::new(Arc::clone(&mailbox_a), ROOT_PEER_ID)
        .execute(
            &ctx,
            json!({ "to": "session:session-b", "body": "too late" }),
        )
        .await
        .expect("send to gone peer returns tool error output");
    assert!(gone_out.is_error);
    assert!(
        gone_out
            .content
            .contains("unknown peer `session:session-b`")
    );

    handle_a.shutdown().await;
}

#[tokio::test]
async fn cross_process_ipc_sends_with_attribution_and_isolates_broadcast() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry_dir = dir.path().join("peers");
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    std::fs::create_dir_all(repo_a.join(".git")).expect("create repo-a .git");
    std::fs::create_dir_all(repo_b.join(".git")).expect("create repo-b .git");

    let mailbox_a = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    let (tx_teammate, _rx_teammate) = steering_channel();
    _ = mailbox_a.register(ROOT_PEER_ID, tx_a);
    _ = mailbox_a.register("teammate", tx_teammate);

    let mailbox_b = Arc::new(AgentMailbox::new());
    let (tx_b, mut rx_b) = steering_channel();
    let notify_b = mailbox_b.register(ROOT_PEER_ID, tx_b);

    let handle_a = PeerSessionHandle::start(
        PeerRegistry::new(registry_dir.clone()),
        Arc::clone(&mailbox_a),
        ROOT_PEER_ID,
        "session-a",
        repo_a.clone(),
        Some("Frontend".to_owned()),
    )
    .expect("start handle_a");

    let handle_b = PeerSessionHandle::start(
        PeerRegistry::new(registry_dir),
        Arc::clone(&mailbox_b),
        ROOT_PEER_ID,
        "session-b",
        repo_b,
        Some("Backend".to_owned()),
    )
    .expect("start handle_b");

    let ctx = ToolContext::new(".");
    let send_tool = SendMessageTool::new(Arc::clone(&mailbox_a), ROOT_PEER_ID);

    let broadcast_out = send_tool
        .execute(
            &ctx,
            json!({ "to": BROADCAST_RECIPIENT, "body": "local only" }),
        )
        .await
        .expect("broadcast tool");
    assert!(!broadcast_out.is_error);
    assert!(broadcast_out.content.contains("teammate"));
    assert_eq!(mailbox_a.drain_inbox("teammate").len(), 1);
    assert_eq!(
        mailbox_b.drain_inbox(ROOT_PEER_ID),
        Vec::<PeerMessage>::new()
    );

    let notified = notify_b.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    let send_out = send_tool
        .execute(
            &ctx,
            json!({ "to": "session:session-b", "body": "please rebase" }),
        )
        .await
        .expect("cross-process send tool");
    assert!(!send_out.is_error);
    assert!(send_out.content.contains("session:session-b"));

    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("cross-process send should wake recipient Notify");

    let (steering_msg, mode) = rx_b.try_recv().expect("steering message enqueued");
    assert_eq!(mode, SteeringMode::Queue);
    assert!(
        steering_msg
            .text
            .contains("[Message from session:session-a")
    );
    assert!(steering_msg.text.contains("repo: repo-a"));
    assert!(steering_msg.text.contains("please rebase"));

    let inbox_b = mailbox_b.drain_inbox(ROOT_PEER_ID);
    assert_eq!(inbox_b.len(), 1);
    assert_eq!(inbox_b[0].from, "session:session-a");
    assert_eq!(
        inbox_b[0]
            .sender_meta
            .as_ref()
            .and_then(|meta| meta.repo_root.as_ref()),
        Some(&repo_a)
    );

    handle_b.shutdown().await;
    handle_a.shutdown().await;
}

#[tokio::test]
async fn cross_process_send_reports_unreachable_and_prunes_stale_peer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry_dir = dir.path().join("peers");
    let mailbox = Arc::new(AgentMailbox::new());
    let (tx, _rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx);

    let handle = PeerSessionHandle::start(
        PeerRegistry::new(registry_dir.clone()),
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "session-sender",
        dir.path().to_path_buf(),
        None,
    )
    .expect("start sender handle");

    let registry = PeerRegistry::new(registry_dir);
    let refused_sock = registry.socket_path("stale-target");
    {
        let _listener =
            std::os::unix::net::UnixListener::bind(&refused_sock).expect("bind temp unix socket");
    }
    let stale_record = PeerSessionRecord {
        session_id: "stale-target".to_owned(),
        pid: std::process::id(),
        socket_path: refused_sock.clone(),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 1,
    };
    let stale_path = registry.record_path("stale-target");
    std::fs::write(
        &stale_path,
        serde_json::to_vec(&stale_record).expect("serialize stale record"),
    )
    .expect("write stale record");

    let send_tool = SendMessageTool::new(Arc::clone(&mailbox), ROOT_PEER_ID);
    let output = send_tool
        .execute(
            &ToolContext::new("."),
            json!({ "to": "session:stale-target", "body": "ping" }),
        )
        .await
        .expect("send_tool should return structured error");
    assert!(output.is_error);
    assert!(
        output
            .content
            .contains("unreachable peer `session:stale-target`")
    );
    assert!(
        !stale_path.exists(),
        "unreachable send should prune stale record"
    );
    assert!(
        !refused_sock.exists(),
        "unreachable send should prune stale socket"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn peer_registry_prunes_stale_entries_on_dead_pid_and_refused_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().to_path_buf());

    let dead_record = PeerSessionRecord {
        session_id: "stale-dead".to_owned(),
        pid: 0,
        socket_path: dir.path().join("stale-dead.sock"),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 1,
    };
    let dead_path = registry.record_path("stale-dead");
    std::fs::write(
        &dead_path,
        serde_json::to_vec(&dead_record).expect("serialize dead record"),
    )
    .expect("write dead record");

    let refused_sock = dir.path().join("stale-refused.sock");
    {
        let _listener =
            std::os::unix::net::UnixListener::bind(&refused_sock).expect("bind temp unix socket");
    }
    let refused_record = PeerSessionRecord {
        session_id: "stale-refused".to_owned(),
        pid: std::process::id(),
        socket_path: refused_sock.clone(),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 2,
    };
    let refused_path = registry.record_path("stale-refused");
    std::fs::write(
        &refused_path,
        serde_json::to_vec(&refused_record).expect("serialize refused record"),
    )
    .expect("write refused record");

    let live = registry.discover_live().await.expect("discover_live");
    assert_eq!(live, Vec::<PeerSessionRecord>::new());
    assert!(!dead_path.exists(), "dead PID record should be pruned");
    assert!(
        !refused_path.exists(),
        "connection-refused record should be pruned"
    );
    assert!(
        !refused_sock.exists(),
        "connection-refused socket should be pruned"
    );
}

#[test]
fn rebind_and_replay_forwards_unread_mail_while_preserving_inbox_until_pruned() {
    let mailbox = AgentMailbox::new();
    let (tx1, _rx1) = steering_channel();
    _ = mailbox.register("bob", tx1);

    let first = mailbox.send("alice", "bob", "first unread").unwrap();
    let second = mailbox.send("alice", "bob", "second unread").unwrap();

    let (tx2, mut rx2) = steering_channel();
    mailbox.rebind_and_replay("bob", tx2);

    let (replayed_first, mode1) = rx2.try_recv().expect("first unread replayed");
    assert_eq!(mode1, SteeringMode::Queue);
    assert_eq!(replayed_first.text, "[Message from alice]: first unread");
    let (replayed_second, mode2) = rx2.try_recv().expect("second unread replayed");
    assert_eq!(mode2, SteeringMode::Queue);
    assert_eq!(replayed_second.text, "[Message from alice]: second unread");

    mailbox.prune_inbox_prefix("bob", 1);
    assert_eq!(mailbox.drain_inbox("bob"), vec![second]);
    assert_eq!(first.body, "first unread");
}

#[tokio::test]
async fn peer_session_handle_cleanup_preserves_newer_same_id_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));

    let mailbox = Arc::new(AgentMailbox::new());
    let (tx, _rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx);

    let handle_old = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "shared-session",
        dir.path().to_path_buf(),
        Some("Old".to_owned()),
    )
    .expect("start handle_old");

    let record_path = registry.record_path("shared-session");
    let socket_path = handle_old.record().socket_path.clone();

    let mut newer = handle_old.record().clone();
    newer.started_at_ms += 1;
    newer.title = Some("Newer".to_owned());
    std::fs::write(
        &record_path,
        serde_json::to_vec(&newer).expect("serialize newer record"),
    )
    .expect("overwrite record with newer handle metadata");

    handle_old.shutdown().await;

    assert!(
        record_path.exists(),
        "older handle shutdown must not unlink newer session's record"
    );
    assert!(
        socket_path.exists(),
        "older handle shutdown must not unlink newer session's socket"
    );
    let on_disk = registry
        .read_record("shared-session")
        .expect("read newer record")
        .expect("newer record should remain on disk");
    assert_eq!(on_disk.started_at_ms, newer.started_at_ms);
    assert_eq!(on_disk.title.as_deref(), Some("Newer"));
}
