//! Mid-stream steering queue and cancellation helpers for [`Agent`](super::Agent).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ox_sys::sync::lock_unpoisoned;
use tokio_util::sync::CancellationToken;

use super::hooks::{UserPromptHookOutcome, run_user_prompt_submit_hook};
use super::{AgentEvent, LoopState, extract_user_prompt};
use crate::message::{ContentBlock, Message, MessageDisplay};
use crate::session::with_session_store;

/// Delivery mode for a mid-stream steering message.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SteeringMode {
    /// Queue the message for injection at the next agent loop boundary.
    #[default]
    Queue,
    /// Interrupt the active stream or tool batch and inject the message immediately.
    Interrupt,
}

impl SteeringMode {
    /// Returns the wire representation (`"queue"` or `"interrupt"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Interrupt => "interrupt",
        }
    }
}

/// Source of a mid-stream steering message.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SteeringOrigin {
    /// Submitted directly by the user.
    #[default]
    User,
    /// Delivered from an [`AgentMailbox`](crate::mailbox::AgentMailbox) peer.
    PeerMail,
}

/// User steering payload submitted while an [`Agent`](super::Agent) turn is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteeringMessage {
    /// Wire-neutral user message payload and host-tracked metadata.
    message: Message,
    /// Source of this steering message.
    pub origin: SteeringOrigin,
}

impl SteeringMessage {
    /// Creates a user [`SteeringMessage`] from ordered content blocks, omitting empty text blocks.
    #[must_use]
    pub fn blocks(content: Vec<ContentBlock>) -> Self {
        Self {
            message: Message::user_blocks(content),
            origin: SteeringOrigin::User,
        }
    }

    /// Creates a text-only [`SteeringMessage`].
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(text, Vec::new())
    }

    /// Creates a [`SteeringMessage`] carrying both prompt text and attachment blocks.
    #[must_use]
    pub fn new(text: impl Into<String>, attachments: Vec<ContentBlock>) -> Self {
        Self {
            message: Message::user_with_attachments(text, attachments),
            origin: SteeringOrigin::User,
        }
    }

    /// Creates a peer-mail [`SteeringMessage`].
    #[must_use]
    pub fn peer_mail(text: impl Into<String>) -> Self {
        let mut msg = Self::text(text);
        msg.origin = SteeringOrigin::PeerMail;
        msg
    }

    /// Attaches host-tracked context tags introduced by this steering message.
    #[must_use]
    pub fn with_context_tags(mut self, context_tags: Vec<String>) -> Self {
        self.message = self.message.with_context_tags(context_tags);
        self
    }

    /// Attaches host-tracked display metadata to this steering message.
    #[must_use]
    pub fn with_display(mut self, display: MessageDisplay) -> Self {
        self.message = self.message.with_display(display);
        self
    }

    /// Returns the underlying wire-neutral user [`Message`].
    #[must_use]
    pub const fn message(&self) -> &Message {
        &self.message
    }

    /// Returns the ordered content blocks carried by this steering message.
    #[must_use]
    pub fn content(&self) -> &[ContentBlock] {
        &self.message.content
    }

    /// Returns the host-tracked display metadata attached to this steering message, if any.
    #[must_use]
    pub fn display_metadata(&self) -> Option<&MessageDisplay> {
        self.message.display_metadata()
    }

    /// Returns the user-facing content blocks for rendering or recalling this steering message,
    /// falling back to [`Message::content`] without a [`MessageDisplay::UserPrompt`] override.
    #[must_use]
    pub fn display_content(&self) -> &[ContentBlock] {
        self.message.display_content()
    }

    /// Consumes this steering message and returns its user-facing content blocks, falling back to
    /// [`Message::content`] without a [`MessageDisplay::UserPrompt`] override.
    #[must_use]
    pub fn into_display_content(self) -> Vec<ContentBlock> {
        self.message.into_display_content()
    }

    /// Returns `true` when the message contains neither non-whitespace text nor attachments.
    pub fn is_empty(&self) -> bool {
        self.message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { text, .. } if text.trim().is_empty()))
    }

    /// Consumes this steering payload and returns its wire-neutral user [`Message`].
    #[must_use]
    pub fn into_message(self) -> Message {
        self.message
    }
}

impl From<String> for SteeringMessage {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<&str> for SteeringMessage {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

#[derive(Debug)]
struct SteeringState {
    queue: VecDeque<(SteeringMessage, SteeringMode)>,
    cancel: CancellationToken,
    closed: bool,
}

/// Sender half of a mid-stream steering queue passed to frontends while an [`Agent`](super::Agent)
/// is running.
#[derive(Debug, Clone)]
pub struct SteeringSender {
    state: Arc<Mutex<SteeringState>>,
}

impl SteeringSender {
    /// Queues a steering message to be injected with the given [`SteeringMode`].
    pub fn send(
        &self,
        message: impl Into<SteeringMessage>,
        mode: SteeringMode,
    ) -> Result<(), SteeringMessage> {
        let message = message.into();
        let mut state = lock_unpoisoned(&self.state);
        if state.closed {
            return Err(message);
        }
        if !message.is_empty() {
            if mode == SteeringMode::Interrupt {
                state.cancel.cancel();
            }
            state.queue.push_back((message, mode));
        }
        Ok(())
    }

    /// Atomically removes and returns the most recently queued steering message, if any.
    pub fn pop_last(&self) -> Option<(SteeringMessage, SteeringMode)> {
        lock_unpoisoned(&self.state).queue.pop_back()
    }

    /// Atomically removes and returns the most recently queued user steering message, leaving
    /// peer-mail entries untouched in FIFO order.
    pub fn pop_last_user(&self) -> Option<(SteeringMessage, SteeringMode)> {
        let mut state = lock_unpoisoned(&self.state);
        let idx = state
            .queue
            .iter()
            .rposition(|(msg, _)| msg.origin == SteeringOrigin::User)?;
        state.queue.remove(idx)
    }

    /// Upgrades all queued non-empty user steering messages in place to
    /// [`SteeringMode::Interrupt`] and cancels the active turn token when at least one message was
    /// promoted, preserving FIFO order and leaving peer mail untouched.
    pub fn promote_user_interrupt(&self) -> bool {
        let mut state = lock_unpoisoned(&self.state);
        if state.closed {
            return false;
        }
        let mut promoted = false;
        for (msg, mode) in &mut state.queue {
            if msg.origin == SteeringOrigin::User && !msg.is_empty() {
                *mode = SteeringMode::Interrupt;
                promoted = true;
            }
        }
        if promoted {
            state.cancel.cancel();
        }
        promoted
    }

    /// Returns a FIFO snapshot of currently queued steering messages.
    pub fn snapshot(&self) -> Vec<SteeringMessage> {
        lock_unpoisoned(&self.state)
            .queue
            .iter()
            .map(|(msg, _)| msg.clone())
            .collect()
    }

    /// Returns a FIFO snapshot of currently queued user-origin steering messages with their modes.
    pub fn snapshot_user(&self) -> Vec<(SteeringMessage, SteeringMode)> {
        lock_unpoisoned(&self.state)
            .queue
            .iter()
            .filter(|(msg, _)| msg.origin == SteeringOrigin::User)
            .cloned()
            .collect()
    }

    /// Returns `true` when no steering messages are queued.
    pub fn is_empty(&self) -> bool {
        lock_unpoisoned(&self.state).queue.is_empty()
    }

    /// Returns the number of currently queued steering messages.
    pub fn len(&self) -> usize {
        lock_unpoisoned(&self.state).queue.len()
    }

    /// Returns `true` when the corresponding [`SteeringReceiver`] has been dropped.
    pub fn is_closed(&self) -> bool {
        lock_unpoisoned(&self.state).closed
    }
}

/// Receiver half of a mid-stream steering queue consumed by [`Agent::run`](super::Agent::run) via
/// [`RunOptions::with_steering`](super::RunOptions::with_steering).
#[derive(Debug)]
pub struct SteeringReceiver {
    state: Arc<Mutex<SteeringState>>,
    parent_cancel: Option<CancellationToken>,
}

impl Drop for SteeringReceiver {
    fn drop(&mut self) {
        lock_unpoisoned(&self.state).closed = true;
    }
}

impl SteeringReceiver {
    /// Removes and returns the next queued steering message, if any.
    #[cfg(any(test, feature = "test-support"))]
    pub fn try_recv(&mut self) -> Option<(SteeringMessage, SteeringMode)> {
        lock_unpoisoned(&self.state).queue.pop_front()
    }

    pub(super) fn attach_parent_cancel(&mut self, parent: CancellationToken) {
        let mut state = lock_unpoisoned(&self.state);
        let child = parent.child_token();
        if state.cancel.is_cancelled() {
            child.cancel();
        }
        state.cancel = child;
        self.parent_cancel = Some(parent);
    }

    pub(super) fn active_token(&self) -> CancellationToken {
        lock_unpoisoned(&self.state).cancel.clone()
    }

    pub(super) fn drain_and_reset(&mut self) -> Vec<(SteeringMessage, SteeringMode)> {
        let mut state = lock_unpoisoned(&self.state);
        let drained = state
            .queue
            .drain(..)
            .filter(|(msg, _)| !msg.is_empty())
            .collect();
        state.cancel = self
            .parent_cancel
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        drained
    }
}

/// Creates a connected [`SteeringSender`] and [`SteeringReceiver`] pair for mid-stream steering.
pub fn steering_channel() -> (SteeringSender, SteeringReceiver) {
    let state = Arc::new(Mutex::new(SteeringState {
        queue: VecDeque::new(),
        cancel: CancellationToken::new(),
        closed: false,
    }));
    (
        SteeringSender {
            state: Arc::clone(&state),
        },
        SteeringReceiver {
            state,
            parent_cancel: None,
        },
    )
}

impl LoopState {
    pub(super) async fn inject_steering(&mut self) -> Result<usize, ()> {
        let Some(receiver) = self.steering.as_mut() else {
            return Ok(0);
        };

        let queued = receiver.drain_and_reset();
        let mut injected = 0;
        for (steering_msg, mode) in queued {
            let origin = steering_msg.origin;
            let mut message = steering_msg.into_message();
            if origin == SteeringOrigin::User {
                let steered_prompt = extract_user_prompt(&message);
                let outcome = tokio::select! {
                    biased;
                    () = crate::cancelled_or_pending(self.external_cancel.as_ref()) => return Err(()),
                    outcome = run_user_prompt_submit_hook(
                        &self.ctx,
                        &mut message,
                        &mut self.active_context_tags,
                    ) => outcome,
                };
                if self.ctx.tx.is_closed() {
                    return Err(());
                }
                if let UserPromptHookOutcome::Block { reason } = outcome {
                    if self
                        .ctx
                        .tx
                        .send(AgentEvent::SteeringRejected { reason })
                        .is_err()
                    {
                        return Err(());
                    }
                    continue;
                }
                if let Some(prompt) = steered_prompt {
                    self.latest_user_prompt = Some(prompt);
                }
            }
            super::turn::strip_unfinished_server_tool_uses(&mut self.messages);
            if self.ctx.runtime.persist_steering_messages
                && let Some((store, session_id)) = self.ctx.runtime.bound_session()
            {
                let persisted_prefix_len = self.persisted_prefix_len;
                let mut candidate = Vec::with_capacity(self.messages.len() + 1);
                candidate.extend(self.messages.iter().cloned());
                candidate.push(message.clone());
                let new_persisted_len = candidate.len();
                let result = with_session_store(&store, move |guard| {
                    guard.append_turn_messages(&session_id, &candidate, persisted_prefix_len, false)
                })
                .await;
                match result {
                    Ok(()) => self.persisted_prefix_len = new_persisted_len,
                    Err(err) => {
                        _ = self.ctx.tx.send(AgentEvent::Error(err.to_string()));
                        return Err(());
                    }
                }
            }
            self.messages.push(message.clone());
            self.active_context_tags
                .extend(message.context_tags.iter().cloned());
            injected += 1;
            if self
                .ctx
                .tx
                .send(AgentEvent::SteeringInjected {
                    message,
                    mode,
                    origin,
                })
                .is_err()
            {
                return Err(());
            }
        }

        Ok(injected)
    }
}

#[cfg(test)]
mod tests {
    use super::{SteeringMessage, SteeringMode, steering_channel};

    #[test]
    fn snapshot_user_excludes_peer_mail_and_preserves_fifo_order_and_modes() {
        let (tx, _rx) = steering_channel();
        tx.send(SteeringMessage::text("first user"), SteeringMode::Queue)
            .expect("send first user");
        tx.send(SteeringMessage::peer_mail("from peer"), SteeringMode::Queue)
            .expect("send peer mail");
        tx.send(
            SteeringMessage::text("second user"),
            SteeringMode::Interrupt,
        )
        .expect("send second user");

        assert_eq!(
            tx.snapshot_user(),
            vec![
                (SteeringMessage::text("first user"), SteeringMode::Queue),
                (
                    SteeringMessage::text("second user"),
                    SteeringMode::Interrupt
                ),
            ]
        );
    }
}
