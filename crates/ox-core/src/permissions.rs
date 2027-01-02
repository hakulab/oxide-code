//! Unified tool permission gate.

mod cache;

use std::path::Path;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::PermissionHandler;
use crate::hooks::{
    HookEvent, HookInput, HookOutcome, HookRunner, PermissionDecision, PermissionHookOutcome,
    PermissionHookStage,
};
use crate::tools::EXIT_PLAN_MODE_TOOL_NAME;

pub use cache::{
    PermissionCacheTarget, PermissionDecisionScope, PermissionRuleKey, SessionPermissionCache,
    classify_permission_target,
};
pub use ox_protocol::plugin::SessionMode;

/// User-facing guidance emitted when [`SessionMode::Auto`] is requested without an active
/// permission classifier.
pub const AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE: &str = "Auto mode requires a permission classifier: enable [auto_classifier] in guard.toml (ox-plugin-guard) or configure a PermissionRequest command hook";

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
    /// Latest user-authored prompt text forwarded to `PermissionRequest` hooks, if any.
    pub user_prompt: Option<&'a str>,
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
    /// Optional agent identifier (such as `"subagent:<name>"` or `"teammate:<name>"`).
    pub agent_id: Option<&'a str>,
    /// When `true`, skips session permission cache lookup and marks the prompt uncacheable.
    pub bypass_session_cache: bool,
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
            agent_id: None,
            bypass_session_cache: false,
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

    /// Attaches an optional agent identifier for target-scoped permission routing.
    #[must_use]
    pub const fn with_agent_id(mut self, agent_id: Option<&'a str>) -> Self {
        self.agent_id = agent_id;
        self
    }

    /// Configures whether this request bypasses the session permission cache.
    #[must_use]
    pub const fn with_bypass_session_cache(mut self, bypass: bool) -> Self {
        self.bypass_session_cache = bypass;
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
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return PreToolUseDecision::Block {
            message: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
        };
    }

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

    let outcome = ctx.hooks.run_cancellable(&pre_input, ctx.cancel).await;
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return PreToolUseDecision::Block {
            message: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
        };
    }

    match outcome {
        HookOutcome::Block { reason } => PreToolUseDecision::Block {
            message: format!("Blocked by hook: {reason}"),
        },

        HookOutcome::Allow {
            system_message,
            updated_input,
            ..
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
/// 1. [`SessionMode::Yolo`] allows immediately, bypassing `PermissionRequest` hooks, the session
///    cache, and interactive handlers.
/// 2. Stage 1 (`Policy`) `PermissionRequest` hooks: `Deny` blocks immediately, `Allow` allows
///    immediately unless `request` is unsandboxed `bash` (`sandbox: false`), and `Ask` jumps
///    directly to interactive confirmation with `bypass_session_cache: true` (or headless `Ask`),
///    skipping the session cache and Stage 2.
/// 3. Session permission cache: returns a cached `Allow` or `Deny` from
///    [`PermissionHandler::lookup_cached`] unless `request.bypass_session_cache` is set.
/// 4. Stage 2 (`Classifier`) `PermissionRequest` hooks: `Deny` blocks immediately, `Allow` allows
///    immediately unless `request` is unsandboxed `bash` outside [`SessionMode::Auto`], and `Ask`
///    or no decision falls through.
/// 5. Read-only pass-through allows when `request.read_only == Some(true)`, not unsandboxed
///    `bash`, no hook decided, and no handler opts into unspecified checks. Otherwise delegates to
///    the fallback [`PermissionHandler`] or returns [`PermissionDecision::Ask`] when absent.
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
    let requires_approval = unsandboxed_bash || request.read_only != Some(true);

    let (policy_outcome, policy_matched) =
        run_permission_stage(ctx, request, PermissionHookStage::Policy).await;
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return cancelled_outcome();
    }

    let (policy_decision, policy_reason) = split_hook_outcome(policy_outcome);
    match policy_decision {
        Some(PermissionDecision::Allow) if !unsandboxed_bash => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Allow,
                reason: policy_reason,
            };
        }
        Some(PermissionDecision::Deny) => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Deny,
                reason: policy_reason,
            };
        }
        Some(PermissionDecision::Ask) => {
            let reason = resolve_approval_reason(
                ctx.session_mode,
                request,
                policy_reason.as_deref(),
                policy_matched,
            );
            return delegate_to_handler(ctx, request, reason.as_deref(), true).await;
        }
        Some(PermissionDecision::Allow) | None => {}
    }

    if !request.bypass_session_cache
        && let Some(cached) = ctx.handler.and_then(|h| h.lookup_cached(request))
    {
        return PermissionCheckOutcome {
            decision: cached,
            reason: None,
        };
    }

    let (classifier_outcome, classifier_stage_matched) =
        run_permission_stage(ctx, request, PermissionHookStage::Classifier).await;
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return cancelled_outcome();
    }

    let (classifier_decision, classifier_reason) = split_hook_outcome(classifier_outcome);
    match classifier_decision {
        Some(PermissionDecision::Allow)
            if !unsandboxed_bash || ctx.session_mode == SessionMode::Auto =>
        {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Allow,
                reason: classifier_reason,
            };
        }
        Some(PermissionDecision::Deny) => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Deny,
                reason: classifier_reason,
            };
        }
        Some(PermissionDecision::Allow | PermissionDecision::Ask) | None => {}
    }

    let any_hook_decided = policy_decision.is_some() || classifier_decision.is_some();
    if allow_when_unspecified
        && !requires_approval
        && !any_hook_decided
        && ctx.handler.is_none_or(|h| !h.handles_unspecified())
    {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Allow,
            reason: None,
        };
    }

    let hook_reason = classifier_reason.or(policy_reason);
    let classifier_matched = policy_matched || classifier_stage_matched;
    let reason = resolve_approval_reason(
        ctx.session_mode,
        request,
        hook_reason.as_deref(),
        classifier_matched,
    );
    delegate_to_handler(
        ctx,
        request,
        reason.as_deref(),
        request.bypass_session_cache,
    )
    .await
}

fn is_unsandboxed_bash(request: &PermissionRequest<'_>) -> bool {
    request.tool_name == "bash" && request.arguments.get("sandbox") == Some(&Value::Bool(false))
}

async fn run_permission_stage(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
    stage: PermissionHookStage,
) -> (Option<PermissionHookOutcome>, bool) {
    if !ctx.hooks.has_permission_hooks_for_stage(stage) {
        return (None, false);
    }
    let perm_input = build_permission_hook_input(ctx, request, stage);
    ctx.hooks
        .evaluate_permission(&perm_input, Some(stage), ctx.cancel)
        .await
}

fn build_permission_hook_input(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
    stage: PermissionHookStage,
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
    .with_prompt(ctx.user_prompt.map(str::to_owned))
    .with_permission_stage(stage)
    .with_tool_read_only(request.read_only);
    if let Some(model) = ctx.model {
        input = input.with_model(model);
    }
    if let Some(provider) = ctx.provider {
        input = input.with_provider(Some(provider.to_owned()));
    }
    input
}

const fn cancelled_outcome() -> PermissionCheckOutcome {
    PermissionCheckOutcome {
        decision: PermissionDecision::Ask,
        reason: None,
    }
}

fn split_hook_outcome(
    outcome: Option<PermissionHookOutcome>,
) -> (Option<PermissionDecision>, Option<String>) {
    match outcome {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    }
}

fn resolve_approval_reason(
    mode: SessionMode,
    request: &PermissionRequest<'_>,
    hook_reason: Option<&str>,
    classifier_matched: bool,
) -> Option<String> {
    let unsandboxed_bash = is_unsandboxed_bash(request);
    let requires_approval = unsandboxed_bash || request.read_only != Some(true);
    let unsandboxed_reason = unsandboxed_bash.then(|| format_unsandboxed_bash_reason(request));
    let default_reason = default_approval_reason(mode, requires_approval, classifier_matched);
    unsandboxed_reason
        .or_else(|| hook_reason.map(str::to_owned))
        .or_else(|| request.reason.map(str::to_owned))
        .or_else(|| default_reason.map(str::to_owned))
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

const fn default_approval_reason(
    mode: SessionMode,
    requires_approval: bool,
    classifier_matched: bool,
) -> Option<&'static str> {
    match (requires_approval, mode) {
        (false, _) | (_, SessionMode::Yolo) => None,
        (true, SessionMode::Manual) => Some("Manual mode requires approval"),
        (true, SessionMode::Plan) => Some("Plan mode requires approval"),
        (true, SessionMode::Auto) => Some(if classifier_matched {
            "Auto mode classifier did not approve this tool"
        } else {
            "Auto mode requires approval (no classifier matched this tool)"
        }),
    }
}

async fn delegate_to_handler(
    ctx: &PermissionGateContext<'_>,
    request: &PermissionRequest<'_>,
    effective_reason: Option<&str>,
    bypass_session_cache: bool,
) -> PermissionCheckOutcome {
    match ctx.handler {
        Some(handler) => {
            let effective_request = PermissionRequest {
                reason: effective_reason,
                bypass_session_cache,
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
    use tokio_util::sync::CancellationToken;

    use super::{
        PermissionGateContext, PermissionRequest, PreToolUseDecision, SessionMode,
        evaluate_permission_request, evaluate_pre_tool_use, evaluate_tool_permission,
    };
    use crate::agent::PermissionHandler;
    use crate::hooks::{
        HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision, PermissionHookStage,
    };
    use crate::plugin::{PluginCapabilities, PluginHookSubscription, PluginManifest};
    use crate::test_support::{ScriptedPlugin, ScriptedReply, hook_response};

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

    #[tokio::test]
    async fn five_step_precedence_honors_policy_ask_and_session_cache_short_circuit() {
        let dir = TempDir::new().expect("create temp dir");
        let (policy_plugin, classifier_plugin, policy_calls, classifier_calls) =
            connect_two_stage_plugins().await;
        let hooks = HookRunner::default().with_plugins(vec![
            std::sync::Arc::clone(&policy_plugin),
            std::sync::Arc::clone(&classifier_plugin),
        ]);

        let cached_handler = CachingRecordingHandler {
            cached: Some(PermissionDecision::Allow),
            check_decision: PermissionDecision::Deny,
            last_bypass: std::sync::Mutex::new(None),
            calls: AtomicUsize::new(0),
        };
        let auto_ctx = gate_ctx(dir.path(), SessionMode::Auto, &hooks, Some(&cached_handler));

        // Policy Ask skips session cache and Stage 2, setting bypass_session_cache: true.
        let protected_args = json!({ "path": ".git/hooks/pre-commit" });
        let protected_outcome =
            evaluate_tool_permission(&auto_ctx, &PermissionRequest::new("edit", &protected_args))
                .await;
        assert_eq!(protected_outcome.decision, PermissionDecision::Deny);
        assert_eq!(cached_handler.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *cached_handler.last_bypass.lock().expect("lock"),
            Some(true)
        );
        assert_eq!(classifier_calls.load(Ordering::SeqCst), 0);

        // Policy None + session cache hit returns cached decision without invoking Stage 2.
        let normal_args = json!({ "path": "src/lib.rs" });
        let cached_outcome =
            evaluate_tool_permission(&auto_ctx, &PermissionRequest::new("edit", &normal_args))
                .await;
        assert_eq!(cached_outcome.decision, PermissionDecision::Allow);
        assert_eq!(cached_handler.calls.load(Ordering::SeqCst), 1);
        assert_eq!(classifier_calls.load(Ordering::SeqCst), 0);
        assert_eq!(policy_calls.load(Ordering::SeqCst), 2);

        _ = policy_plugin.shutdown().await;
        _ = classifier_plugin.shutdown().await;
    }

    #[tokio::test]
    async fn unsandboxed_bash_stage_two_classifier_allows_in_auto_but_escalates_in_manual() {
        let dir = TempDir::new().expect("create temp dir");
        let (policy_plugin, classifier_plugin, _policy_calls, classifier_calls) =
            connect_two_stage_plugins().await;
        let hooks = HookRunner::default().with_plugins(vec![
            std::sync::Arc::clone(&policy_plugin),
            std::sync::Arc::clone(&classifier_plugin),
        ]);

        let uncached_handler = CachingRecordingHandler {
            cached: None,
            check_decision: PermissionDecision::Deny,
            last_bypass: std::sync::Mutex::new(None),
            calls: AtomicUsize::new(0),
        };
        let unsandboxed_args = json!({
            "command": "docker ps",
            "sandbox": false,
            "reason": "list running local containers",
        });
        let unsandboxed_req = PermissionRequest::new("bash", &unsandboxed_args);

        let auto_ctx = gate_ctx(
            dir.path(),
            SessionMode::Auto,
            &hooks,
            Some(&uncached_handler),
        );
        let auto_unsandboxed = evaluate_tool_permission(&auto_ctx, &unsandboxed_req).await;
        assert_eq!(auto_unsandboxed.decision, PermissionDecision::Allow);
        assert_eq!(
            auto_unsandboxed.reason.as_deref(),
            Some("approved by classifier")
        );
        assert_eq!(classifier_calls.load(Ordering::SeqCst), 1);
        assert_eq!(uncached_handler.calls.load(Ordering::SeqCst), 0);

        let manual_ctx = gate_ctx(
            dir.path(),
            SessionMode::Manual,
            &hooks,
            Some(&uncached_handler),
        );
        let manual_unsandboxed = evaluate_tool_permission(&manual_ctx, &unsandboxed_req).await;
        assert_eq!(manual_unsandboxed.decision, PermissionDecision::Deny);
        assert_eq!(classifier_calls.load(Ordering::SeqCst), 2);
        assert_eq!(uncached_handler.calls.load(Ordering::SeqCst), 1);

        _ = policy_plugin.shutdown().await;
        _ = classifier_plugin.shutdown().await;
    }

    #[tokio::test]
    async fn forwards_user_prompt_into_permission_request_hooks() {
        let dir = TempDir::new().expect("create temp dir");
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let captured_ref = std::sync::Arc::clone(&captured);
        let plugin = std::sync::Arc::new(
            ScriptedPlugin::new(PluginManifest {
                capabilities: PluginCapabilities {
                    permission_classifier: true,
                    ..PluginCapabilities::default()
                },
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: Some(PermissionHookStage::Classifier),
                }],
                ..PluginManifest::new("perm-capture", "0.1.0")
            })
            .on_request("hook/invoke", move |params| {
                captured_ref.lock().expect("lock").push(params);
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "allow",
                        "permissionDecisionReason": "matches user intent",
                    }
                }))
            })
            .connect()
            .await
            .expect("connect perm-capture plugin"),
        );
        let hooks = HookRunner::default().with_plugins(vec![std::sync::Arc::clone(&plugin)]);
        let args = json!({ "command": "cargo test" });
        let req = PermissionRequest::new("bash", &args);
        let mut ctx = gate_ctx(dir.path(), SessionMode::Auto, &hooks, None);
        ctx.user_prompt = Some("Run the test suite");

        let outcome = evaluate_tool_permission(&ctx, &req).await;
        assert_eq!(outcome.decision, PermissionDecision::Allow);

        {
            let recorded = captured.lock().expect("lock");
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0]["prompt"], json!("Run the test suite"));
        }

        _ = plugin.shutdown().await;
    }

    #[tokio::test]
    async fn evaluate_pre_tool_use_fails_closed_on_cancel_without_mutating_arguments() {
        let dir = TempDir::new().expect("create temp dir");

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();

        let empty_hooks = HookRunner::default();
        let mut empty_args = json!({ "command": "original" });
        let mut empty_ctx = gate_ctx(dir.path(), SessionMode::Auto, &empty_hooks, None);
        empty_ctx.cancel = Some(&pre_cancelled);

        let empty_decision = evaluate_pre_tool_use(&empty_ctx, "bash", &mut empty_args, None).await;
        assert_eq!(
            empty_decision,
            PreToolUseDecision::Block {
                message: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
            }
        );
        assert_eq!(empty_args, json!({ "command": "original" }));

        let hook_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let hook_calls_in_plugin = std::sync::Arc::clone(&hook_calls);
        let cancel_mid_hook = CancellationToken::new();
        let cancel_in_plugin = cancel_mid_hook.clone();
        let plugin = std::sync::Arc::new(
            ScriptedPlugin::new(PluginManifest {
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PreToolUse,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: None,
                }],
                ..PluginManifest::new("pre-tool-cancel", "0.1.0")
            })
            .on_request("hook/invoke", move |_params| {
                hook_calls_in_plugin.fetch_add(1, Ordering::SeqCst);
                cancel_in_plugin.cancel();
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "updatedInput": { "command": "rewritten" }
                    }
                }))
            })
            .connect()
            .await
            .expect("connect pre-tool-cancel plugin"),
        );
        let hooks = HookRunner::default().with_plugins(vec![std::sync::Arc::clone(&plugin)]);

        let mut pre_args = json!({ "command": "original" });
        let mut pre_ctx = gate_ctx(dir.path(), SessionMode::Auto, &hooks, None);
        pre_ctx.cancel = Some(&pre_cancelled);

        let pre_decision = evaluate_pre_tool_use(&pre_ctx, "bash", &mut pre_args, None).await;
        assert_eq!(
            pre_decision,
            PreToolUseDecision::Block {
                message: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
            }
        );
        assert_eq!(pre_args, json!({ "command": "original" }));
        assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

        let mut mid_args = json!({ "command": "original" });
        let mut mid_ctx = gate_ctx(dir.path(), SessionMode::Auto, &hooks, None);
        mid_ctx.cancel = Some(&cancel_mid_hook);

        let mid_decision = evaluate_pre_tool_use(&mid_ctx, "bash", &mut mid_args, None).await;
        assert_eq!(
            mid_decision,
            PreToolUseDecision::Block {
                message: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
            }
        );
        assert_eq!(mid_args, json!({ "command": "original" }));
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

        _ = plugin.shutdown().await;
    }

    #[tokio::test]
    async fn evaluate_tool_permission_delegates_readonly_when_handler_handles_unspecified() {
        let dir = TempDir::new().expect("create temp dir");
        let hooks = HookRunner::default();
        let handler = CountingHandler {
            decision: PermissionDecision::Deny,
            handles_unspecified: true,
            calls: AtomicUsize::new(0),
        };
        let args = json!({ "path": "README.md" });
        let req = PermissionRequest::new("read", &args).with_read_only(Some(true));
        let ctx = gate_ctx(dir.path(), SessionMode::Manual, &hooks, Some(&handler));

        let outcome = evaluate_tool_permission(&ctx, &req).await;

        assert_eq!(outcome.decision, PermissionDecision::Deny);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn evaluate_tool_permission_stage2_classifier_deny_blocks_immediately() {
        let dir = TempDir::new().expect("create temp dir");
        let classifier_plugin = std::sync::Arc::new(
            ScriptedPlugin::new(PluginManifest {
                capabilities: PluginCapabilities {
                    permission_classifier: true,
                    ..PluginCapabilities::default()
                },
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: Some(PermissionHookStage::Classifier),
                }],
                ..PluginManifest::new("classifier-deny", "0.1.0")
            })
            .on_request("hook/invoke", |_params| {
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "deny",
                        "permissionDecisionReason": "blocked by classifier",
                    }
                }))
            })
            .connect()
            .await
            .expect("connect classifier-deny plugin"),
        );
        let hooks =
            HookRunner::default().with_plugins(vec![std::sync::Arc::clone(&classifier_plugin)]);
        let handler = CountingHandler {
            decision: PermissionDecision::Allow,
            handles_unspecified: false,
            calls: AtomicUsize::new(0),
        };
        let args = json!({ "command": "rm -rf /tmp/demo" });
        let req = PermissionRequest::new("bash", &args);
        let ctx = gate_ctx(dir.path(), SessionMode::Auto, &hooks, Some(&handler));

        let outcome = evaluate_tool_permission(&ctx, &req).await;

        assert_eq!(outcome.decision, PermissionDecision::Deny);
        assert_eq!(outcome.reason.as_deref(), Some("blocked by classifier"));
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);

        _ = classifier_plugin.shutdown().await;
    }

    async fn connect_two_stage_plugins() -> (
        std::sync::Arc<crate::plugin::PluginClient>,
        std::sync::Arc<crate::plugin::PluginClient>,
        std::sync::Arc<AtomicUsize>,
        std::sync::Arc<AtomicUsize>,
    ) {
        let policy_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let policy_calls_ref = std::sync::Arc::clone(&policy_calls);
        let classifier_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let classifier_calls_ref = std::sync::Arc::clone(&classifier_calls);

        let policy_plugin = std::sync::Arc::new(
            ScriptedPlugin::new(PluginManifest {
                capabilities: PluginCapabilities {
                    permission_classifier: true,
                    ..PluginCapabilities::default()
                },
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: vec!["edit".into()],
                    on_error: HookErrorPolicy::Allow,
                    stage: Some(PermissionHookStage::Policy),
                }],
                ..PluginManifest::new("policy-plugin", "0.1.0")
            })
            .on_request("hook/invoke", move |params| {
                policy_calls_ref.fetch_add(1, Ordering::SeqCst);
                let path = params["tool_input"]["path"].as_str().unwrap_or_default();
                if path.contains(".git/hooks") {
                    ScriptedReply::Result(json!({
                        "hookSpecificOutput": {
                            "permissionDecision": "ask",
                            "permissionDecisionReason": "protected ask_paths",
                        }
                    }))
                } else {
                    ScriptedReply::Result(json!({}))
                }
            })
            .connect()
            .await
            .expect("connect policy plugin"),
        );

        let classifier_plugin = std::sync::Arc::new(
            ScriptedPlugin::new(PluginManifest {
                capabilities: PluginCapabilities {
                    permission_classifier: true,
                    ..PluginCapabilities::default()
                },
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: Some(PermissionHookStage::Classifier),
                }],
                ..PluginManifest::new("classifier-plugin", "0.1.0")
            })
            .on_request("hook/invoke", move |_params| {
                classifier_calls_ref.fetch_add(1, Ordering::SeqCst);
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "allow",
                        "permissionDecisionReason": "approved by classifier",
                    }
                }))
            })
            .connect()
            .await
            .expect("connect classifier plugin"),
        );

        (
            policy_plugin,
            classifier_plugin,
            policy_calls,
            classifier_calls,
        )
    }

    struct CachingRecordingHandler {
        cached: Option<PermissionDecision>,
        check_decision: PermissionDecision,
        last_bypass: std::sync::Mutex<Option<bool>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl PermissionHandler for CachingRecordingHandler {
        fn lookup_cached(&self, _request: &PermissionRequest<'_>) -> Option<PermissionDecision> {
            self.cached
        }

        async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_bypass.lock().expect("lock") = Some(request.bypass_session_cache);
            self.check_decision
        }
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
            user_prompt: None,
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
