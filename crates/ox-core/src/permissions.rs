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

/// Result returned by [`evaluate_tool_permission`] and [`evaluate_permission_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionCheckOutcome {
    /// Final permission decision.
    pub decision: PermissionDecision,
    /// Optional human-readable reason for the decision.
    pub reason: Option<String>,
}

/// Evaluates whether `tool_name` with `arguments` may execute.
///
/// Precedence:
/// 1. `PermissionRequest` hooks (`Allow` allows, `Deny` blocks, `Ask` delegates to handler).
/// 2. If no hook rendered a decision and no handler opts into unspecified checks, allow.
/// 3. Fallback [`PermissionHandler`], or [`PermissionDecision::Ask`] (fail-closed) if absent.
pub async fn evaluate_tool_permission(
    ctx: &PermissionGateContext<'_>,
    tool_name: &str,
    arguments: &Value,
    reason: Option<&str>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, tool_name, arguments, reason, true).await
}

/// Evaluates an explicit `host/ask_permission` request from a plugin.
///
/// Unlike [`evaluate_tool_permission`], an unmatched hook falls through directly to the fallback
/// handler (or returns [`PermissionDecision::Ask`] when none is attached).
pub async fn evaluate_permission_request(
    ctx: &PermissionGateContext<'_>,
    tool_name: &str,
    arguments: &Value,
    reason: Option<&str>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, tool_name, arguments, reason, false).await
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
    tool_name: &str,
    arguments: &Value,
    reason: Option<&str>,
    allow_when_unspecified: bool,
) -> PermissionCheckOutcome {
    let hook_outcome = if ctx.hooks.is_empty() {
        None
    } else {
        let perm_input = HookInput::permission_request(
            ctx.cwd,
            tool_name,
            arguments.clone(),
            reason.map(str::to_owned),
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

    let effective_reason = hook_reason.as_deref().or(reason);
    match ctx.handler {
        Some(handler) => {
            let decision = handler.check(tool_name, arguments, effective_reason).await;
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
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{PermissionGateContext, evaluate_permission_request, evaluate_tool_permission};
    use crate::agent::PermissionHandler;
    use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};

    #[tokio::test]
    async fn evaluate_tool_permission_follows_three_step_precedence() {
        let dir = TempDir::new().expect("create temp dir");
        let args = json!({ "command": "cargo test" });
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
        let allowed = evaluate_tool_permission(&allow_ctx, "bash", &args, None).await;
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
        let denied = evaluate_tool_permission(&deny_ctx, "bash", &args, None).await;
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
        let passthrough = evaluate_tool_permission(&passthrough_ctx, "bash", &args, None).await;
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
        let fail_closed = evaluate_tool_permission(&no_handler_ctx, "bash", &args, None).await;
        assert_eq!(fail_closed.decision, PermissionDecision::Ask);
        assert_eq!(fail_closed.reason.as_deref(), Some("confirm shell"));

        let ask_ctx = PermissionGateContext {
            cwd: dir.path(),
            trusted: None,
            session_id: Some("session-1"),
            hooks: &ask_hooks,
            handler: Some(&interactive_handler),
        };
        let prompted = evaluate_tool_permission(&ask_ctx, "bash", &args, None).await;
        assert_eq!(prompted.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 1);

        let explicit =
            evaluate_permission_request(&passthrough_ctx, "bash", &args, Some("plugin check"))
                .await;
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

        async fn check(
            &self,
            _tool_name: &str,
            _arguments: &Value,
            _reason: Option<&str>,
        ) -> PermissionDecision {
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
