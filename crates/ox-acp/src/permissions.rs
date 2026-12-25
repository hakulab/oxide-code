//! Bidirectional ACP permission bridge and tool presentation metadata.

use std::sync::Arc;

use async_trait::async_trait;
use ox_core::agent::{PermissionHandler, PermissionRequest};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::{
    PermissionCacheTarget, SessionPermissionCache, classify_permission_target,
};
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// Pending permission request awaiting an ACP `session/request_permission` response.
#[derive(Debug)]
pub(crate) struct PendingAcpPermission {
    pub(crate) is_root: bool,
    pub(crate) tool_call_id: Option<String>,
    pub(crate) tool_name: String,
    pub(crate) arguments: Value,
    pub(crate) reason: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) read_only: Option<bool>,
    pub(crate) cache_target: PermissionCacheTarget,
    cache: Arc<SessionPermissionCache>,
    reply_tx: oneshot::Sender<PermissionDecision>,
}

impl PendingAcpPermission {
    pub(crate) fn lookup_cached(&self) -> Option<PermissionDecision> {
        if !self.cache_target.is_cacheable() {
            return None;
        }
        self.cache.lookup(&self.as_permission_request())
    }

    pub(crate) fn record_session_decision(&self, decision: PermissionDecision) {
        _ = self.cache.record(&self.as_permission_request(), decision);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.reply_tx.is_closed()
    }

    pub(crate) fn respond(self, decision: PermissionDecision) {
        _ = self.reply_tx.send(decision);
    }

    fn as_permission_request(&self) -> PermissionRequest<'_> {
        PermissionRequest::new(&self.tool_name, &self.arguments)
            .with_reason(self.reason.as_deref())
            .with_tool_call_id(self.tool_call_id.as_deref())
            .with_summary(self.summary.as_deref())
            .with_read_only(self.read_only)
    }
}

/// [`PermissionHandler`] forwarding tool approval requests to the ACP stdio event loop.
#[derive(Debug)]
pub(crate) struct AcpPermissionHandler {
    tx: mpsc::UnboundedSender<PendingAcpPermission>,
    cache: Arc<SessionPermissionCache>,
    is_root: bool,
}

impl AcpPermissionHandler {
    pub(crate) fn for_subagent(&self) -> Arc<Self> {
        Arc::new(Self {
            tx: self.tx.clone(),
            cache: Arc::clone(&self.cache),
            is_root: false,
        })
    }
}

#[async_trait]
impl PermissionHandler for AcpPermissionHandler {
    fn handles_unspecified(&self) -> bool {
        true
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
        let cache_target = if request.bypass_session_cache {
            PermissionCacheTarget::Uncacheable
        } else {
            classify_permission_target(request)
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        let pending = PendingAcpPermission {
            is_root: self.is_root,
            tool_call_id: request.tool_call_id.map(str::to_owned),
            tool_name: request.tool_name.to_owned(),
            arguments: request.arguments.clone(),
            reason: request.reason.map(str::to_owned),
            summary: request.summary.map(str::to_owned),
            read_only: request.read_only,
            cache_target,
            cache: Arc::clone(&self.cache),
            reply_tx,
        };
        if self.tx.send(pending).is_err() {
            return PermissionDecision::Deny;
        }
        reply_rx.await.unwrap_or(PermissionDecision::Deny)
    }
}

/// Creates a paired [`AcpPermissionHandler`] and receiver for an ACP session.
pub(crate) fn permission_channel() -> (
    Arc<AcpPermissionHandler>,
    mpsc::UnboundedReceiver<PendingAcpPermission>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let cache = Arc::new(SessionPermissionCache::new());
    (
        Arc::new(AcpPermissionHandler {
            tx,
            cache,
            is_root: true,
        }),
        rx,
    )
}

/// Maps an `ox` tool name and optional `read_only` hint to an ACP `ToolKind` string.
#[must_use]
pub(crate) fn classify_tool_kind(name: &str, read_only: Option<bool>) -> &'static str {
    match name {
        "read" | "bash_output" | "load_skill" | "load_tool_schemas" | "list_peers" => "read",
        "glob" | "grep" => "search",
        "edit" | "write" => "edit",
        "bash" | "bash_stop" => "execute",
        EXIT_PLAN_MODE_TOOL_NAME => "switch_mode",
        _ if read_only == Some(true) => "read",
        _ => "other",
    }
}

/// Formats a human-readable ACP tool title from `name` and an optional argument `summary`.
#[must_use]
pub(crate) fn format_tool_title(name: &str, summary: Option<&str>) -> String {
    match summary.map(str::trim).filter(|s| !s.is_empty()) {
        Some(summary) => format!("{name}: {summary}"),
        None => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use ox_core::agent::{PermissionHandler as _, PermissionRequest};
    use ox_core::hooks::PermissionDecision;
    use serde_json::json;

    use super::{classify_tool_kind, format_tool_title, permission_channel};

    #[test]
    fn classify_tool_kind_maps_known_tools_and_fallbacks() {
        let cases = [
            ("read", None, "read"),
            ("bash_output", None, "read"),
            ("load_skill", None, "read"),
            ("load_tool_schemas", None, "read"),
            ("list_peers", None, "read"),
            ("glob", None, "search"),
            ("grep", None, "search"),
            ("edit", None, "edit"),
            ("write", None, "edit"),
            ("bash", None, "execute"),
            ("bash_stop", None, "execute"),
            ("exit_plan_mode", Some(true), "switch_mode"),
            ("custom_reader", Some(true), "read"),
            ("custom_writer", Some(false), "other"),
            ("custom_unknown", None, "other"),
        ];

        for (name, read_only, expected) in cases {
            assert_eq!(
                classify_tool_kind(name, read_only),
                expected,
                "kind mismatch for {name} (read_only={read_only:?})"
            );
        }
    }

    #[test]
    fn format_tool_title_includes_non_empty_summary() {
        assert_eq!(
            format_tool_title("read", Some("src/main.rs")),
            "read: src/main.rs"
        );
        assert_eq!(
            format_tool_title("bash", Some("  cargo test  ")),
            "bash: cargo test"
        );
        assert_eq!(format_tool_title("read", Some("   ")), "read");
        assert_eq!(format_tool_title("read", None), "read");
    }

    #[tokio::test]
    async fn acp_permission_handler_fails_closed_when_channel_closes() {
        let (handler, rx) = permission_channel();
        assert!(handler.handles_unspecified());
        drop(rx);

        let args = json!({ "command": "ls" });
        let req = PermissionRequest::new("bash", &args);
        assert_eq!(handler.check(&req).await, PermissionDecision::Deny);
    }

    #[tokio::test]
    async fn acp_permission_handler_lookup_cached_and_bypass_session_cache() {
        let (handler, mut rx) = permission_channel();
        let args = json!({ "path": ".git/hooks/pre-commit" });
        let req = PermissionRequest::new("edit", &args);

        assert_eq!(handler.lookup_cached(&req), None);
        assert!(handler.cache.record(&req, PermissionDecision::Allow));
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
            .expect("bypass_session_cache must skip cache and enqueue pending permission");
        assert!(!pending.cache_target.is_cacheable());
        assert_eq!(
            pending.lookup_cached(),
            None,
            "uncacheable pending request must not resolve from session cache"
        );
        pending.respond(PermissionDecision::Deny);
        assert_eq!(check_task.await.expect("join"), PermissionDecision::Deny);
    }
}
