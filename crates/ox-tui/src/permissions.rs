//! Interactive tool permission bridge between [`Agent`](ox_core::agent::Agent) and [`App`](crate::App).

use std::sync::Arc;

use async_trait::async_trait;
use ox_core::agent::PermissionHandler;
use ox_core::hooks::PermissionDecision;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// Pending tool permission approval request waiting for user input in the TUI.
#[derive(Debug)]
pub struct PendingPermissionRequest {
    /// Name of the tool requesting permission.
    pub tool_name: String,
    /// JSON arguments passed to the tool.
    pub arguments: Value,
    /// Optional human-readable reason from the permission hook.
    pub reason: Option<String>,
    reply_tx: oneshot::Sender<PermissionDecision>,
}

impl PendingPermissionRequest {
    #[cfg(test)]
    pub(crate) fn new(
        tool_name: impl Into<String>,
        arguments: Value,
        reason: Option<String>,
        reply_tx: oneshot::Sender<PermissionDecision>,
    ) -> Self {
        Self {
            tool_name: tool_name.into(),
            arguments,
            reason,
            reply_tx,
        }
    }

    /// Returns `true` when the awaiting tool call has already dropped its reply channel.
    pub fn is_cancelled(&self) -> bool {
        self.reply_tx.is_closed()
    }

    /// Sends the user's [`PermissionDecision`] back to the awaiting tool call.
    pub fn respond(self, decision: PermissionDecision) {
        _ = self.reply_tx.send(decision);
    }
}

/// Receiver end of the interactive permission confirmation channel.
pub type PermissionRequestReceiver = mpsc::UnboundedReceiver<PendingPermissionRequest>;

/// [`PermissionHandler`] that forwards interactive approval prompts to the TUI event loop.
#[derive(Debug)]
pub struct TuiPermissionHandler {
    tx: mpsc::UnboundedSender<PendingPermissionRequest>,
}

#[async_trait]
impl PermissionHandler for TuiPermissionHandler {
    fn handles_unspecified(&self) -> bool {
        false
    }

    async fn check(
        &self,
        tool_name: &str,
        arguments: &Value,
        reason: Option<&str>,
    ) -> PermissionDecision {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = PendingPermissionRequest {
            tool_name: tool_name.to_owned(),
            arguments: arguments.clone(),
            reason: reason.map(str::to_owned),
            reply_tx,
        };
        if self.tx.send(request).is_err() {
            return PermissionDecision::Deny;
        }
        reply_rx.await.unwrap_or(PermissionDecision::Deny)
    }
}

/// Creates a paired [`TuiPermissionHandler`] and [`PermissionRequestReceiver`].
pub fn permission_channel() -> (Arc<TuiPermissionHandler>, PermissionRequestReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(TuiPermissionHandler { tx }), rx)
}
