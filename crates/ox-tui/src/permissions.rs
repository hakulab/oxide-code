//! Interactive tool permission bridge between [`Agent`](ox_core::agent::Agent) and [`App`](crate::App).

use std::sync::Arc;

use async_trait::async_trait;
use ox_core::agent::{PermissionHandler, PermissionRequest};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::{
    PermissionCacheTarget, SessionPermissionCache, classify_permission_target,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug)]
pub struct PendingPermissionRequest {
    pub tool_name: String,
    pub arguments: Value,
    pub reason: Option<String>,
    pub cache_target: PermissionCacheTarget,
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
        let tool_name = tool_name.into();
        let cache_target =
            classify_permission_target(&PermissionRequest::new(&tool_name, &arguments));
        Self {
            tool_name,
            arguments,
            reason,
            cache_target,
            reply_tx,
        }
    }

    pub(crate) fn as_permission_request(&self) -> PermissionRequest<'_> {
        PermissionRequest::new(&self.tool_name, &self.arguments).with_reason(self.reason.as_deref())
    }

    pub fn is_cancelled(&self) -> bool {
        self.reply_tx.is_closed()
    }

    pub fn respond(self, decision: PermissionDecision) {
        _ = self.reply_tx.send(decision);
    }
}

pub type PermissionRequestReceiver = mpsc::UnboundedReceiver<PendingPermissionRequest>;

#[derive(Debug)]
pub struct TuiPermissionHandler {
    tx: mpsc::UnboundedSender<PendingPermissionRequest>,
    cache: Arc<SessionPermissionCache>,
}

impl TuiPermissionHandler {
    #[must_use]
    pub fn session_cache(&self) -> Arc<SessionPermissionCache> {
        Arc::clone(&self.cache)
    }
}

#[async_trait]
impl PermissionHandler for TuiPermissionHandler {
    fn handles_unspecified(&self) -> bool {
        false
    }

    async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
        if let Some(decision) = self.cache.lookup(request) {
            return decision;
        }
        let cache_target = classify_permission_target(request);
        let (reply_tx, reply_rx) = oneshot::channel();
        let pending = PendingPermissionRequest {
            tool_name: request.tool_name.to_owned(),
            arguments: request.arguments.clone(),
            reason: request.reason.map(str::to_owned),
            cache_target,
            reply_tx,
        };
        if self.tx.send(pending).is_err() {
            return PermissionDecision::Deny;
        }
        reply_rx.await.unwrap_or(PermissionDecision::Deny)
    }
}

pub fn permission_channel() -> (Arc<TuiPermissionHandler>, PermissionRequestReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let cache = Arc::new(SessionPermissionCache::new());
    (Arc::new(TuiPermissionHandler { tx, cache }), rx)
}
