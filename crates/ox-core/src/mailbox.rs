//! Peer-to-peer agent mailbox and messaging tools for coordinated teammates and sessions.

mod ipc;
mod tools;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ox_sys::sync::lock_unpoisoned;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Notify;

use crate::agent::{SteeringMessage, SteeringMode, SteeringSender};
use crate::message::{BackgroundNotification, Message, MessageDisplay};

pub use self::ipc::{
    PeerBridge, PeerList, PeerRegistry, PeerSenderMeta, PeerSessionHandle, PeerSessionRecord,
    detect_repo_root,
};
pub use self::tools::{
    BROADCAST_RECIPIENT, LIST_PEERS_TOOL_NAME, ListPeersTool, SEND_MESSAGE_TOOL_NAME,
    SendMessageTool,
};

/// Prefix identifying cross-process `ox` session peers (`session:<session_id>`).
pub(crate) const SESSION_PEER_PREFIX: &str = "session:";

/// Peer identifier used by the root agent within a process mailbox.
pub const ROOT_PEER_ID: &str = "root";

/// Returns the registered mailbox name embedded in a teammate or subagent ID.
#[must_use]
pub fn peer_name_from_agent_id(agent_id: &str) -> Option<&str> {
    agent_id
        .strip_prefix("teammate:")
        .or_else(|| agent_id.strip_prefix("subagent:"))
        .filter(|name| !name.is_empty())
}

/// Message exchanged between two registered peers in an [`AgentMailbox`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerMessage {
    /// Monotonically increasing message identifier within the mailbox.
    pub id: u64,
    /// Sender peer identifier.
    pub from: String,
    /// Recipient peer identifier.
    pub to: String,
    /// Message text payload.
    pub body: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub timestamp_ms: i64,
    /// Sender session metadata attached to cross-process peer messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_meta: Option<PeerSenderMeta>,
    /// Structured display metadata for background subagent or plugin task notifications.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notification: Option<BackgroundNotification>,
}

impl PeerMessage {
    /// Formats this message as a user prompt or mid-stream steering entry for the recipient agent.
    #[must_use]
    pub fn format_for_agent(&self) -> String {
        let from = &self.from;
        let body = &self.body;
        if let Some(meta) = &self.sender_meta {
            let details = format_peer_details(meta.repo_name(), &meta.cwd, meta.pid, None);
            format!("[Message from {from} ({details})]: {body}")
        } else {
            format!("[Message from {from}]: {body}")
        }
    }

    /// Formats a batch of peer messages into a single user prompt separated by blank lines.
    #[must_use]
    pub fn format_messages_for_agent(messages: &[Self]) -> String {
        messages
            .iter()
            .map(Self::format_for_agent)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Converts this peer message into a mid-stream [`SteeringMessage`], preserving any attached
    /// structured background notification metadata.
    #[must_use]
    pub fn to_steering_message(&self) -> SteeringMessage {
        let mut msg = SteeringMessage::peer_mail(self.format_for_agent());
        if let Some(notification) = &self.notification {
            msg = msg.with_display(MessageDisplay::BackgroundNotifications {
                notifications: vec![notification.clone()],
            });
        }
        msg
    }

    /// Formats a batch of peer messages into a user [`Message`], attaching structured notification
    /// display metadata when `messages` is non-empty and every entry carries a notification.
    #[must_use]
    pub fn to_user_message(messages: &[Self]) -> Message {
        let mut message = Message::user(Self::format_messages_for_agent(messages));
        if !messages.is_empty()
            && let Some(notifications) = messages
                .iter()
                .map(|msg| msg.notification.clone())
                .collect::<Option<Vec<_>>>()
        {
            message =
                message.with_display(MessageDisplay::BackgroundNotifications { notifications });
        }
        message
    }
}

/// Formats cross-process peer metadata into a comma-separated summary.
pub(crate) fn format_peer_details(
    repo_name: Option<&str>,
    cwd: &Path,
    pid: u32,
    title: Option<&str>,
) -> String {
    let mut details = Vec::with_capacity(4);
    if let Some(name) = repo_name {
        details.push(format!("repo: {name}"));
    }
    let cwd = cwd.display();
    details.push(format!("cwd: {cwd}"));
    details.push(format!("pid: {pid}"));
    if let Some(title) = title {
        details.push(format!("title: {title}"));
    }
    details.join(", ")
}

/// Errors returned when delivering a peer message through an [`AgentMailbox`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MailboxError {
    /// Target peer identifier is not currently registered in the mailbox.
    #[error("unknown peer `{0}`")]
    UnknownPeer(String),

    /// External peer session could not be reached over its local IPC socket.
    #[error("unreachable peer `{peer}`: {reason}")]
    UnreachablePeer {
        /// Target peer identifier.
        peer: String,
        /// Human-readable transport or liveness failure reason.
        reason: String,
    },

    /// Message body was empty or contained only whitespace.
    #[error("message body must not be empty")]
    EmptyBody,
}

struct PeerSlot {
    steering: SteeringSender,
    notify: Arc<Notify>,
    inbox: VecDeque<PeerMessage>,
}

#[derive(Default)]
struct MailboxInner {
    next_id: u64,
    peers: BTreeMap<String, PeerSlot>,
    bridge: Option<Arc<PeerBridge>>,
}

/// Shared in-memory mailbox coordinating message delivery between registered peer agents.
///
/// Direct sends and broadcasts store messages in each recipient's inbox, enqueue them on the
/// recipient's [`SteeringSender`] with [`SteeringMode::Queue`] for mid-turn delivery, and notify
/// the recipient's [`Notify`] handle to wake idle peers.
#[derive(Default, Clone)]
pub struct AgentMailbox {
    inner: Arc<Mutex<MailboxInner>>,
}

impl fmt::Debug for AgentMailbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = lock_unpoisoned(&self.inner);
        f.debug_struct("AgentMailbox")
            .field("peers", &inner.peers.keys().collect::<Vec<_>>())
            .field("has_bridge", &inner.bridge.is_some())
            .finish()
    }
}

impl AgentMailbox {
    /// Creates an empty [`AgentMailbox`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches or clears the cross-process [`PeerBridge`] on this mailbox.
    pub fn set_peer_bridge(&self, bridge: Option<Arc<PeerBridge>>) {
        lock_unpoisoned(&self.inner).bridge = bridge;
    }

    /// Returns the attached cross-process [`PeerBridge`], if any.
    #[must_use]
    pub fn peer_bridge(&self) -> Option<Arc<PeerBridge>> {
        lock_unpoisoned(&self.inner).bridge.clone()
    }

    /// Registers `peer_id` with `steering` and returns the [`Notify`] handle woken on new mail.
    ///
    /// Re-registering an existing peer replaces its [`SteeringSender`] while preserving its
    /// [`Notify`] handle and any unread inbox messages.
    pub fn register(&self, peer_id: impl Into<String>, steering: SteeringSender) -> Arc<Notify> {
        let peer_id = peer_id.into();
        let mut inner = lock_unpoisoned(&self.inner);
        if let Some(slot) = inner.peers.get_mut(&peer_id) {
            slot.steering = steering;
            Arc::clone(&slot.notify)
        } else {
            let notify = Arc::new(Notify::new());
            inner.peers.insert(
                peer_id,
                PeerSlot {
                    steering,
                    notify: Arc::clone(&notify),
                    inbox: VecDeque::new(),
                },
            );
            notify
        }
    }

    /// Returns the [`Notify`] handle woken on new mail for `peer_id`, if registered.
    #[must_use]
    pub fn peer_notify(&self, peer_id: &str) -> Option<Arc<Notify>> {
        lock_unpoisoned(&self.inner)
            .peers
            .get(peer_id)
            .map(|slot| Arc::clone(&slot.notify))
    }

    /// Atomically replaces `peer_id`'s [`SteeringSender`] and replays any unread inbox messages
    /// onto it with [`SteeringMode::Queue`] while keeping them in the inbox until confirmed
    /// injected.
    pub fn rebind_and_replay(&self, peer_id: &str, steering: SteeringSender) {
        let mut inner = lock_unpoisoned(&self.inner);
        let Some(slot) = inner.peers.get_mut(peer_id) else {
            return;
        };
        slot.steering = steering;
        for msg in &slot.inbox {
            _ = slot
                .steering
                .send(msg.to_steering_message(), SteeringMode::Queue);
        }
    }

    /// Removes up to `count` oldest unread messages from `peer_id`'s inbox.
    pub fn prune_inbox_prefix(&self, peer_id: &str, count: usize) {
        if count == 0 {
            return;
        }
        let mut inner = lock_unpoisoned(&self.inner);
        if let Some(slot) = inner.peers.get_mut(peer_id) {
            let drop_count = count.min(slot.inbox.len());
            slot.inbox.drain(..drop_count);
        }
    }

    /// Removes `peer_id` and its unread inbox from the mailbox.
    pub fn unregister(&self, peer_id: &str) {
        lock_unpoisoned(&self.inner).peers.remove(peer_id);
    }

    /// Delivers `body` from `from` to registered peer `to`.
    pub fn send(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<PeerMessage, MailboxError> {
        self.send_with_notification(from.into(), to.into(), body.into(), None, true)
    }

    /// Delivers `body` from `from` to registered peer `to`'s inbox without injecting into its
    /// active steering channel.
    pub fn send_without_steering(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<PeerMessage, MailboxError> {
        self.send_with_notification(from.into(), to.into(), body.into(), None, false)
    }

    /// Delivers a background notification with structured display metadata to a registered peer.
    pub fn send_background_notification(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
        body: impl Into<String>,
        notification: BackgroundNotification,
    ) -> Result<PeerMessage, MailboxError> {
        self.send_with_notification(
            from.into(),
            to.into(),
            body.into(),
            Some(notification),
            true,
        )
    }

    fn send_with_notification(
        &self,
        from: String,
        to: String,
        body: String,
        notification: Option<BackgroundNotification>,
        steer: bool,
    ) -> Result<PeerMessage, MailboxError> {
        if body.trim().is_empty() {
            return Err(MailboxError::EmptyBody);
        }

        let mut inner = lock_unpoisoned(&self.inner);
        let MailboxInner { next_id, peers, .. } = &mut *inner;
        let Some(slot) = peers.get_mut(&to) else {
            return Err(MailboxError::UnknownPeer(to));
        };

        *next_id += 1;
        let msg = PeerMessage {
            id: *next_id,
            from,
            to,
            body,
            timestamp_ms: crate::sqlite::now_millis(),
            sender_meta: None,
            notification,
        };
        deliver_to_slot(slot, &msg, steer);
        Ok(msg)
    }

    /// Delivers an inbound cross-process message from `sender` to registered local peer `to`.
    pub fn deliver_external(
        &self,
        to: impl Into<String>,
        sender: PeerSenderMeta,
        body: impl Into<String>,
    ) -> Result<PeerMessage, MailboxError> {
        let to = to.into();
        let body = body.into();
        if body.trim().is_empty() {
            return Err(MailboxError::EmptyBody);
        }

        let session_id = &sender.session_id;
        let from = format!("{SESSION_PEER_PREFIX}{session_id}");
        let mut inner = lock_unpoisoned(&self.inner);
        let MailboxInner { next_id, peers, .. } = &mut *inner;
        let Some(slot) = peers.get_mut(&to) else {
            return Err(MailboxError::UnknownPeer(to));
        };

        *next_id += 1;
        let msg = PeerMessage {
            id: *next_id,
            from,
            to,
            body,
            timestamp_ms: crate::sqlite::now_millis(),
            sender_meta: Some(sender),
            notification: None,
        };
        deliver_to_slot(slot, &msg, true);
        Ok(msg)
    }

    /// Broadcasts `body` from `from` to every registered peer other than `from` in sorted peer
    /// order. Returns an empty list if `body` is blank or no other peers are registered.
    pub fn broadcast(&self, from: impl Into<String>, body: impl Into<String>) -> Vec<PeerMessage> {
        let from = from.into();
        let body = body.into();
        if body.trim().is_empty() {
            return Vec::new();
        }

        let mut inner = lock_unpoisoned(&self.inner);
        let MailboxInner { next_id, peers, .. } = &mut *inner;
        let timestamp_ms = crate::sqlite::now_millis();
        let mut delivered = Vec::with_capacity(peers.len());
        for (to, slot) in peers.iter_mut() {
            if to == &from {
                continue;
            }
            *next_id += 1;
            let msg = PeerMessage {
                id: *next_id,
                from: from.clone(),
                to: to.clone(),
                body: body.clone(),
                timestamp_ms,
                sender_meta: None,
                notification: None,
            };
            deliver_to_slot(slot, &msg, true);
            delivered.push(msg);
        }
        delivered
    }

    /// Delivers `body` from `from` to `to`, routing `"*"` to in-process broadcast only,
    /// `session:<id>` to the cross-process Unix socket bridge, and all other names locally.
    pub async fn send_any(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<Vec<PeerMessage>, MailboxError> {
        let from = from.into();
        let to = to.into();
        let body = body.into();
        if body.trim().is_empty() {
            return Err(MailboxError::EmptyBody);
        }

        if to == BROADCAST_RECIPIENT {
            return Ok(self.broadcast(from, body));
        }

        if let Some(session_id) = to.strip_prefix(SESSION_PEER_PREFIX) {
            let Some(bridge) = self.peer_bridge() else {
                return Err(MailboxError::UnknownPeer(to));
            };
            let message_id = bridge.send_to_session(session_id, body.clone()).await?;
            return Ok(vec![PeerMessage {
                id: message_id,
                from,
                to,
                body,
                timestamp_ms: crate::sqlite::now_millis(),
                sender_meta: Some(bridge.local_sender().clone()),
                notification: None,
            }]);
        }

        self.send(from, to, body).map(|msg| vec![msg])
    }

    /// Returns both locally registered peers and live cross-process `ox` sessions.
    pub async fn list_all_peers(&self) -> PeerList {
        let local = self.list_peers();
        let sessions = match self.peer_bridge() {
            Some(bridge) => bridge.discover_other_sessions().await,
            None => Vec::new(),
        };
        PeerList { local, sessions }
    }

    /// Removes and returns all queued messages for `peer_id` in FIFO order.
    #[must_use]
    pub fn drain_inbox(&self, peer_id: &str) -> Vec<PeerMessage> {
        let mut inner = lock_unpoisoned(&self.inner);
        inner
            .peers
            .get_mut(peer_id)
            .map(|slot| slot.inbox.drain(..).collect())
            .unwrap_or_default()
    }

    /// Returns all currently registered peer identifiers in deterministic sorted order.
    #[must_use]
    pub fn list_peers(&self) -> Vec<String> {
        lock_unpoisoned(&self.inner).peers.keys().cloned().collect()
    }
}

fn deliver_to_slot(slot: &mut PeerSlot, msg: &PeerMessage, steer: bool) {
    slot.inbox.push_back(msg.clone());
    if steer {
        // Ignore closed steering channels: idle peers read from their inbox once woken by `notify`.
        _ = slot
            .steering
            .send(msg.to_steering_message(), SteeringMode::Queue);
    }
    slot.notify.notify_one();
}

#[cfg(test)]
mod tests;
