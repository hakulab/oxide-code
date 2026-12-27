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
        (session_target_for_agent_id(request.agent_id) == SessionTarget::Root)
            .then(|| self.cache.lookup(request))
            .flatten()
    }

    async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
        let target = session_target_for_agent_id(request.agent_id);
        if target == SessionTarget::Root
            && !request.bypass_session_cache
            && let Some(decision) = self.cache.lookup(request)
        {
            return decision;
        }
        let cache_target = classify_permission_target(request);
        let (reply_tx, reply_rx) = oneshot::channel();
        let pending = PendingPermissionRequest {
            target,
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

fn session_target_for_agent_id(agent_id: Option<&str>) -> SessionTarget {
    let Some(raw) = agent_id else {
        return SessionTarget::Root;
    };
    let subagent_name = raw
        .strip_prefix("subagent:")
        .or_else(|| raw.strip_prefix("teammate:"))
        .filter(|name| !name.is_empty());
    match subagent_name {
        Some(name) => SessionTarget::Subagent(name.to_owned()),
        None => SessionTarget::Root,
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

    #[tokio::test]
    async fn agent_id_routes_to_subagent_target_and_bypasses_root_cache() {
        let (handler, mut rx) = permission_channel();
        let args = json!({ "command": "cargo test" });
        let root_req = PermissionRequest::new("bash", &args);
        assert!(
            handler
                .session_cache()
                .record(&root_req, PermissionDecision::Allow)
        );
        assert_eq!(
            handler.lookup_cached(&root_req),
            Some(PermissionDecision::Allow)
        );

        let sub_req = PermissionRequest::new("bash", &args).with_agent_id(Some("subagent:worker"));
        assert_eq!(handler.lookup_cached(&sub_req), None);

        let teammate_req =
            PermissionRequest::new("bash", &args).with_agent_id(Some("teammate:peer-1"));
        assert_eq!(handler.lookup_cached(&teammate_req), None);

        let other_req = PermissionRequest::new("bash", &args).with_agent_id(Some("root"));
        assert_eq!(
            handler.lookup_cached(&other_req),
            Some(PermissionDecision::Allow)
        );

        let check_sub = tokio::spawn({
            let handler = std::sync::Arc::clone(&handler);
            async move {
                let args = json!({ "command": "cargo test" });
                let req =
                    PermissionRequest::new("bash", &args).with_agent_id(Some("subagent:worker"));
                handler.check(&req).await
            }
        });
        let pending = rx.recv().await.expect("subagent permission request");
        assert_eq!(
            pending.target,
            crate::app::SessionTarget::Subagent("worker".to_owned())
        );
        pending.respond(PermissionDecision::Allow);
        assert_eq!(check_sub.await.expect("join"), PermissionDecision::Allow);

        let check_tm = tokio::spawn({
            let handler = std::sync::Arc::clone(&handler);
            async move {
                let args = json!({ "command": "cargo test" });
                let req =
                    PermissionRequest::new("bash", &args).with_agent_id(Some("teammate:peer-1"));
                handler.check(&req).await
            }
        });
        let pending_tm = rx.recv().await.expect("teammate permission request");
        assert_eq!(
            pending_tm.target,
            crate::app::SessionTarget::Subagent("peer-1".to_owned())
        );
        pending_tm.respond(PermissionDecision::Deny);
        assert_eq!(check_tm.await.expect("join"), PermissionDecision::Deny);
    }
}
