//! Unified tool permission gate.

mod cache;

use std::path::Path;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use cache::{
    PermissionCacheTarget, PermissionDecisionScope, PermissionRuleKey, SessionPermissionCache,
    classify_permission_target,
};
pub use ox_protocol::plugin::SessionMode;

use crate::agent::PermissionHandler;
use crate::hooks::{HookEvent, HookInput, HookOutcome, HookRunner, PermissionDecision};
use crate::tools::EXIT_PLAN_MODE_TOOL_NAME;

/// User-facing guidance emitted when [`SessionMode::Auto`] is requested without an active
/// permission classifier.
pub const AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE: &str = "Auto mode requires a permission classifier: enable [file_edits] or [auto_classifier] in guard.toml (ox-plugin-guard) or configure a PermissionRequest hook";

/// Runtime inputs for [`evaluate_tool_permission`] and [`evaluate_permission_request`].
pub struct PermissionGateContext<'a> {
    /// Working directory for hook payloads.
    pub cwd: &'a Path,
    /// Whether the host trusts `cwd` to load project-local state or configuration.
    pub trusted: Option<bool>,
    /// Active session identifier, if any.
    pub session_id: Option<&'a str>,
    /// Active session execution and approval posture.
    pub session_mode: SessionMode,
    /// Lifecycle hook runner consulted for `PermissionRequest` hooks.
    pub hooks: &'a HookRunner,
    /// Optional interactive or programmatic fallback permission handler.
    pub handler: Option<&'a dyn PermissionHandler>,
    /// Active model identifier forwarded to `PermissionRequest` hooks, if any.
    pub model: Option<&'a str>,
    /// Active provider name forwarded to `PermissionRequest` hooks, if any.
    pub provider: Option<&'a str>,
    /// Optional cancellation token propagated to `PermissionRequest` hooks.
    pub cancel: Option<&'a CancellationToken>,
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

/// Result returned by [`evaluate_pre_tool_use`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreToolUseDecision {
    /// Allow the tool invocation to proceed, optionally appending `system_message`.
    Allow {
        /// Optional context string returned by a hook.
        system_message: Option<String>,
    },
    /// Block the tool invocation with a formatted error message.
    Block {
        /// Human-readable reason returned to the caller.
        message: String,
    },
}

/// Evaluates [`HookEvent::PreToolUse`] hooks for a tool
/// invocation, updating `arguments` in place when a hook rewrites the tool input.
///
/// Agent tool dispatch appends any returned `system_message` to tool output, while
/// `host/invoke_tool` omits `system_message` to preserve structured tool outputs.
pub async fn evaluate_pre_tool_use(
    ctx: &PermissionGateContext<'_>,
    tool_name: &str,
    arguments: &mut Value,
    read_only: Option<bool>,
) -> PreToolUseDecision {
    if !ctx.hooks.has_hooks_for(HookEvent::PreToolUse) {
        return PreToolUseDecision::Allow {
            system_message: None,
        };
    }

    let pre_input = HookInput::pre_tool_use(ctx.cwd, tool_name, arguments.clone())
        .with_trusted(ctx.trusted)
        .with_session_id(ctx.session_id.map(str::to_owned))
        .with_session_mode(ctx.session_mode)
        .with_tool_read_only(read_only);

    match ctx.hooks.run(&pre_input).await {
        HookOutcome::Block { reason } => PreToolUseDecision::Block {
            message: format!("Blocked by hook: {reason}"),
        },

        HookOutcome::Allow {
            system_message,
            updated_input,
        } => {
            if let Some(updated) = updated_input {
                *arguments = updated;
            }
            PreToolUseDecision::Allow { system_message }
        }

        HookOutcome::Error { .. } => PreToolUseDecision::Allow {
            system_message: None,
        },
    }
}

/// Evaluates whether `request` may execute.
///
/// Precedence:
/// 1. [`SessionMode::Yolo`] allows immediately, bypassing `PermissionRequest` hooks and handlers.
/// 2. `PermissionRequest` hooks (`Deny` blocks, `Allow` allows unless `request` is an unsandboxed
///    `bash` invocation with `sandbox: false`, and `Ask` delegates to the handler).
/// 3. Read-only pass-through allows when `request.read_only == Some(true)`, not unsandboxed `bash`,
///    no hook decided, and no handler opts into unspecified checks.
/// 4. Unsandboxed `bash` (`sandbox: false`) and non-read-only tools with no decisive hook verdict
///    (including `Auto` classifier no-opinion, timeout, or error) delegate to the fallback
///    [`PermissionHandler`], or return [`PermissionDecision::Ask`] if absent.
pub async fn evaluate_tool_permission(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, request, true).await
}

/// Evaluates an explicit `host/ask_permission` request from a plugin.
///
/// Unlike [`evaluate_tool_permission`], skips unspecified pass-through so an unmatched hook falls
/// through to the fallback handler or returns [`PermissionDecision::Ask`] when absent.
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

/// Formats a consistent error message when a mutating tool is blocked in [`SessionMode::Plan`].
#[must_use]
pub fn format_plan_mode_tool_disabled(tool_name: &str, suggest_exit: bool) -> String {
    let base = format!("Tool `{tool_name}` is disabled in Plan mode (read-only tools only).");
    if suggest_exit {
        format!("{base} Call `{EXIT_PLAN_MODE_TOOL_NAME}` to request leaving Plan mode.")
    } else {
        base
    }
}

async fn evaluate_permission_inner(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
    allow_when_unspecified: bool,
) -> PermissionCheckOutcome {
    if ctx.session_mode == SessionMode::Yolo {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Allow,
            reason: None,
        };
    }

    let unsandboxed_bash = is_unsandboxed_bash(request);

    let mut matched_permission_hook = false;
    let hook_outcome = if ctx.hooks.has_hooks_for(HookEvent::PermissionRequest) {
        let perm_input = build_permission_hook_input(ctx, request);
        matched_permission_hook = ctx.hooks.has_matching_hook(&perm_input);
        ctx.hooks
            .evaluate_permission_cancellable(&perm_input, ctx.cancel)
            .await
    } else {
        None
    };

    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Ask,
            reason: None,
        };
    }

    let (hook_decision, hook_reason) = match hook_outcome {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    };

    match hook_decision {
        Some(PermissionDecision::Allow) if !unsandboxed_bash => {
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

        Some(PermissionDecision::Allow | PermissionDecision::Ask) | None => {}
    }

    let requires_approval = unsandboxed_bash || request.read_only != Some(true);

    if allow_when_unspecified
        && !requires_approval
        && hook_decision.is_none()
        && ctx.handler.is_none_or(|h| !h.handles_unspecified())
    {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Allow,
            reason: None,
        };
    }

    let unsandboxed_reason = unsandboxed_bash.then(|| format_unsandboxed_bash_reason(request));
    let default_reason = requires_approval
        .then_some(default_approval_reason(
            ctx.session_mode,
            matched_permission_hook,
        ))
        .filter(|reason| !reason.is_empty());
    let effective_reason = unsandboxed_reason
        .as_deref()
        .or(hook_reason.as_deref())
        .or(request.reason)
        .or(default_reason);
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

fn is_unsandboxed_bash(request: &PermissionRequest<'_>) -> bool {
    request.tool_name == "bash" && request.arguments.get("sandbox") == Some(&Value::Bool(false))
}

fn format_unsandboxed_bash_reason(request: &PermissionRequest<'_>) -> String {
    let detail = request
        .arguments
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match detail {
        Some(detail) => format!("Unsandboxed bash execution requested: {detail}"),
        None => "Unsandboxed bash execution requested".to_owned(),
    }
}

const fn default_approval_reason(mode: SessionMode, matched_permission_hook: bool) -> &'static str {
    match mode {
        SessionMode::Manual => "Manual mode requires approval",
        SessionMode::Auto => {
            if matched_permission_hook {
                "Auto mode classifier did not approve this tool"
            } else {
                "Auto mode requires approval (no classifier matched this tool)"
            }
        }
        SessionMode::Plan => "Plan mode requires approval",
        SessionMode::Yolo => "",
    }
}

fn build_permission_hook_input(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
) -> HookInput {
    let mut input = HookInput::permission_request(
        ctx.cwd,
        request.tool_name,
        request.arguments.clone(),
        request.reason.map(str::to_owned),
    )
    .with_trusted(ctx.trusted)
    .with_session_id(ctx.session_id.map(str::to_owned))
    .with_session_mode(ctx.session_mode)
    .with_tool_read_only(request.read_only);
    if let Some(model) = ctx.model {
        input = input.with_model(model);
    }
    if let Some(provider) = ctx.provider {
        input = input.with_provider(Some(provider.to_owned()));
    }
    input
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{
        PermissionGateContext, PermissionRequest, SessionMode, evaluate_permission_request,
        evaluate_tool_permission,
    };
    use crate::agent::PermissionHandler;
    use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use crate::test_support::hook_response;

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
        let allow_ctx = gate_ctx(
            dir.path(),
            SessionMode::Auto,
            &allow_hooks,
            Some(&interactive_handler),
        );
        let allowed = evaluate_tool_permission(&allow_ctx, &req).await;
        assert_eq!(allowed.decision, PermissionDecision::Allow);
        assert_eq!(allowed.reason.as_deref(), Some("approved by policy"));
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 0);

        let deny_hooks = permission_hook("deny", "forbidden by policy");
        let deny_ctx = gate_ctx(
            dir.path(),
            SessionMode::Auto,
            &deny_hooks,
            Some(&interactive_handler),
        );
        let denied = evaluate_tool_permission(&deny_ctx, &req).await;
        assert_eq!(denied.decision, PermissionDecision::Deny);
        assert_eq!(denied.reason.as_deref(), Some("forbidden by policy"));
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 0);

        let empty_hooks = HookRunner::default();
        let readonly_req = PermissionRequest::new("read", &args).with_read_only(Some(true));
        let passthrough_ctx = gate_ctx(
            dir.path(),
            SessionMode::Auto,
            &empty_hooks,
            Some(&interactive_handler),
        );
        let passthrough = evaluate_tool_permission(&passthrough_ctx, &readonly_req).await;
        assert_eq!(passthrough.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 0);

        // Mutating tool in Auto mode without a decisive hook verdict safely degrades to Ask.
        let auto_no_opinion = evaluate_tool_permission(&passthrough_ctx, &req).await;
        assert_eq!(auto_no_opinion.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 1);

        let auto_headless_ctx = gate_ctx(dir.path(), SessionMode::Auto, &empty_hooks, None);
        let auto_fail_closed = evaluate_tool_permission(&auto_headless_ctx, &req).await;
        assert_eq!(auto_fail_closed.decision, PermissionDecision::Ask);
        assert_eq!(
            auto_fail_closed.reason.as_deref(),
            Some("Auto mode requires approval (no classifier matched this tool)")
        );

        let other_tool_hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["write".to_owned()],
            command: hook_response(r#"{"decision":"allow"}"#),
            timeout_ms: Some(2_000),
            on_error: HookErrorPolicy::Allow,
        }]);
        let unmatched_ctx = gate_ctx(dir.path(), SessionMode::Auto, &other_tool_hooks, None);
        let unmatched = evaluate_tool_permission(&unmatched_ctx, &req).await;
        assert_eq!(unmatched.decision, PermissionDecision::Ask);
        assert_eq!(
            unmatched.reason.as_deref(),
            Some("Auto mode requires approval (no classifier matched this tool)")
        );

        let matching_ask_no_reason = HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["bash".to_owned()],
            command: hook_response(
                r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","permissionDecision":"ask"}}"#,
            ),
            timeout_ms: Some(2_000),
            on_error: HookErrorPolicy::Allow,
        }]);
        let matching_ask_ctx =
            gate_ctx(dir.path(), SessionMode::Auto, &matching_ask_no_reason, None);
        let matching_ask = evaluate_tool_permission(&matching_ask_ctx, &req).await;
        assert_eq!(matching_ask.decision, PermissionDecision::Ask);
        assert_eq!(
            matching_ask.reason.as_deref(),
            Some("Auto mode classifier did not approve this tool")
        );

        let ask_hooks = permission_hook("ask", "confirm shell");
        let no_handler_ctx = gate_ctx(dir.path(), SessionMode::Auto, &ask_hooks, None);
        let fail_closed = evaluate_tool_permission(&no_handler_ctx, &req).await;
        assert_eq!(fail_closed.decision, PermissionDecision::Ask);
        assert_eq!(fail_closed.reason.as_deref(), Some("confirm shell"));

        let ask_ctx = gate_ctx(
            dir.path(),
            SessionMode::Auto,
            &ask_hooks,
            Some(&interactive_handler),
        );
        let prompted = evaluate_tool_permission(&ask_ctx, &req).await;
        assert_eq!(prompted.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 2);

        let explicit_req = PermissionRequest::new("bash", &args).with_reason(Some("plugin check"));
        let explicit = evaluate_permission_request(&passthrough_ctx, &explicit_req).await;
        assert_eq!(explicit.decision, PermissionDecision::Allow);
        assert_eq!(interactive_handler.calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn session_mode_cycles_and_parses_canonically() {
        assert_eq!(SessionMode::default(), SessionMode::Manual);
        assert_eq!(
            SessionMode::default_for_classifier(false),
            SessionMode::Manual
        );
        assert_eq!(SessionMode::default_for_classifier(true), SessionMode::Auto);
        assert_eq!(
            SessionMode::available(false),
            &[SessionMode::Manual, SessionMode::Plan, SessionMode::Yolo]
        );
        assert_eq!(SessionMode::available(true), SessionMode::ALL);
        assert_eq!(SessionMode::Auto.next(), SessionMode::Plan);
        assert_eq!(SessionMode::Plan.next(), SessionMode::Manual);
        assert_eq!(SessionMode::Manual.next(), SessionMode::Yolo);
        assert_eq!(SessionMode::Yolo.next(), SessionMode::Auto);
        assert_eq!(
            SessionMode::Manual.next_for_classifier(false),
            SessionMode::Plan
        );
        assert_eq!(
            SessionMode::Plan.next_for_classifier(false),
            SessionMode::Yolo
        );
        assert_eq!(
            SessionMode::Yolo.next_for_classifier(false),
            SessionMode::Manual
        );
        assert_eq!(
            SessionMode::Auto.next_for_classifier(false),
            SessionMode::Manual
        );

        for (raw, expected) in [
            ("auto", SessionMode::Auto),
            ("PLAN", SessionMode::Plan),
            (" Manual ", SessionMode::Manual),
            ("YOLO", SessionMode::Yolo),
        ] {
            assert_eq!(raw.parse::<SessionMode>().unwrap(), expected);
            assert_eq!(
                expected.to_string().parse::<SessionMode>().unwrap(),
                expected
            );
        }
        assert!("bogus".parse::<SessionMode>().is_err());
    }

    #[tokio::test]
    async fn yolo_mode_bypasses_hooks_and_handlers_and_manual_prompts_mutating_tools() {
        let dir = TempDir::new().expect("create temp dir");
        let args = json!({ "command": "rm -rf /tmp/test" });
        let mutating_req = PermissionRequest::new("bash", &args).with_read_only(Some(false));
        let readonly_req = PermissionRequest::new("read", &args).with_read_only(Some(true));
        let deny_hooks = permission_hook("deny", "blocked");
        let empty_hooks = HookRunner::default();
        let handler = CountingHandler {
            decision: PermissionDecision::Allow,
            handles_unspecified: false,
            calls: AtomicUsize::new(0),
        };

        // YOLO bypasses denying hooks and handlers on both tool and explicit permission checks.
        let yolo_ctx = gate_ctx(dir.path(), SessionMode::Yolo, &deny_hooks, Some(&handler));
        let yolo_tool = evaluate_tool_permission(&yolo_ctx, &mutating_req).await;
        assert_eq!(yolo_tool.decision, PermissionDecision::Allow);
        let yolo_explicit = evaluate_permission_request(&yolo_ctx, &mutating_req).await;
        assert_eq!(yolo_explicit.decision, PermissionDecision::Allow);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);

        // Manual mode prompts for non-read-only tools, but allows read-only tools without prompt.
        let manual_ctx = gate_ctx(
            dir.path(),
            SessionMode::Manual,
            &empty_hooks,
            Some(&handler),
        );
        let manual_readonly = evaluate_tool_permission(&manual_ctx, &readonly_req).await;
        assert_eq!(manual_readonly.decision, PermissionDecision::Allow);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);

        let manual_mutating = evaluate_tool_permission(&manual_ctx, &mutating_req).await;
        assert_eq!(manual_mutating.decision, PermissionDecision::Allow);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);

        // Manual mode without a handler fails closed with Ask for non-read-only tools.
        let manual_headless = gate_ctx(dir.path(), SessionMode::Manual, &empty_hooks, None);
        let fail_closed = evaluate_tool_permission(&manual_headless, &mutating_req).await;
        assert_eq!(fail_closed.decision, PermissionDecision::Ask);
        assert_eq!(
            fail_closed.reason.as_deref(),
            Some("Manual mode requires approval")
        );
    }

    #[tokio::test]
    async fn unsandboxed_bash_escalates_past_allow_hooks_but_honors_deny_and_yolo() {
        let dir = TempDir::new().expect("create temp dir");
        let args = json!({
            "command": "docker ps",
            "sandbox": false,
            "reason": "needs host docker socket",
        });
        let req = PermissionRequest::new("bash", &args);
        let allow_hooks = permission_hook("allow", "approved by policy");
        let deny_hooks = permission_hook("deny", "forbidden by policy");

        // Hook Allow must not short-circuit unsandboxed bash, so headless mode returns Ask.
        let headless_ctx = gate_ctx(dir.path(), SessionMode::Auto, &allow_hooks, None);
        let headless = evaluate_tool_permission(&headless_ctx, &req).await;
        assert_eq!(headless.decision, PermissionDecision::Ask);
        assert_eq!(
            headless.reason.as_deref(),
            Some("Unsandboxed bash execution requested: needs host docker socket")
        );

        // Interactive handler still receives the unsandboxed reason after a hook Allow.
        let recording = RecordingHandler {
            decision: PermissionDecision::Allow,
            last_reason: std::sync::Mutex::new(None),
            calls: AtomicUsize::new(0),
        };
        let interactive_ctx = gate_ctx(
            dir.path(),
            SessionMode::Auto,
            &allow_hooks,
            Some(&recording),
        );
        let prompted = evaluate_tool_permission(&interactive_ctx, &req).await;
        assert_eq!(prompted.decision, PermissionDecision::Allow);
        assert_eq!(recording.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            recording.last_reason.lock().expect("lock").as_deref(),
            Some("Unsandboxed bash execution requested: needs host docker socket")
        );

        // Hook Deny still blocks unsandboxed bash without calling the handler.
        let deny_ctx = gate_ctx(dir.path(), SessionMode::Auto, &deny_hooks, Some(&recording));
        let denied = evaluate_tool_permission(&deny_ctx, &req).await;
        assert_eq!(denied.decision, PermissionDecision::Deny);
        assert_eq!(denied.reason.as_deref(), Some("forbidden by policy"));
        assert_eq!(recording.calls.load(Ordering::SeqCst), 1);

        // YOLO mode still allows unsandboxed bash immediately.
        let yolo_ctx = gate_ctx(dir.path(), SessionMode::Yolo, &deny_hooks, Some(&recording));
        let yolo = evaluate_tool_permission(&yolo_ctx, &req).await;
        assert_eq!(yolo.decision, PermissionDecision::Allow);
        assert_eq!(recording.calls.load(Ordering::SeqCst), 1);

        // Empty or missing reason falls back to generic unsandboxed reason.
        let no_reason_args = json!({ "command": "docker ps", "sandbox": false, "reason": "   " });
        let no_reason_req = PermissionRequest::new("bash", &no_reason_args);
        let no_reason = evaluate_tool_permission(&headless_ctx, &no_reason_req).await;
        assert_eq!(no_reason.decision, PermissionDecision::Ask);
        assert_eq!(
            no_reason.reason.as_deref(),
            Some("Unsandboxed bash execution requested")
        );
    }

    #[tokio::test]
    async fn cancelled_permission_check_fails_closed_without_invoking_handler() {
        let dir = TempDir::new().expect("create temp dir");
        let args = json!({ "command": "cargo test" });
        let req = PermissionRequest::new("bash", &args).with_read_only(Some(true));
        let hooks = permission_hook("allow", "approved");
        let handler = CountingHandler {
            decision: PermissionDecision::Allow,
            handles_unspecified: true,
            calls: AtomicUsize::new(0),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();

        let mut ctx = gate_ctx(dir.path(), SessionMode::Auto, &hooks, Some(&handler));
        ctx.cancel = Some(&cancel);

        let outcome = evaluate_tool_permission(&ctx, &req).await;
        assert_eq!(outcome.decision, PermissionDecision::Ask);
        assert_eq!(outcome.reason, None);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);
    }

    fn gate_ctx<'a>(
        cwd: &'a std::path::Path,
        session_mode: SessionMode,
        hooks: &'a HookRunner,
        handler: Option<&'a dyn PermissionHandler>,
    ) -> PermissionGateContext<'a> {
        PermissionGateContext {
            cwd,
            trusted: None,
            session_id: Some("session-1"),
            session_mode,
            hooks,
            handler,
            model: None,
            provider: None,
            cancel: None,
        }
    }

    struct RecordingHandler {
        decision: PermissionDecision,
        last_reason: std::sync::Mutex<Option<String>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl PermissionHandler for RecordingHandler {
        async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_reason.lock().expect("lock") = request.reason.map(str::to_owned);
            self.decision
        }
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
        let response = json!({
            "hookSpecificOutput": {
                "permissionDecision": decision,
                "permissionDecisionReason": reason,
            }
        });
        HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["bash".into()],
            command: hook_response(&response.to_string()),
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }])
    }
}
