//! NDJSON-RPC 2.0 stdio server loop and `hook/invoke` dispatch for `ox-plugin-guard`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_jsonrpc::{
    ConcurrentAction, IncomingRequest, PeerHandle, REQUEST_CANCELLED, Response, RpcError,
    parse_optional_params, serve_ndjson_bidirectional,
};
use ox_protocol::plugin::{
    HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LOG, HookEvent, HookSpecificOutput,
    HostCompleteParams, HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult,
    HostLogLevel, HostLogParams, InitializeParams, PermissionDecision, PermissionHookStage,
    PluginCapabilities, PluginHookResult, PluginManifest, ReasoningEffort, SessionMode,
};
use ox_sys::sync::lock_unpoisoned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::circuit::{CircuitCheck, CircuitKey, CircuitTrip, RuleCircuitBreaker};
use crate::config::{
    AUTO_CLASSIFIER_RULE_NAME, CompiledGuardConfig, DEFAULT_AGENT_MAX_TURNS, GuardConfig,
    GuardErrorPolicy, GuardKind, GuardRule, RuleOrigin,
};
use crate::diagnostic::redact_diagnostic_text;
use crate::render::{DEFAULT_PERMISSION_SYSTEM_PROMPT, DEFAULT_SYSTEM_PROMPT, render_template};
use crate::verdict::{parse_permission_verdict, parse_verdict};

const PLUGIN_NAME: &str = "ox-plugin-guard";
const INVOKE_SUBAGENT_TOOL: &str = "invoke_subagent";
const HOST_COMPLETE_OUTER_TIMEOUT_GRACE_MS: u64 = 2_000;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize)]
struct HookInvokeMeta {
    event: HookEvent,
    cwd: Option<String>,
    session_id: Option<String>,
    tool_name: Option<String>,
    tool_input: Option<Value>,
    session_mode: Option<SessionMode>,
    permission_stage: Option<PermissionHookStage>,
    tool_read_only: Option<bool>,
    wait_kind: Option<String>,
}

/// Configuration and startup state for [`serve`].
#[derive(Debug, Default)]
pub struct GuardServerOptions {
    /// Layer 0 / 1 base configuration merged before inline `initialize` overrides.
    pub base_config: GuardConfig,
    /// Layer 2 non-weakening overlay configurations re-applied after `initialize`.
    pub overlay_configs: Vec<GuardConfig>,
    /// Startup overlay warnings surfaced in manifest diagnostics.
    pub overlay_warnings: Vec<String>,
    pub(crate) circuit_breaker: RuleCircuitBreaker,
}

impl GuardServerOptions {
    /// Creates server options from a base configuration with no overlays.
    #[must_use]
    pub fn new(base_config: GuardConfig) -> Self {
        Self {
            base_config,
            ..Self::default()
        }
    }

    /// Attaches Layer 2 non-weakening overlays and startup overlay warnings.
    #[must_use]
    pub fn with_overlays(
        mut self,
        overlay_configs: Vec<GuardConfig>,
        overlay_warnings: Vec<String>,
    ) -> Self {
        self.overlay_configs = overlay_configs;
        self.overlay_warnings = overlay_warnings;
        self
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_circuit_breaker(mut self, circuit_breaker: RuleCircuitBreaker) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
///
/// Inline `config` received on `initialize` merges onto `options.base_config` with override
/// semantics (Layer 1) and then re-applies `options.overlay_configs` with non-weakening
/// semantics (Layer 2).
pub async fn serve<R, W>(reader: R, writer: W, options: GuardServerOptions) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let GuardServerOptions {
        base_config: startup_base,
        overlay_configs,
        overlay_warnings,
        circuit_breaker,
    } = options;
    let mut active_config = Arc::new(compose_effective(&startup_base, &overlay_configs).compile()?);
    let mut circuit_breaker = Arc::new(Mutex::new(circuit_breaker));

    serve_ndjson_bidirectional(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        "guard",
        move |req, cancel, peer| {
            let IncomingRequest { id, method, params } = req;

            match method.as_str() {
                "initialize" => match handle_initialize(
                    params,
                    &startup_base,
                    &overlay_configs,
                    &overlay_warnings,
                    &mut active_config,
                    &mut circuit_breaker,
                ) {
                    Ok(manifest) => ConcurrentAction::Reply(Response::ok_serialize(id, &manifest)),
                    Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
                },

                "hook/invoke" => {
                    let config = Arc::clone(&active_config);
                    let cb = Arc::clone(&circuit_breaker);
                    let peer = peer.clone();
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match handle_hook_invoke(params, &config, &cb, &peer, &cancel).await {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, err),
                        }
                    }))
                }

                "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),

                other => {
                    ConcurrentAction::Reply(Response::err(id, RpcError::method_not_found(other)))
                }
            }
        },
    )
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn compose_effective(base: &GuardConfig, overlays: &[GuardConfig]) -> GuardConfig {
    let mut effective = base.clone();
    for overlay in overlays {
        effective.merge_overlay(overlay.clone());
    }
    effective
}

fn handle_initialize(
    params: Value,
    startup_base: &GuardConfig,
    overlay_configs: &[GuardConfig],
    overlay_warnings: &[String],
    active_config: &mut Arc<CompiledGuardConfig>,
    circuit_breaker: &mut Arc<Mutex<RuleCircuitBreaker>>,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<GuardConfig> = parse_optional_params("initialize", params)?;

    let mut candidate_base = startup_base.clone();
    candidate_base.merge_override(parsed.config);
    let compiled = compose_effective(&candidate_base, overlay_configs)
        .compile()
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    let fresh_breaker = lock_unpoisoned(circuit_breaker).fresh();
    *active_config = Arc::new(compiled);
    *circuit_breaker = Arc::new(Mutex::new(fresh_breaker));

    Ok(PluginManifest {
        capabilities: PluginCapabilities {
            cancellation: true,
            permission_classifier: active_config.has_permission_classifier(),
            ..PluginCapabilities::default()
        },
        hooks: active_config.subscriptions(),
        diagnostics: vec![active_config.policy_diagnostic(overlay_warnings)],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    })
}

async fn handle_hook_invoke(
    params: Value,
    config: &CompiledGuardConfig,
    circuit_breaker: &Mutex<RuleCircuitBreaker>,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<PluginHookResult, RpcError> {
    if cancel.is_cancelled() {
        return Err(RpcError::request_cancelled("hook invocation cancelled"));
    }

    let meta = HookInvokeMeta::deserialize(&params)
        .map_err(|err| RpcError::invalid_params(format!("invalid hook/invoke params: {err}")))?;

    if let Some(result) = evaluate_policy(&meta, config) {
        return Ok(result);
    }

    if meta.permission_stage == Some(PermissionHookStage::Policy) {
        return Ok(PluginHookResult::default());
    }

    let mut acc = HookResultAccumulator::default();
    let eval_ctx = RuleEvalContext {
        meta: &meta,
        params: &params,
        circuit_breaker,
        peer,
        cancel,
    };

    let matcher_target = match meta.event {
        HookEvent::PromptWait => meta.wait_kind.as_deref(),
        _ => meta.tool_name.as_deref(),
    };

    for (idx, compiled) in config.rules().iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(RpcError::request_cancelled("hook invocation cancelled"));
        }
        if !compiled.matches(
            meta.event,
            matcher_target,
            meta.session_mode,
            meta.tool_read_only,
        ) {
            continue;
        }

        if let Some(early) = evaluate_matched_rule(idx, &compiled.rule, &eval_ctx, &mut acc).await?
        {
            return Ok(early);
        }
    }

    Ok(acc.into_hook_result())
}

fn evaluate_policy(
    meta: &HookInvokeMeta,
    config: &CompiledGuardConfig,
) -> Option<PluginHookResult> {
    if meta.permission_stage == Some(PermissionHookStage::Classifier)
        || meta.event != HookEvent::PermissionRequest
    {
        return None;
    }
    config
        .file_edits()
        .and_then(|policy| {
            policy.evaluate(
                meta.tool_name.as_deref(),
                meta.session_mode,
                meta.cwd.as_deref(),
                meta.tool_input.as_ref(),
            )
        })
        .or_else(|| {
            config.commands().and_then(|policy| {
                policy.evaluate(
                    meta.tool_name.as_deref(),
                    meta.session_mode,
                    meta.tool_input.as_ref(),
                )
            })
        })
        .or_else(|| {
            config
                .mcp()
                .and_then(|policy| policy.evaluate(meta.tool_name.as_deref(), meta.session_mode))
        })
        .map(crate::config::PolicyDecision::into_hook_result)
}

#[derive(Default)]
struct HookResultAccumulator {
    system_messages: Vec<String>,
    additional_contexts: Vec<String>,
}

impl HookResultAccumulator {
    fn into_hook_result(self) -> PluginHookResult {
        PluginHookResult {
            block: false,
            reason: None,
            system_message: (!self.system_messages.is_empty())
                .then(|| self.system_messages.join("\n")),
            hook_specific_output: (!self.additional_contexts.is_empty()).then(|| {
                HookSpecificOutput {
                    additional_context: Some(self.additional_contexts.join("\n")),
                    ..HookSpecificOutput::default()
                }
            }),
        }
    }
}

struct RuleEvalContext<'a> {
    meta: &'a HookInvokeMeta,
    params: &'a Value,
    circuit_breaker: &'a Mutex<RuleCircuitBreaker>,
    peer: &'a PeerHandle,
    cancel: &'a CancellationToken,
}

async fn evaluate_matched_rule(
    idx: usize,
    rule: &GuardRule,
    ctx: &RuleEvalContext<'_>,
    acc: &mut HookResultAccumulator,
) -> std::result::Result<Option<PluginHookResult>, RpcError> {
    let label = rule.label(idx);
    let circuit_key = CircuitKey::new(idx, ctx.meta.session_id.as_deref());

    if let CircuitCheck::Open {
        remaining,
        failures,
        last_reason,
    } = lock_unpoisoned(ctx.circuit_breaker).check(&circuit_key, Instant::now())
    {
        let remaining_s = remaining.as_millis().div_ceil(1_000).max(1);
        let reason = format_circuit_open_reason(rule, &label, remaining_s, failures, &last_reason);
        emit_host_log(ctx.peer, HostLogLevel::Debug, &reason);
        return Ok(apply_error_policy(rule.on_error, reason));
    }

    match evaluate_rule(rule, ctx.params, ctx.peer, ctx.cancel).await {
        RuleOutcome::Evaluated(result) => {
            let result = *result;
            lock_unpoisoned(ctx.circuit_breaker).record_success(&circuit_key);
            let permission_decision = result
                .hook_specific_output
                .as_ref()
                .and_then(|specific| specific.permission_decision);
            if rule.origin == RuleOrigin::ProjectOverlay
                && ctx.meta.event == HookEvent::PermissionRequest
                && permission_decision == Some(PermissionDecision::Allow)
            {
                emit_host_log(
                    ctx.peer,
                    HostLogLevel::Warn,
                    &format!("ignoring `allow` decision from project overlay guard rule `{label}`"),
                );
                return Ok(None);
            }
            if result.block || permission_decision.is_some() {
                return Ok(Some(result));
            }
            if let Some(msg) = result.system_message {
                acc.system_messages.push(msg);
            }
            if let Some(ctx_str) = result
                .hook_specific_output
                .and_then(|specific| specific.additional_context)
            {
                acc.additional_contexts.push(ctx_str);
            }
            Ok(None)
        }

        RuleOutcome::Cancelled => {
            lock_unpoisoned(ctx.circuit_breaker).release_probe(&circuit_key);
            Err(RpcError::request_cancelled("hook invocation cancelled"))
        }

        RuleOutcome::Failed(err) => Ok(handle_rule_failure(
            rule,
            &label,
            &circuit_key,
            &err,
            ctx.circuit_breaker,
            ctx.peer,
        )),
    }
}

fn format_circuit_open_reason(
    rule: &GuardRule,
    label: &str,
    remaining_s: u128,
    failures: u32,
    last_reason: &str,
) -> String {
    let subject = format_rule_subject(rule, label);
    let suffix = format_error_policy_suffix(rule.on_error);
    format!(
        "{subject} paused for {remaining_s}s after {failures} consecutive failures (last: {last_reason}){suffix}"
    )
}

fn apply_error_policy(policy: GuardErrorPolicy, message: String) -> Option<PluginHookResult> {
    match policy {
        GuardErrorPolicy::Block => Some(PluginHookResult {
            block: true,
            reason: Some(message),
            system_message: None,
            hook_specific_output: None,
        }),
        GuardErrorPolicy::Ask => Some(PluginHookResult {
            block: false,
            reason: None,
            system_message: None,
            hook_specific_output: Some(HookSpecificOutput {
                permission_decision: Some(PermissionDecision::Ask),
                permission_decision_reason: Some(message),
                ..HookSpecificOutput::default()
            }),
        }),
        GuardErrorPolicy::Allow => None,
    }
}

enum RuleOutcome {
    Evaluated(Box<PluginHookResult>),
    Cancelled,
    Failed(anyhow::Error),
}

#[derive(Debug)]
struct RawGuardOutput {
    content: String,
    stop_reason: Option<String>,
}

struct HostCallRequest<'a> {
    rule: &'a GuardRule,
    prompt: String,
    system: String,
    session_id: Option<String>,
    timeout_ms: Option<u64>,
}

enum HostRpcError {
    Cancelled,
    Failed(anyhow::Error),
}

async fn evaluate_rule(
    rule: &GuardRule,
    hook_input: &Value,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> RuleOutcome {
    let prompt = render_template(&rule.prompt, hook_input);
    let default_system = if rule.event == HookEvent::PermissionRequest {
        DEFAULT_PERMISSION_SYSTEM_PROMPT
    } else {
        DEFAULT_SYSTEM_PROMPT
    };
    let system = rule.system.as_deref().map_or_else(
        || default_system.to_owned(),
        |template| render_template(template, hook_input),
    );

    let session_id = hook_input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let rule_timeout_ms = rule.timeout_ms.filter(|&ms| ms > 0);
    let outer_timeout_ms = match rule.kind {
        GuardKind::Prompt => {
            rule_timeout_ms.map(|ms| ms.saturating_add(HOST_COMPLETE_OUTER_TIMEOUT_GRACE_MS))
        }
        GuardKind::Agent => rule_timeout_ms,
    };

    let raw_result = {
        let request = HostCallRequest {
            rule,
            prompt,
            system,
            session_id,
            timeout_ms: rule_timeout_ms,
        };
        let call = execute_host_call(request, peer, cancel);
        match outer_timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), call).await {
                Ok(result) => result,
                Err(_) => Err(HostRpcError::Failed(anyhow!(
                    "timed out after {ms}ms waiting for host callback"
                ))),
            },
            None => call.await,
        }
    };

    let raw_output = match raw_result {
        Ok(output) => output,
        Err(HostRpcError::Cancelled) => return RuleOutcome::Cancelled,
        Err(HostRpcError::Failed(err)) => return RuleOutcome::Failed(err),
    };

    let parsed = if rule.event == HookEvent::PermissionRequest {
        parse_permission_verdict(&raw_output.content, raw_output.stop_reason.as_deref())
    } else {
        parse_verdict(&raw_output.content, raw_output.stop_reason.as_deref())
            .map(crate::verdict::GuardVerdict::into_hook_result)
    };
    match parsed {
        Ok(result) => RuleOutcome::Evaluated(Box::new(result)),
        Err(err) => RuleOutcome::Failed(err),
    }
}

async fn execute_host_call(
    request: HostCallRequest<'_>,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<RawGuardOutput, HostRpcError> {
    match request.rule.kind {
        GuardKind::Prompt => {
            let params = HostCompleteParams {
                prompt: request.prompt,
                system: Some(request.system),
                profile: request.rule.profile.clone(),
                model: request.rule.model.clone(),
                reasoning_effort: request.rule.reasoning_effort,
                max_tokens: request.rule.max_tokens,
                session_id: request.session_id,
                timeout_ms: request.timeout_ms,
            };
            let result =
                request_host::<_, HostCompleteResult>(peer, HOST_METHOD_COMPLETE, &params, cancel)
                    .await?;
            Ok(RawGuardOutput {
                content: result.content,
                stop_reason: result.stop_reason,
            })
        }

        GuardKind::Agent => {
            let arguments = build_subagent_arguments(request.rule, request.prompt, request.system)
                .map_err(HostRpcError::Failed)?;
            let params = HostInvokeToolParams {
                name: INVOKE_SUBAGENT_TOOL.to_owned(),
                arguments,
                session_id: request.session_id,
            };
            let result = request_host::<_, HostInvokeToolResult>(
                peer,
                HOST_METHOD_INVOKE_TOOL,
                &params,
                cancel,
            )
            .await?;
            if result.is_error {
                let detail = result.content.trim();
                return Err(HostRpcError::Failed(anyhow!(
                    "subagent tool returned error: {detail}"
                )));
            }
            Ok(RawGuardOutput {
                content: result.content,
                stop_reason: None,
            })
        }
    }
}

async fn request_host<P, T>(
    peer: &PeerHandle,
    method: &str,
    params: &P,
    cancel: &CancellationToken,
) -> std::result::Result<T, HostRpcError>
where
    P: Serialize + ?Sized,
    T: serde::de::DeserializeOwned,
{
    peer.call(method, params, Some(cancel))
        .await
        .map_err(|err| {
            if err.code == REQUEST_CANCELLED {
                HostRpcError::Cancelled
            } else {
                let code = err.code;
                let redacted = redact_diagnostic_text(&err.message);
                HostRpcError::Failed(anyhow!("`{method}` RPC error ({code}): {redacted}"))
            }
        })
}

#[derive(Serialize)]
struct SubagentArguments<'a> {
    prompt: String,
    system_prompt: String,
    max_turns: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_tools: Option<&'a [String]>,
}

fn build_subagent_arguments(rule: &GuardRule, prompt: String, system: String) -> Result<Value> {
    serde_json::to_value(SubagentArguments {
        prompt,
        system_prompt: system,
        max_turns: rule.max_turns.unwrap_or(DEFAULT_AGENT_MAX_TURNS),
        profile: rule.profile.as_deref(),
        model: rule.model.as_deref(),
        reasoning_effort: rule.reasoning_effort,
        allowed_tools: rule.allowed_tools.as_deref(),
    })
    .context("failed to serialize subagent arguments")
}

fn handle_rule_failure(
    rule: &GuardRule,
    label: &str,
    circuit_key: &CircuitKey,
    err: &anyhow::Error,
    circuit_breaker: &Mutex<RuleCircuitBreaker>,
    peer: &PeerHandle,
) -> Option<PluginHookResult> {
    let raw_detail = format!("{err:#}");
    let redacted_detail = redact_diagnostic_text(&raw_detail);
    let detail = if redacted_detail.is_empty() {
        "unknown error".to_owned()
    } else {
        redacted_detail
    };

    let trip = lock_unpoisoned(circuit_breaker).record_failure(
        circuit_key,
        detail.clone(),
        Instant::now(),
    );
    let log_message = match trip {
        CircuitTrip::Tripped { failures, cooldown } => {
            let cooldown_s = cooldown.as_secs();
            format!(
                "guard rule `{label}` failed ({failures} consecutive failures, pausing for {cooldown_s}s): {detail}"
            )
        }
        CircuitTrip::Counted { .. } => {
            format!("guard rule `{label}` failed: {detail}")
        }
    };
    emit_host_log(peer, HostLogLevel::Warn, &log_message);

    let fallback_reason = format_failure_reason(rule, label, &detail);
    apply_error_policy(rule.on_error, fallback_reason)
}

fn format_failure_reason(rule: &GuardRule, label: &str, redacted_detail: &str) -> String {
    let subject = format_rule_subject(rule, label);
    let suffix = format_error_policy_suffix(rule.on_error);
    format!("{subject} failed ({redacted_detail}){suffix}")
}

fn format_rule_subject(rule: &GuardRule, label: &str) -> String {
    if rule.name.as_deref() == Some(AUTO_CLASSIFIER_RULE_NAME) {
        "Auto-classifier".to_owned()
    } else {
        format!("guard rule `{label}`")
    }
}

const fn format_error_policy_suffix(policy: GuardErrorPolicy) -> &'static str {
    match policy {
        GuardErrorPolicy::Ask => ", manual confirmation required",
        GuardErrorPolicy::Block | GuardErrorPolicy::Allow => "",
    }
}

fn emit_host_log(peer: &PeerHandle, level: HostLogLevel, message: &str) {
    let params = HostLogParams {
        level,
        message: message.to_owned(),
        target: Some(PLUGIN_NAME.to_owned()),
    };
    _ = peer.send_notification_serialize(HOST_METHOD_LOG, &params);
}

#[cfg(test)]
mod tests;
