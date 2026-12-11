//! Peer-to-peer agent mailbox and messaging tools for coordinated teammates.

pub mod tools;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Notify;

pub use self::tools::{
    BROADCAST_RECIPIENT, LIST_PEERS_TOOL_NAME, ListPeersTool, SEND_MESSAGE_TOOL_NAME,
    SendMessageTool,
};
use crate::agent::{SteeringMode, SteeringSender};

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
}

impl PeerMessage {
    /// Formats this message as a user prompt or mid-stream steering entry for the recipient agent.
    #[must_use]
    pub fn format_for_agent(&self) -> String {
        format!("[Message from {}]: {}", self.from, self.body)
    }
}

/// Errors returned when delivering a peer message through an [`AgentMailbox`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MailboxError {
    /// Target peer identifier is not currently registered in the mailbox.
    #[error("unknown peer `{0}`")]
    UnknownPeer(String),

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
}

/// Shared in-memory mailbox coordinating message delivery between registered peer agents.
///
/// Direct sends and broadcasts store messages in each recipient's inbox, enqueue them on the
/// recipient's [`SteeringSender`] with [`SteeringMode::Queue`] for mid-turn delivery, and notify
/// the recipient's [`Notify`] handle to wake idle peers.
#[derive(Clone, Default)]
pub struct AgentMailbox {
    inner: Arc<Mutex<MailboxInner>>,
}

impl AgentMailbox {
    /// Creates an empty [`AgentMailbox`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `peer_id` with `steering` and returns the [`Notify`] handle woken on new mail.
    ///
    /// Re-registering an existing peer replaces its [`SteeringSender`] while preserving its
    /// [`Notify`] handle and any unread inbox messages.
    pub fn register(&self, peer_id: impl Into<String>, steering: SteeringSender) -> Arc<Notify> {
        let peer_id = peer_id.into();
        let mut inner = crate::lock_unpoisoned(&self.inner);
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

    /// Atomically replaces `peer_id`'s [`SteeringSender`] and drains any unread inbox messages
    /// under a single lock.
    #[must_use]
    pub fn rebind_and_drain(&self, peer_id: &str, steering: SteeringSender) -> Vec<PeerMessage> {
        let mut inner = crate::lock_unpoisoned(&self.inner);
        let Some(slot) = inner.peers.get_mut(peer_id) else {
            return Vec::new();
        };
        slot.steering = steering;
        slot.inbox.drain(..).collect()
    }

    /// Removes `peer_id` and its unread inbox from the mailbox.
    pub fn unregister(&self, peer_id: &str) {
        crate::lock_unpoisoned(&self.inner).peers.remove(peer_id);
    }

    /// Delivers `body` from `from` to registered peer `to`.
    pub fn send(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<PeerMessage, MailboxError> {
        let from = from.into();
        let to = to.into();
        let body = body.into();

        if body.trim().is_empty() {
            return Err(MailboxError::EmptyBody);
        }

        let mut inner = crate::lock_unpoisoned(&self.inner);
        let MailboxInner { next_id, peers } = &mut *inner;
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
        };
        deliver_to_slot(slot, &msg);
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

        let mut inner = crate::lock_unpoisoned(&self.inner);
        let MailboxInner { next_id, peers } = &mut *inner;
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
            };
            deliver_to_slot(slot, &msg);
            delivered.push(msg);
        }
        delivered
    }

    /// Removes and returns all queued messages for `peer_id` in FIFO order.
    #[must_use]
    pub fn drain_inbox(&self, peer_id: &str) -> Vec<PeerMessage> {
        let mut inner = crate::lock_unpoisoned(&self.inner);
        inner
            .peers
            .get_mut(peer_id)
            .map(|slot| slot.inbox.drain(..).collect())
            .unwrap_or_default()
    }

    /// Returns all currently registered peer identifiers in deterministic sorted order.
    #[must_use]
    pub fn list_peers(&self) -> Vec<String> {
        crate::lock_unpoisoned(&self.inner)
            .peers
            .keys()
            .cloned()
            .collect()
    }
}

fn deliver_to_slot(slot: &mut PeerSlot, msg: &PeerMessage) {
    slot.inbox.push_back(msg.clone());
    // Ignore closed steering channels: idle peers read from their inbox once woken by `notify`.
    _ = slot
        .steering
        .send(msg.format_for_agent(), SteeringMode::Queue);
    slot.notify.notify_one();
}

#[cfg(test)]
mod tests;
