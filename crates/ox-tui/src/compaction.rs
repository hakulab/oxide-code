//! Interactive automatic-compaction confirmation bridge between [`Agent`](ox_core::agent::Agent)
//! and [`App`](crate::App).

use std::sync::Arc;

use async_trait::async_trait;
use ox_core::agent::{CompactionConfirmContext, CompactionConfirmHandler};
use tokio::sync::{mpsc, oneshot};

/// Pending automatic-compaction confirmation request waiting for user input in the TUI.
#[derive(Debug)]
pub struct PendingCompactionRequest {
    /// Context window and message counts describing the proposed compaction.
    pub context: CompactionConfirmContext,
    reply_tx: oneshot::Sender<bool>,
}

impl PendingCompactionRequest {
    /// Returns `true` when the awaiting compaction check has already dropped its reply channel.
    pub fn is_cancelled(&self) -> bool {
        self.reply_tx.is_closed()
    }

    /// Sends the user's confirmation decision back to the awaiting agent loop.
    pub fn respond(self, approved: bool) {
        _ = self.reply_tx.send(approved);
    }
}

/// Receiver end of the interactive compaction confirmation channel.
pub type CompactionRequestReceiver = mpsc::UnboundedReceiver<PendingCompactionRequest>;

/// [`CompactionConfirmHandler`] that forwards automatic-compaction prompts to the TUI event loop.
#[derive(Debug)]
pub struct TuiCompactionConfirmHandler {
    tx: mpsc::UnboundedSender<PendingCompactionRequest>,
}

#[async_trait]
impl CompactionConfirmHandler for TuiCompactionConfirmHandler {
    async fn confirm(&self, ctx: &CompactionConfirmContext) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = PendingCompactionRequest {
            context: ctx.clone(),
            reply_tx,
        };
        if self.tx.send(request).is_err() {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }
}

/// Creates a paired [`TuiCompactionConfirmHandler`] and [`CompactionRequestReceiver`].
pub fn compaction_confirm_channel() -> (Arc<TuiCompactionConfirmHandler>, CompactionRequestReceiver)
{
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(TuiCompactionConfirmHandler { tx }), rx)
}
