use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};

use super::*;
use crate::agent::steering_channel;
use crate::message::ContentBlock;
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
    assert_eq!(
        steering_text(&steering_msg),
        "[Message from alice]: check the logs"
    );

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
    assert_eq!(
        steering_text(&steering_msg),
        "[Message from alice]: after reregister"
    );

    let drained = mailbox.drain_inbox("bob");
    assert_eq!(drained, vec![first, second]);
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
        steering_text(&rx_a.try_recv().unwrap().0),
        "[Message from bob]: sync up"
    );
    assert_eq!(
        steering_text(&rx_c.try_recv().unwrap().0),
        "[Message from bob]: sync up"
    );
    assert_eq!(mailbox.broadcast("bob", "   "), Vec::<PeerMessage>::new());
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
    let hashed_display = hashed.display();
    assert!(
        hashed.as_os_str().as_encoded_bytes().len() <= 104,
        "hashed socket path should fit within macOS sun_path limit: {hashed_display}"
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
    let repo_b_display = repo_b.display();
    let pid_b = handle_b.record().pid;
    assert!(listed.content.contains(&format!("cwd: {repo_b_display}")));
    assert!(listed.content.contains(&format!("pid: {pid_b}")));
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
    let body = steering_text(&steering_msg);
    assert!(body.contains("[Message from session:session-a"));
    assert!(body.contains("repo: repo-a"));
    assert!(body.contains("please rebase"));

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
    assert_eq!(
        steering_text(&replayed_first),
        "[Message from alice]: first unread"
    );
    let (replayed_second, mode2) = rx2.try_recv().expect("second unread replayed");
    assert_eq!(mode2, SteeringMode::Queue);
    assert_eq!(
        steering_text(&replayed_second),
        "[Message from alice]: second unread"
    );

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

    let duplicate = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "shared-session",
        dir.path().to_path_buf(),
        Some("Duplicate".to_owned()),
    );
    assert!(
        matches!(duplicate, Err(ref err) if err.kind() == std::io::ErrorKind::AddrInUse),
        "live socket lock must prevent a duplicate handle from hijacking the same socket"
    );

    let record_path = registry.record_path("shared-session");
    let old_socket_path = handle_old.record().socket_path.clone();
    let newer_socket_path = registry.socket_path("newer-session");
    std::fs::write(&newer_socket_path, b"").expect("create placeholder newer socket");

    let mut newer = handle_old.record().clone();
    newer.socket_path = newer_socket_path.clone();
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
        newer_socket_path.exists(),
        "older handle shutdown must not unlink newer session's distinct socket"
    );
    assert!(
        !old_socket_path.exists(),
        "older handle shutdown must still unlink its own exclusively locked socket"
    );
    let on_disk = registry
        .read_record("shared-session")
        .expect("read newer record")
        .expect("newer record should remain on disk");
    assert_eq!(on_disk.started_at_ms, newer.started_at_ms);
    assert_eq!(on_disk.socket_path, newer_socket_path);
    assert_eq!(on_disk.title.as_deref(), Some("Newer"));
}

#[tokio::test]
async fn peer_registry_prune_stale_cleans_orphaned_locks_without_touching_live_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));
    let mailbox = Arc::new(AgentMailbox::new());
    let (tx, _rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx);

    let live_handle = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "live-session",
        dir.path().to_path_buf(),
        None,
    )
    .expect("start live handle");
    let live_lock = ox_sys::fs::lock_path_for(&live_handle.record().socket_path);
    assert!(live_lock.exists());

    let gone_handle = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "gone-session",
        dir.path().to_path_buf(),
        None,
    )
    .expect("start gone handle");
    let gone_lock = ox_sys::fs::lock_path_for(&gone_handle.record().socket_path);
    gone_handle.shutdown().await;
    assert!(gone_lock.exists(), "SocketGuard leaves unlocked .lock file");

    registry.prune_stale("unrelated-stale", None);

    assert!(
        !gone_lock.exists(),
        "prune_stale should remove orphaned unlocked .sock.lock files"
    );
    assert!(
        live_lock.exists(),
        "prune_stale must not remove a live handle's .sock.lock file"
    );

    live_handle.shutdown().await;
}

#[tokio::test]
async fn peer_ipc_wire_handles_bad_json_oversized_invalid_utf8_crlf_and_eof() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));
    let mailbox = Arc::new(AgentMailbox::new());
    let (tx, _rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx);

    let handle = PeerSessionHandle::start(
        registry,
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
        "wire-server",
        dir.path().to_path_buf(),
        None,
    )
    .expect("start wire server");
    let sock = handle.record().socket_path.clone();

    let send_raw = |payload: Vec<u8>| {
        let sock = sock.clone();
        async move {
            let mut stream = UnixStream::connect(&sock).await.expect("connect");
            stream.write_all(&payload).await.expect("write payload");
            stream.flush().await.expect("flush payload");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.expect("read reply");
            assert!(n > 0, "expected wire response");
            serde_json::from_str::<serde_json::Value>(&line).expect("valid JSON response")
        }
    };

    let bad_json = send_raw(b"{not-json\n".to_vec()).await;
    assert_eq!(bad_json["status"], "error");
    assert_eq!(bad_json["code"], "bad_request");

    let mut oversized = vec![b'a'; 256 * 1024 + 16];
    oversized.push(b'\n');
    let oversized_reply = send_raw(oversized).await;
    assert_eq!(oversized_reply["status"], "error");
    assert_eq!(oversized_reply["code"], "bad_request");
    assert!(
        oversized_reply["message"]
            .as_str()
            .unwrap_or_default()
            .contains("exceeds")
    );

    let invalid_utf8 = send_raw(vec![0xff, 0xfe, b'\n']).await;
    assert_eq!(invalid_utf8["status"], "error");
    assert_eq!(invalid_utf8["code"], "bad_request");

    let crlf_ping = send_raw(b"{\"op\":\"ping\"}\r\n".to_vec()).await;
    assert_eq!(crlf_ping["status"], "ok");

    let eof_stream = UnixStream::connect(&sock).await.expect("connect eof");
    drop(eof_stream);

    mailbox.unregister(ROOT_PEER_ID);
    let sender = PeerSenderMeta {
        session_id: "caller".to_owned(),
        pid: std::process::id(),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
    };
    let send_err = PeerRegistry::new(dir.path().join("peers"))
        .send_message("wire-server", sender, "hello".to_owned())
        .await
        .expect_err("unregistered target peer must return delivery_failed");
    assert!(matches!(
        send_err,
        MailboxError::UnreachablePeer { ref reason, .. } if reason.contains("delivery_failed")
    ));

    let record_path = PeerRegistry::new(dir.path().join("peers")).record_path("wire-server");
    drop(handle);
    assert!(!record_path.exists());
    assert!(!sock.exists());
}

#[tokio::test]
async fn peer_registry_discover_handles_corrupt_missing_socket_and_unresponsive_peers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));
    std::fs::create_dir_all(registry.dir()).expect("create registry dir");

    let corrupt_path = registry.record_path("corrupt");
    std::fs::write(&corrupt_path, b"not json").expect("write corrupt record");

    let missing_sock_record = PeerSessionRecord {
        session_id: "missing-sock".to_owned(),
        pid: std::process::id(),
        socket_path: registry.dir().join("missing-sock.sock"),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 1,
    };
    let missing_sock_path = registry.record_path("missing-sock");
    std::fs::write(
        &missing_sock_path,
        serde_json::to_vec(&missing_sock_record).expect("serialize missing-sock"),
    )
    .expect("write missing-sock record");

    let eof_sock = registry.socket_path("eof-peer");
    let eof_listener = UnixListener::bind(&eof_sock).expect("bind eof listener");
    let eof_task = tokio::spawn(async move {
        if let Ok((stream, _)) = eof_listener.accept().await {
            drop(stream);
        }
    });
    let eof_record = PeerSessionRecord {
        session_id: "eof-peer".to_owned(),
        pid: std::process::id(),
        socket_path: eof_sock,
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 2,
    };
    std::fs::write(
        registry.record_path("eof-peer"),
        serde_json::to_vec(&eof_record).expect("serialize eof record"),
    )
    .expect("write eof record");

    let err_sock = registry.socket_path("err-peer");
    let err_listener = UnixListener::bind(&err_sock).expect("bind err listener");
    let err_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = err_listener.accept().await {
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            _ = reader.read_line(&mut line).await;
            _ = stream
                .write_all(b"{\"status\":\"error\",\"code\":\"denied\",\"message\":\"nope\"}\n")
                .await;
        }
    });
    let err_record = PeerSessionRecord {
        session_id: "err-peer".to_owned(),
        pid: std::process::id(),
        socket_path: err_sock,
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 3,
    };
    std::fs::write(
        registry.record_path("err-peer"),
        serde_json::to_vec(&err_record).expect("serialize err record"),
    )
    .expect("write err record");

    let live = registry.discover_live().await.expect("discover_live");
    assert_eq!(live, Vec::<PeerSessionRecord>::new());
    assert!(!missing_sock_path.exists());
    assert!(corrupt_path.exists());
    eof_task.await.expect("eof task");
    err_task.await.expect("err task");
}

#[tokio::test]
async fn peer_registry_validates_unsafe_ids_and_send_error_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));
    std::fs::create_dir_all(registry.dir()).expect("create registry dir");

    let mailbox = Arc::new(AgentMailbox::new());
    let bad_start = PeerSessionHandle::start(
        registry.clone(),
        mailbox,
        ROOT_PEER_ID,
        "../escape",
        dir.path().to_path_buf(),
        None,
    );
    assert!(matches!(
        bad_start,
        Err(ref err) if err.kind() == std::io::ErrorKind::InvalidInput
    ));

    assert!(
        registry
            .read_record("../escape")
            .expect("unsafe id")
            .is_none()
    );

    let corrupt_path = registry.record_path("corrupt");
    std::fs::write(&corrupt_path, b"not json").expect("write corrupt record");
    assert!(registry.read_record("corrupt").is_err());

    let sender = PeerSenderMeta {
        session_id: "sender".to_owned(),
        pid: std::process::id(),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
    };
    assert_eq!(
        registry
            .send_message("corrupt", sender.clone(), "   ".to_owned())
            .await,
        Err(MailboxError::EmptyBody)
    );
    assert_eq!(
        registry
            .send_message("../bad", sender.clone(), "hi".to_owned())
            .await,
        Err(MailboxError::UnknownPeer("session:../bad".to_owned()))
    );
    assert!(matches!(
        registry
            .send_message("corrupt", sender.clone(), "hi".to_owned())
            .await,
        Err(MailboxError::UnreachablePeer { .. })
    ));

    let dead_record = PeerSessionRecord {
        session_id: "dead-send".to_owned(),
        pid: 0,
        socket_path: registry.socket_path("dead-send"),
        cwd: dir.path().to_path_buf(),
        repo_root: None,
        title: None,
        started_at_ms: 4,
    };
    let dead_path = registry.record_path("dead-send");
    std::fs::write(
        &dead_path,
        serde_json::to_vec(&dead_record).expect("serialize dead record"),
    )
    .expect("write dead record");
    assert!(matches!(
        registry
            .send_message("dead-send", sender, "hi".to_owned())
            .await,
        Err(MailboxError::UnreachablePeer { .. })
    ));
    assert!(!dead_path.exists());

    registry.prune_stale("corrupt", None);
    assert!(!corrupt_path.exists());
}

#[test]
fn peer_metadata_formatting_and_list_helpers_cover_repo_and_non_repo_cases() {
    let meta_no_repo = PeerSenderMeta {
        session_id: "s1".to_owned(),
        pid: 42,
        cwd: std::path::PathBuf::from("/workspace/plain"),
        repo_root: None,
        title: None,
    };
    let msg = PeerMessage {
        id: 1,
        from: "session:s1".to_owned(),
        to: ROOT_PEER_ID.to_owned(),
        body: "ping".to_owned(),
        timestamp_ms: 1,
        sender_meta: Some(meta_no_repo),
        notification: None,
    };
    assert_eq!(
        msg.format_for_agent(),
        "[Message from session:s1 (cwd: /workspace/plain, pid: 42)]: ping"
    );

    let record = PeerSessionRecord {
        session_id: "s2".to_owned(),
        pid: 99,
        socket_path: std::path::PathBuf::from("/tmp/s2.sock"),
        cwd: std::path::PathBuf::from("/workspace/app"),
        repo_root: Some(std::path::PathBuf::from("/workspace/app")),
        title: Some("API".to_owned()),
        started_at_ms: 10,
    };
    let info = record.to_peer_session_info();
    assert_eq!(info.peer_id, "session:s2");
    assert_eq!(info.repo_root, record.repo_root);
    assert_eq!(record.repo_name(), Some("app"));

    let list = PeerList {
        local: vec!["worker".to_owned(), "root".to_owned()],
        sessions: vec![record],
    };
    assert_eq!(list.all_peer_ids(), vec!["root", "session:s2", "worker"]);

    let batch = [
        PeerMessage {
            id: 2,
            from: "lead".to_owned(),
            to: "worker".to_owned(),
            body: "first".to_owned(),
            timestamp_ms: 2,
            sender_meta: None,
            notification: None,
        },
        PeerMessage {
            id: 3,
            from: "lead".to_owned(),
            to: "worker".to_owned(),
            body: "second".to_owned(),
            timestamp_ms: 3,
            sender_meta: None,
            notification: None,
        },
    ];
    assert_eq!(
        PeerMessage::format_messages_for_agent(&batch),
        "[Message from lead]: first\n\n[Message from lead]: second"
    );
}

#[tokio::test]
async fn peer_session_handle_update_session_moves_record_and_updates_bridge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = PeerRegistry::new(dir.path().join("peers"));

    let mailbox_a = Arc::new(AgentMailbox::new());
    let (tx_a, _rx_a) = steering_channel();
    _ = mailbox_a.register(ROOT_PEER_ID, tx_a);

    let mailbox_b = Arc::new(AgentMailbox::new());
    let (tx_b, _rx_b) = steering_channel();
    _ = mailbox_b.register(ROOT_PEER_ID, tx_b);

    let mut handle_a = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox_a),
        ROOT_PEER_ID,
        "session-old",
        dir.path().to_path_buf(),
        Some("Old Title".to_owned()),
    )
    .expect("start handle_a");

    let handle_b = PeerSessionHandle::start(
        registry.clone(),
        Arc::clone(&mailbox_b),
        ROOT_PEER_ID,
        "session-other",
        dir.path().to_path_buf(),
        Some("Other".to_owned()),
    )
    .expect("start handle_b");

    let orig_socket = handle_a.record().socket_path.clone();
    let orig_pid = handle_a.record().pid;
    let orig_started = handle_a.record().started_at_ms;

    let err = handle_a
        .update_session("../bad", None)
        .expect_err("unsafe session id must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    handle_a
        .update_session("session-new", Some("New Title".to_owned()))
        .expect("update_session");

    assert!(!registry.record_path("session-old").exists());
    assert!(registry.record_path("session-new").exists());
    assert_eq!(handle_a.record().session_id, "session-new");
    assert_eq!(handle_a.record().title.as_deref(), Some("New Title"));
    assert_eq!(handle_a.record().socket_path, orig_socket);
    assert_eq!(handle_a.record().pid, orig_pid);
    assert_eq!(handle_a.record().started_at_ms, orig_started);

    let persisted = registry
        .read_record("session-new")
        .expect("read new record")
        .expect("new record exists");
    assert_eq!(&persisted, handle_a.record());

    let bridge = mailbox_a.peer_bridge().expect("bridge updated");
    assert_eq!(bridge.local_sender().session_id, "session-new");
    assert_eq!(bridge.local_sender().title.as_deref(), Some("New Title"));

    let others_from_a = bridge.discover_other_sessions().await;
    assert_eq!(others_from_a.len(), 1);
    assert_eq!(others_from_a[0].session_id, "session-other");

    mailbox_b
        .send_any(ROOT_PEER_ID, "session:session-new", "ping new id")
        .await
        .expect("send to updated session id");
    let inbox = mailbox_a.drain_inbox(ROOT_PEER_ID);
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].body, "ping new id");

    handle_a.shutdown().await;
    handle_b.shutdown().await;
    assert!(!registry.record_path("session-new").exists());
    assert!(!orig_socket.exists());
}

#[test]
fn send_subagent_notification_propagates_metadata_to_steering_rebind_and_user_message() {
    let mailbox = AgentMailbox::new();
    let (tx1, mut rx1) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx1);

    let ok_note = crate::message::SubagentNotification {
        agent_name: "researcher-1".into(),
        description: "Audit auth".into(),
        status: crate::message::SubagentNotificationStatus::Completed,
        summary: "Found 2 issues".into(),
        detail: "Found 2 issues\n- token expiry".into(),
    };
    let err_note = crate::message::SubagentNotification {
        agent_name: "worker-2".into(),
        description: "Run tests".into(),
        status: crate::message::SubagentNotificationStatus::Failed,
        summary: "API error 429: Rate limit exceeded".into(),
        detail: r#"API error 429: {"error":{"message":"Rate limit exceeded"}}"#.into(),
    };

    let msg1 = mailbox
        .send_background_notification(
            "researcher-1",
            ROOT_PEER_ID,
            "Background subagent `researcher-1` completed:\n\nFound 2 issues",
            BackgroundNotification::Subagent(ok_note.clone()),
        )
        .expect("send ok notification");
    let msg2 = mailbox
        .send_background_notification(
            "worker-2",
            ROOT_PEER_ID,
            "Background subagent `worker-2` failed: rate limited",
            BackgroundNotification::Subagent(err_note.clone()),
        )
        .expect("send failed notification");

    let (steered1, _) = rx1.try_recv().expect("first steering");
    assert_eq!(
        steered1.display_metadata(),
        Some(&crate::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![BackgroundNotification::Subagent(ok_note.clone())],
        })
    );
    let (steered2, _) = rx1.try_recv().expect("second steering");
    assert_eq!(
        steered2.display_metadata(),
        Some(&crate::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![BackgroundNotification::Subagent(err_note.clone())],
        })
    );

    // Rebinding replays structured display metadata onto the new steering channel.
    let (tx2, mut rx2) = steering_channel();
    mailbox.rebind_and_replay(ROOT_PEER_ID, tx2);
    let (replayed1, _) = rx2.try_recv().expect("replayed first");
    assert_eq!(replayed1.display_metadata(), steered1.display_metadata());

    let batched = PeerMessage::to_user_message(&[msg1.clone(), msg2]);
    assert_eq!(
        batched.display_metadata(),
        Some(&crate::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![
                BackgroundNotification::Subagent(ok_note),
                BackgroundNotification::Subagent(err_note)
            ],
        })
    );

    let plain = mailbox
        .send("peer", ROOT_PEER_ID, "manual note")
        .expect("send plain");
    let mixed = PeerMessage::to_user_message(&[msg1, plain]);
    assert_eq!(mixed.display_metadata(), None);
    assert_eq!(PeerMessage::to_user_message(&[]).display_metadata(), None);
}

#[test]
fn send_task_notification_emits_background_notifications_for_single_and_mixed_batches() {
    let mailbox = AgentMailbox::new();
    let (tx, mut rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, tx);

    let subagent = crate::message::SubagentNotification {
        agent_name: "researcher-1".into(),
        description: "Audit".into(),
        status: crate::message::SubagentNotificationStatus::Completed,
        summary: "Done".into(),
        detail: "Full report".into(),
    };
    let task = crate::message::BackgroundTaskNotification {
        task_id: "bg-1".into(),
        kind: "bash".into(),
        label: "cargo test".into(),
        status: crate::plugin::TaskFinalState::Completed,
        exit_code: Some(0),
        duration_ms: Some(1500),
        detail: "all green".into(),
        output_path: Some("/tmp/bg-1.log".into()),
    };

    let sub_msg = mailbox
        .send_background_notification(
            "researcher-1",
            ROOT_PEER_ID,
            "done",
            BackgroundNotification::Subagent(subagent.clone()),
        )
        .expect("send subagent");
    let task_msg = mailbox
        .send_background_notification(
            "plugin:tools",
            ROOT_PEER_ID,
            "task done",
            BackgroundNotification::Task(task.clone()),
        )
        .expect("send task");

    let (steered_sub, _) = rx.try_recv().expect("subagent steering");
    assert_eq!(
        steered_sub.display_metadata(),
        Some(&crate::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![BackgroundNotification::Subagent(subagent.clone())],
        })
    );
    let (steered_task, _) = rx.try_recv().expect("task steering");
    assert_eq!(
        steered_task.display_metadata(),
        Some(&crate::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![crate::message::BackgroundNotification::Task(task.clone())],
        })
    );

    let mixed_batch = PeerMessage::to_user_message(&[sub_msg, task_msg]);
    assert_eq!(
        mixed_batch.display_metadata(),
        Some(&crate::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![
                crate::message::BackgroundNotification::Subagent(subagent),
                crate::message::BackgroundNotification::Task(task),
            ],
        })
    );
}

fn steering_text(msg: &SteeringMessage) -> &str {
    match msg.content.as_slice() {
        [ContentBlock::Text { text, .. }] => text.as_str(),
        other => panic!("expected single text steering block, got {other:?}"),
    }
}

fn assert_unix_mode(path: &std::path::Path, expected: u32) {
    let mode = std::fs::metadata(path)
        .expect("path metadata")
        .permissions()
        .mode()
        & 0o777;
    let path_display = path.display();
    assert_eq!(mode, expected, "unexpected mode for {path_display}");
}
