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
