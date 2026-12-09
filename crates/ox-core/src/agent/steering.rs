//! Mid-stream steering queue and cancellation helpers for [`Agent`](super::Agent).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, RunContext};
use crate::message::{ContentBlock, Message};

/// Delivery mode for a mid-stream steering message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SteeringMode {
    /// Queue the message for injection at the next agent loop boundary.
    #[default]
    Queue,
    /// Interrupt the active stream or tool batch and inject the message immediately.
    Interrupt,
}

/// User steering payload submitted while an [`Agent`](super::Agent) turn is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteeringMessage {
    /// Optional prompt text submitted by the user.
    pub text: String,
    /// Staged attachment content blocks submitted alongside the prompt.
    pub attachments: Vec<ContentBlock>,
}

impl SteeringMessage {
    /// Creates a text-only [`SteeringMessage`].
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    /// Creates a [`SteeringMessage`] carrying both prompt text and attachment blocks.
    #[must_use]
    pub fn new(text: impl Into<String>, attachments: Vec<ContentBlock>) -> Self {
        Self {
            text: text.into(),
            attachments,
        }
    }

    /// Returns `true` when the message contains neither non-whitespace text nor attachments.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty()
    }

    /// Converts this steering payload into a wire-neutral user [`Message`].
    #[must_use]
    pub fn to_message(&self) -> Message {
        Message::user_with_attachments(self.text.clone(), self.attachments.clone())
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
    senders: usize,
}

/// Sender half of a mid-stream steering queue passed to frontends while an [`Agent`](super::Agent)
/// is running.
#[derive(Debug)]
pub struct SteeringSender {
    state: Arc<Mutex<SteeringState>>,
    notify: Arc<Notify>,
}

impl Clone for SteeringSender {
    fn clone(&self) -> Self {
        crate::lock_unpoisoned(&self.state).senders += 1;
        Self {
            state: Arc::clone(&self.state),
            notify: Arc::clone(&self.notify),
        }
    }
}

impl Drop for SteeringSender {
    fn drop(&mut self) {
        let last_sender = {
            let mut state = crate::lock_unpoisoned(&self.state);
            state.senders = state.senders.saturating_sub(1);
            state.senders == 0
        };
        if last_sender {
            self.notify.notify_waiters();
        }
    }
}

impl SteeringSender {
    /// Queues a steering message to be injected with the given [`SteeringMode`].
    pub fn send(
        &self,
        message: impl Into<SteeringMessage>,
        mode: SteeringMode,
    ) -> Result<(), SteeringMessage> {
        let message = message.into();
        let mut state = crate::lock_unpoisoned(&self.state);
        if state.closed {
            return Err(message);
        }
        if !message.is_empty() {
            if mode == SteeringMode::Interrupt {
                state.cancel.cancel();
            }
            state.queue.push_back((message, mode));
            self.notify.notify_one();
        }
        Ok(())
    }

    /// Atomically removes and returns the most recently queued steering message, if any.
    #[must_use]
    pub fn pop_last(&self) -> Option<(SteeringMessage, SteeringMode)> {
        crate::lock_unpoisoned(&self.state).queue.pop_back()
    }

    /// Returns a FIFO snapshot of currently queued steering messages.
    #[must_use]
    pub fn snapshot(&self) -> Vec<SteeringMessage> {
        crate::lock_unpoisoned(&self.state)
            .queue
            .iter()
            .map(|(msg, _)| msg.clone())
            .collect()
    }

    /// Returns `true` when no steering messages are queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        crate::lock_unpoisoned(&self.state).queue.is_empty()
    }

    /// Returns the number of currently queued steering messages.
    #[must_use]
    pub fn len(&self) -> usize {
        crate::lock_unpoisoned(&self.state).queue.len()
    }

    /// Returns `true` when the corresponding [`SteeringReceiver`] has been dropped.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        crate::lock_unpoisoned(&self.state).closed
    }
}

/// Receiver half of a mid-stream steering queue consumed by
/// [`Agent::run_with_steering`](super::Agent::run_with_steering) and
/// [`Agent::run_with_steering_and_cancel`](super::Agent::run_with_steering_and_cancel).
#[derive(Debug)]
pub struct SteeringReceiver {
    state: Arc<Mutex<SteeringState>>,
    notify: Arc<Notify>,
    parent_cancel: Option<CancellationToken>,
}

impl Drop for SteeringReceiver {
    fn drop(&mut self) {
        crate::lock_unpoisoned(&self.state).closed = true;
    }
}

impl SteeringReceiver {
    /// Receives the next queued steering message, waiting until one arrives or all senders drop.
    pub async fn recv(&mut self) -> Option<(SteeringMessage, SteeringMode)> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = crate::lock_unpoisoned(&self.state);
                if let Some(item) = state.queue.pop_front() {
                    return Some(item);
                }
                if state.senders == 0 {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub(super) fn attach_parent_cancel(&mut self, parent: CancellationToken) {
        let mut state = crate::lock_unpoisoned(&self.state);
        let child = parent.child_token();
        if state.cancel.is_cancelled() {
            child.cancel();
        }
        state.cancel = child;
        self.parent_cancel = Some(parent);
    }

    pub(super) fn active_token(&self) -> CancellationToken {
        crate::lock_unpoisoned(&self.state).cancel.clone()
    }

    pub(super) fn drain_and_reset(&mut self) -> Vec<(SteeringMessage, SteeringMode)> {
        let mut state = crate::lock_unpoisoned(&self.state);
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
        senders: 1,
    }));
    let notify = Arc::new(Notify::new());
    (
        SteeringSender {
            state: Arc::clone(&state),
            notify: Arc::clone(&notify),
        },
        SteeringReceiver {
            state,
            notify,
            parent_cancel: None,
        },
    )
}

pub(super) fn inject_steering(
    ctx: &RunContext,
    steering: &mut Option<SteeringReceiver>,
    messages: &mut Vec<Message>,
) -> Result<usize, ()> {
    let Some(receiver) = steering.as_mut() else {
        return Ok(0);
    };

    let queued = receiver.drain_and_reset();
    let count = queued.len();
    for (steering_msg, mode) in queued {
        let message = steering_msg.to_message();
        if let Some((store, session_id)) = &ctx.runtime.session
            && let Err(err) = crate::lock_unpoisoned(store).append_message(session_id, &message)
        {
            _ = ctx.tx.send(AgentEvent::Error(err.to_string()));
            return Err(());
        }
        messages.push(message.clone());
        if ctx
            .tx
            .send(AgentEvent::SteeringInjected { message, mode })
            .is_err()
        {
            return Err(());
        }
    }

    Ok(count)
}

pub(super) async fn cancelled_or_pending(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}
