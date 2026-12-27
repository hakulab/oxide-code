//! Interactive tool permission bridge between [`Agent`](ox_core::agent::Agent) and
//! [`App`](crate::App).

use std::sync::Arc;

use async_trait::async_trait;
use ox_core::agent::{PermissionHandler, PermissionRequest};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::{
    PermissionCacheTarget, PermissionDecisionScope, SessionPermissionCache,
    classify_permission_target,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::app::SessionTarget;

#[derive(Debug)]
pub struct PendingPermissionRequest {
    pub target: SessionTarget,
    pub request_id: Option<String>,
    pub tool_name: String,
    pub arguments: Value,
    pub reason: Option<String>,
    pub cache_target: PermissionCacheTarget,
    reply_tx: oneshot::Sender<PermissionDecision>,
    scope_reply_tx: Option<oneshot::Sender<PermissionDecisionScope>>,
}

impl PendingPermissionRequest {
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
            target: SessionTarget::Root,
            request_id: None,
            tool_name,
            arguments,
            reason,
            cache_target,
            reply_tx,
            scope_reply_tx: None,
        }
    }

    #[must_use]
    pub fn with_target(mut self, target: SessionTarget) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    #[must_use]
    pub fn with_cache_target(mut self, cache_target: PermissionCacheTarget) -> Self {
        self.cache_target = cache_target;
        self
    }

    #[must_use]
    pub fn with_scope_reply(mut self, scope_tx: oneshot::Sender<PermissionDecisionScope>) -> Self {
        self.scope_reply_tx = Some(scope_tx);
        self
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

    pub fn respond_with_scope(self, decision: PermissionDecision, scope: PermissionDecisionScope) {
        if let Some(scope_tx) = self.scope_reply_tx {
            _ = scope_tx.send(scope);
        }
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

    fn lookup_cached(&self, request: &PermissionRequest<'_>) -> Option<PermissionDecision> {
        self.cache.lookup(request)
    }

    async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
        if !request.bypass_session_cache
            && let Some(decision) = self.cache.lookup(request)
        {
            return decision;
        }
        let cache_target = classify_permission_target(request);
        let (reply_tx, reply_rx) = oneshot::channel();
        let pending = PendingPermissionRequest {
            target: SessionTarget::Root,
            request_id: None,
            tool_name: request.tool_name.to_owned(),
            arguments: request.arguments.clone(),
            reason: request.reason.map(str::to_owned),
            cache_target,
            reply_tx,
            scope_reply_tx: None,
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

#[cfg(test)]
mod tests {
    use ox_core::agent::{PermissionHandler as _, PermissionRequest};
    use ox_core::hooks::PermissionDecision;
    use ox_core::permissions::PermissionCacheTarget;
    use serde_json::json;

    use super::permission_channel;

    #[tokio::test]
    async fn lookup_cached_and_bypass_session_cache_skip_cache_and_mark_uncacheable() {
        let (handler, mut rx) = permission_channel();
        let args = json!({ "path": ".git/hooks/pre-commit" });
        let req = PermissionRequest::new("edit", &args);

        assert_eq!(handler.lookup_cached(&req), None);
        assert!(
            handler
                .session_cache()
                .record(&req, PermissionDecision::Allow)
        );
        assert_eq!(handler.lookup_cached(&req), Some(PermissionDecision::Allow));

        let check_task = tokio::spawn({
            let handler = std::sync::Arc::clone(&handler);
            async move {
                let args = json!({ "path": ".git/hooks/pre-commit" });
                let req = PermissionRequest::new("edit", &args).with_bypass_session_cache(true);
                handler.check(&req).await
            }
        });

        let pending = rx
            .recv()
            .await
            .expect("bypass_session_cache must prompt instead of using cache");
        assert_eq!(pending.cache_target, PermissionCacheTarget::Uncacheable);
        pending.respond(PermissionDecision::Deny);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Deny);
    }
}
