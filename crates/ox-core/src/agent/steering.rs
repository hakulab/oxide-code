//! Mid-stream steering queue and cancellation helpers for [`Agent`](super::Agent).

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, RunContext};
use crate::message::Message;

/// Delivery mode for a mid-stream steering message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SteeringMode {
    /// Queue the message for injection at the next agent loop boundary.
    #[default]
    Queue,
    /// Interrupt the active stream or tool batch and inject the message immediately.
    Interrupt,
}

/// Sender half of a mid-stream steering queue passed to frontends while an [`Agent`](super::Agent)
/// is running.
#[derive(Debug, Clone)]
pub struct SteeringSender {
    tx: mpsc::UnboundedSender<(String, SteeringMode)>,
    cancel: Arc<Mutex<CancellationToken>>,
}

impl SteeringSender {
    /// Queues a steering message to be injected with the given [`SteeringMode`].
    pub fn send(&self, message: impl Into<String>, mode: SteeringMode) -> Result<(), String> {
        let content = message.into();
        let guard = self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let is_non_empty = !content.trim().is_empty();
        self.tx.send((content, mode)).map_err(|err| err.0.0)?;
        if mode == SteeringMode::Interrupt && is_non_empty {
            guard.cancel();
        }
        Ok(())
    }

    /// Returns `true` when the corresponding [`SteeringReceiver`] has been dropped.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Receiver half of a mid-stream steering queue consumed by
/// [`Agent::run_with_steering`](super::Agent::run_with_steering).
#[derive(Debug)]
pub struct SteeringReceiver {
    rx: mpsc::UnboundedReceiver<(String, SteeringMode)>,
    cancel: Arc<Mutex<CancellationToken>>,
}

impl SteeringReceiver {
    /// Receives the next queued steering message, waiting until one arrives or the sender drops.
    pub async fn recv(&mut self) -> Option<(String, SteeringMode)> {
        self.rx.recv().await
    }

    pub(super) fn active_token(&self) -> CancellationToken {
        self.cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn drain_and_reset(&mut self) -> Vec<(String, SteeringMode)> {
        let mut guard = self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut drained = Vec::new();
        while let Ok((message, mode)) = self.rx.try_recv() {
            if !message.trim().is_empty() {
                drained.push((message, mode));
            }
        }
        *guard = CancellationToken::new();
        drained
    }
}

/// Creates a connected [`SteeringSender`] and [`SteeringReceiver`] pair for mid-stream steering.
pub fn steering_channel() -> (SteeringSender, SteeringReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = Arc::new(Mutex::new(CancellationToken::new()));
    (
        SteeringSender {
            tx,
            cancel: Arc::clone(&cancel),
        },
        SteeringReceiver { rx, cancel },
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
    for (content, mode) in queued {
        let message = Message::user(&content);
        if let Some((store, session_id)) = &ctx.session
            && let Err(err) = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append_message(session_id, &message)
        {
            _ = ctx.tx.send(AgentEvent::Error(err.to_string()));
            return Err(());
        }
        messages.push(message);
        if ctx
            .tx
            .send(AgentEvent::SteeringInjected { content, mode })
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
