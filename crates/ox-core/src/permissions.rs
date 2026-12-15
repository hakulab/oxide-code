//! Unified tool permission gate.

use std::path::Path;

use serde_json::Value;

use crate::agent::PermissionHandler;
use crate::hooks::{HookInput, HookRunner, PermissionDecision};

/// Runtime inputs for [`evaluate_tool_permission`] and [`evaluate_permission_request`].
pub struct PermissionGateContext<'a> {
    /// Working directory for hook payloads.
    pub cwd: &'a Path,
    /// Whether the host trusts `cwd` to load project-local state or configuration.
    pub trusted: Option<bool>,
    /// Active session identifier, if any.
    pub session_id: Option<&'a str>,
    /// Lifecycle hook runner consulted for `PermissionRequest` hooks.
    pub hooks: &'a HookRunner,
    /// Optional interactive or programmatic fallback permission handler.
    pub handler: Option<&'a dyn PermissionHandler>,
}

/// Structured permission request passed to [`evaluate_tool_permission`],
/// [`evaluate_permission_request`], and [`PermissionHandler::check`].
#[derive(Debug, Clone)]
pub struct PermissionRequest<'a> {
    /// Name of the tool requesting permission.
    pub tool_name: &'a str,
    /// JSON arguments passed to the tool.
    pub arguments: &'a Value,
    /// Optional human-readable reason for the permission check.
    pub reason: Option<&'a str>,
    /// Optional tool call identifier associated with this invocation.
    pub tool_call_id: Option<&'a str>,
    /// Optional concise single-line summary extracted from the tool arguments.
    pub summary: Option<&'a str>,
    /// Whether the tool is declared read-only, when known.
    pub read_only: Option<bool>,
}

impl<'a> PermissionRequest<'a> {
    /// Creates a [`PermissionRequest`] for `tool_name` and `arguments`.
    #[must_use]
    pub const fn new(tool_name: &'a str, arguments: &'a Value) -> Self {
        Self {
            tool_name,
            arguments,
            reason: None,
            tool_call_id: None,
            summary: None,
            read_only: None,
        }
    }

    /// Attaches an optional human-readable reason.
    #[must_use]
    pub const fn with_reason(mut self, reason: Option<&'a str>) -> Self {
        self.reason = reason;
        self
    }

    /// Attaches an optional tool call identifier.
    #[must_use]
    pub const fn with_tool_call_id(mut self, tool_call_id: Option<&'a str>) -> Self {
        self.tool_call_id = tool_call_id;
        self
    }

    /// Attaches an optional concise single-line summary.
    #[must_use]
    pub const fn with_summary(mut self, summary: Option<&'a str>) -> Self {
        self.summary = summary;
        self
    }

    /// Attaches whether the tool is declared read-only.
    #[must_use]
    pub const fn with_read_only(mut self, read_only: Option<bool>) -> Self {
        self.read_only = read_only;
        self
    }
}

/// Result returned by [`evaluate_tool_permission`] and [`evaluate_permission_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionCheckOutcome {
    /// Final permission decision.
    pub decision: PermissionDecision,
    /// Optional human-readable reason for the decision.
    pub reason: Option<String>,
}

/// Evaluates whether `request` may execute.
///
/// Precedence:
/// 1. `PermissionRequest` hooks (`Allow` allows, `Deny` blocks, `Ask` delegates to handler).
/// 2. If no hook rendered a decision and no handler opts into unspecified checks, allow.
/// 3. Fallback [`PermissionHandler`], or [`PermissionDecision::Ask`] (fail-closed) if absent.
pub async fn evaluate_tool_permission(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, request, true).await
}

/// Evaluates an explicit `host/ask_permission` request from a plugin.
///
/// Unlike [`evaluate_tool_permission`], an unmatched hook falls through directly to the fallback
/// handler (or returns [`PermissionDecision::Ask`] when none is attached).
pub async fn evaluate_permission_request(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, request, false).await
}

/// Formats a consistent error message when a tool invocation is blocked by the permission gate.
#[must_use]
pub fn format_permission_denied(decision: PermissionDecision, reason: Option<&str>) -> String {
    let approval_required = decision == PermissionDecision::Ask;
    match (approval_required, reason) {
        (false, Some(r)) => format!("Permission denied: {r}"),
        (false, None) => "Permission denied".to_owned(),
        (true, Some(r)) => format!("Permission denied: approval required ({r})"),
        (true, None) => "Permission denied: approval required".to_owned(),
    }
}

async fn evaluate_permission_inner(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
    allow_when_unspecified: bool,
) -> PermissionCheckOutcome {
    let hook_outcome = if ctx.hooks.is_empty() {
        None
    } else {
        let perm_input = HookInput::permission_request(
            ctx.cwd,
            request.tool_name,
            request.arguments.clone(),
            request.reason.map(str::to_owned),
        )
        .with_trusted(ctx.trusted)
        .with_session_id(ctx.session_id.map(str::to_owned));
        ctx.hooks.evaluate_permission(&perm_input).await
    };

    let (hook_decision, hook_reason) = match hook_outcome {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    };

    match hook_decision {
        Some(PermissionDecision::Allow) => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Allow,
                reason: hook_reason,
            };
        }

        Some(PermissionDecision::Deny) => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Deny,
                reason: hook_reason,
            };
        }

        Some(PermissionDecision::Ask) | None => {}
    }

    if allow_when_unspecified
        && hook_decision.is_none()
        && ctx.handler.is_none_or(|h| !h.handles_unspecified())
    {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Allow,
            reason: None,
        };
    }

    let effective_reason = hook_reason.as_deref().or(request.reason);
    match ctx.handler {
        Some(handler) => {
            let effective_request = PermissionRequest {
                reason: effective_reason,
                ..*request
            };
            let decision = handler.check(&effective_request).await;
            PermissionCheckOutcome {
                decision,
                reason: None,
            }
        }

        None => PermissionCheckOutcome {
            decision: PermissionDecision::Ask,
            reason: effective_reason.map(str::to_owned),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        PermissionGateContext, PermissionRequest, evaluate_permission_request,
        evaluate_tool_permission,
    };
    use crate::agent::PermissionHandler;
    use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};

    #[tokio::test]
    async fn evaluate_tool_permission_follows_three_step_precedence() {
        let dir = TempDir::new().expect("create temp dir");
        let args = json!({ "command": "cargo test" });
        let req = PermissionRequest::new("bash", &args);
        let interactive_handler = CountingHandler {
            decision: PermissionDecision::Allow,
            handles_unspecified: false,
            calls: AtomicUsize::new(0),
        };

        let allow_hooks = permission_hook("allow", "approved by policy");
        let allow_ctx = PermissionGateContext {
            cwd: dir.path(),
            trusted: None,
            session_id: Some("session-1"),
            hooks: &allow_hooks,
            handler: Some(&interactive_handler),
        };
        let allowed = evaluate_tool_permission(&allow_ctx, &req).await;
        assert_eq!(allowed.decision, PermissionDecision::Allow);
        assert_eq!(allowed.reason.as_deref(), Some("approved by policy"));
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 0);

        let deny_hooks = permission_hook("deny", "forbidden by policy");
        let deny_ctx = PermissionGateContext {
            cwd: dir.path(),
            trusted: None,
            session_id: Some("session-1"),
            hooks: &deny_hooks,
            handler: Some(&interactive_handler),
        };
        let denied = evaluate_tool_permission(&deny_ctx, &req).await;
        assert_eq!(denied.decision, PermissionDecision::Deny);
        assert_eq!(denied.reason.as_deref(), Some("forbidden by policy"));
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 0);

        let empty_hooks = HookRunner::default();
        let passthrough_ctx = PermissionGateContext {
            cwd: dir.path(),
            trusted: None,
            session_id: Some("session-1"),
            hooks: &empty_hooks,
            handler: Some(&interactive_handler),
        };
        let passthrough = evaluate_tool_permission(&passthrough_ctx, &req).await;
        assert_eq!(passthrough.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 0);

        let ask_hooks = permission_hook("ask", "confirm shell");
        let no_handler_ctx = PermissionGateContext {
            cwd: dir.path(),
            trusted: None,
            session_id: Some("session-1"),
            hooks: &ask_hooks,
            handler: None,
        };
        let fail_closed = evaluate_tool_permission(&no_handler_ctx, &req).await;
        assert_eq!(fail_closed.decision, PermissionDecision::Ask);
        assert_eq!(fail_closed.reason.as_deref(), Some("confirm shell"));

        let ask_ctx = PermissionGateContext {
            cwd: dir.path(),
            trusted: None,
            session_id: Some("session-1"),
            hooks: &ask_hooks,
            handler: Some(&interactive_handler),
        };
        let prompted = evaluate_tool_permission(&ask_ctx, &req).await;
        assert_eq!(prompted.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 1);

        let explicit_req = PermissionRequest::new("bash", &args).with_reason(Some("plugin check"));
        let explicit = evaluate_permission_request(&passthrough_ctx, &explicit_req).await;
        assert_eq!(explicit.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 2);
    }

    struct CountingHandler {
        decision: PermissionDecision,
        handles_unspecified: bool,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl PermissionHandler for CountingHandler {
        fn handles_unspecified(&self) -> bool {
            self.handles_unspecified
        }

        async fn check(&self, _request: &PermissionRequest<'_>) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision
        }
    }

    fn permission_hook(decision: &str, reason: &str) -> HookRunner {
        let script = format!(
            r#"printf '{{"hookSpecificOutput":{{"permissionDecision":"{decision}","permissionDecisionReason":"{reason}"}}}}\n'"#
        );
        HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["bash".into()],
            command: vec!["sh".into(), "-c".into(), script],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }])
    }
}
