//! NDJSON-RPC 2.0 stdio server loop and `hook/invoke` dispatch for `ox-plugin-guard`.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_jsonrpc::{
    DispatchAction, LineReader, Notification, REQUEST_CANCELLED, Response, RpcError,
    call_peer_cancellable, parse_optional_params, serve_ndjson, write_message,
};
use ox_protocol::plugin::{
    HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LOG, HookEvent, HookSpecificOutput,
    HostCompleteParams, HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult,
    HostLogLevel, HostLogParams, InitializeParams, PermissionDecision, PluginCapabilities,
    PluginHookResult, PluginManifest, SessionMode,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;

use crate::circuit::{CircuitCheck, CircuitKey, CircuitTrip, RuleCircuitBreaker};
use crate::config::{
    AUTO_CLASSIFIER_RULE_NAME, CompiledGuardConfig, DEFAULT_AGENT_MAX_TURNS, GuardConfig,
    GuardErrorPolicy, GuardKind, GuardRule,
};
use crate::diagnostic::redact_diagnostic_text;
use crate::render::{DEFAULT_PERMISSION_SYSTEM_PROMPT, DEFAULT_SYSTEM_PROMPT, render_template};
use crate::verdict::{parse_permission_verdict, parse_verdict};

const PLUGIN_NAME: &str = "ox-plugin-guard";
const INVOKE_SUBAGENT_TOOL: &str = "invoke_subagent";
const HOST_COMPLETE_OUTER_TIMEOUT_GRACE_MS: u64 = 2_000;

#[derive(Debug, Deserialize)]
struct HookInvokeMeta {
    event: HookEvent,
    cwd: Option<String>,
    session_id: Option<String>,
    tool_name: Option<String>,
    tool_input: Option<Value>,
    session_mode: Option<SessionMode>,
    tool_read_only: Option<bool>,
    wait_kind: Option<String>,
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W, initial_config: GuardConfig) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_overlays(reader, writer, initial_config, Vec::new()).await
}

/// Serves NDJSON-RPC 2.0 plugin requests with a Layer 0/1 `base_config` and separate Layer 2
/// non-weakening `overlay_configs`.
///
/// Inline `config` received on `initialize` merges onto `base_config` with override semantics
/// (Layer 1) and then re-applies `overlay_configs` with non-weakening semantics (Layer 2).
pub async fn serve_with_overlays<R, W>(
    reader: R,
    writer: W,
    base_config: GuardConfig,
    overlay_configs: Vec<GuardConfig>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_circuit_breaker(
        reader,
        writer,
        base_config,
        overlay_configs,
        RuleCircuitBreaker::default(),
    )
    .await
}

pub(crate) async fn serve_with_circuit_breaker<R, W>(
    reader: R,
    writer: W,
    mut base_config: GuardConfig,
    overlay_configs: Vec<GuardConfig>,
    mut circuit_breaker: RuleCircuitBreaker,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut active_config = compose_effective(&base_config, &overlay_configs).compile()?;
    let mut next_callback_id: u64 = 1;

    serve_ndjson(reader, writer, async move |lines, writer, req| {
        let id = req.id.expect("serve_ndjson filters notifications");
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            "initialize" => match handle_initialize(
                params,
                &mut base_config,
                &overlay_configs,
                &mut active_config,
                &mut circuit_breaker,
            ) {
                Ok(manifest) => DispatchAction::Reply(Response::ok_serialize(id, &manifest)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "hook/invoke" => match handle_hook_invoke(
                &id,
                params,
                &active_config,
                &mut circuit_breaker,
                lines,
                writer,
                &mut next_callback_id,
            )
            .await
            {
                Ok(result) => DispatchAction::Reply(Response::ok_serialize(id, &result)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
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
    base_config: &mut GuardConfig,
    overlay_configs: &[GuardConfig],
    active_config: &mut CompiledGuardConfig,
    circuit_breaker: &mut RuleCircuitBreaker,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<GuardConfig> = parse_optional_params("initialize", params)?;

    if !parsed.config.rules.is_empty()
        || parsed.config.file_edits.is_some()
        || parsed.config.auto_classifier.is_some()
    {
        let mut candidate_base = base_config.clone();
        candidate_base.merge_override(parsed.config);
        let compiled = compose_effective(&candidate_base, overlay_configs)
            .compile()
            .map_err(|err| RpcError::invalid_params(err.to_string()))?;
        *base_config = candidate_base;
        *active_config = compiled;
        circuit_breaker.reset();
    }

    Ok(PluginManifest {
        capabilities: PluginCapabilities {
            permission_classifier: active_config.has_permission_classifier(),
            ..PluginCapabilities::default()
        },
        hooks: active_config.subscriptions(),
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    })
}

async fn handle_hook_invoke<R, W>(
    hook_request_id: &Value,
    params: Value,
    config: &CompiledGuardConfig,
    circuit_breaker: &mut RuleCircuitBreaker,
    lines: &mut LineReader<R>,
    writer: &mut W,
    next_callback_id: &mut u64,
) -> std::result::Result<PluginHookResult, RpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let meta = HookInvokeMeta::deserialize(&params)
        .map_err(|err| RpcError::invalid_params(format!("invalid hook/invoke params: {err}")))?;

    if meta.event == HookEvent::PermissionRequest
        && let Some(file_edits) = config.file_edits()
        && let Some(decision) = file_edits.evaluate(
            meta.tool_name.as_deref(),
            meta.session_mode,
            meta.cwd.as_deref(),
            meta.tool_input.as_ref(),
        )
    {
        return Ok(decision.into_hook_result());
    }

    let mut system_messages = Vec::new();
    let mut additional_contexts = Vec::new();

    let matcher_target = match meta.event {
        HookEvent::PromptWait => meta.wait_kind.as_deref(),
        _ => meta.tool_name.as_deref(),
    };

    for (idx, compiled) in config.rules().iter().enumerate() {
        if !compiled.matches(
            meta.event,
            matcher_target,
            meta.session_mode,
            meta.tool_read_only,
        ) {
            continue;
        }

        let rule = &compiled.rule;
        let label = rule.label(idx);
        let circuit_key = CircuitKey::new(idx, meta.session_id.as_deref());

        if let CircuitCheck::Open {
            remaining,
            failures,
            last_reason,
        } = circuit_breaker.check(&circuit_key, Instant::now())
        {
            let remaining_s = remaining.as_millis().div_ceil(1_000).max(1);
            let reason =
                format_circuit_open_reason(rule, &label, remaining_s, failures, &last_reason);
            emit_host_log(writer, HostLogLevel::Debug, &reason).await;
            if let Some(result) = apply_error_policy(rule.on_error, reason) {
                return Ok(result);
            }
            continue;
        }

        match evaluate_rule(
            hook_request_id,
            rule,
            &params,
            lines,
            writer,
            next_callback_id,
        )
        .await
        {
            RuleOutcome::Evaluated(result) => {
                circuit_breaker.record_success(&circuit_key);
                let has_permission_decision = result
                    .hook_specific_output
                    .as_ref()
                    .and_then(|specific| specific.permission_decision)
                    .is_some();
                if result.block || has_permission_decision {
                    return Ok(result);
                }
                if let Some(msg) = result.system_message {
                    system_messages.push(msg);
                }
                if let Some(ctx) = result
                    .hook_specific_output
                    .and_then(|specific| specific.additional_context)
                {
                    additional_contexts.push(ctx);
                }
            }

            RuleOutcome::Cancelled => {
                return Err(RpcError::request_cancelled("hook invocation cancelled"));
            }

            RuleOutcome::Failed(err) => {
                if let Some(result) =
                    handle_rule_failure(rule, &label, &circuit_key, &err, circuit_breaker, writer)
                        .await
                {
                    return Ok(result);
                }
            }
        }
    }

    Ok(PluginHookResult {
        block: false,
        reason: None,
        system_message: (!system_messages.is_empty()).then(|| system_messages.join("\n")),
        hook_specific_output: (!additional_contexts.is_empty()).then(|| HookSpecificOutput {
            additional_context: Some(additional_contexts.join("\n")),
            ..HookSpecificOutput::default()
        }),
    })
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
    Evaluated(PluginHookResult),
    Cancelled,
    Failed(anyhow::Error),
}

#[derive(Debug)]
struct RawGuardOutput {
    content: String,
    stop_reason: Option<String>,
}

struct HostCallRequest<'a> {
    hook_request_id: &'a Value,
    callback_wire_id: &'a str,
    rule: &'a GuardRule,
    prompt: String,
    system: String,
    session_id: Option<String>,
    timeout_ms: Option<u64>,
}

enum HostCallOutcome {
    Ok(RawGuardOutput),
    Cancelled,
    TimedOut(u64),
    Failed(anyhow::Error),
}

enum HostRpcError {
    Cancelled,
    Failed(anyhow::Error),
}

async fn evaluate_rule<R, W>(
    hook_request_id: &Value,
    rule: &GuardRule,
    hook_input: &Value,
    lines: &mut LineReader<R>,
    writer: &mut W,
    next_callback_id: &mut u64,
) -> RuleOutcome
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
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

    let callback_id = *next_callback_id;
    *next_callback_id = next_callback_id.saturating_add(1);
    let callback_wire_id = format!("guard-{callback_id}");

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
            hook_request_id,
            callback_wire_id: &callback_wire_id,
            rule,
            prompt,
            system,
            session_id,
            timeout_ms: rule_timeout_ms,
        };
        let call = execute_host_call(request, lines, writer);
        match outer_timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), call).await {
                Ok(result) => result,
                Err(_) => HostCallOutcome::TimedOut(ms),
            },
            None => call.await,
        }
    };

    let raw_output = match raw_result {
        HostCallOutcome::Ok(output) => output,
        HostCallOutcome::Cancelled => return RuleOutcome::Cancelled,
        HostCallOutcome::Failed(err) => return RuleOutcome::Failed(err),
        HostCallOutcome::TimedOut(ms) => {
            send_cancel_callback(writer, &callback_wire_id).await;
            return RuleOutcome::Failed(anyhow!(
                "timed out after {ms}ms waiting for host callback"
            ));
        }
    };

    let parsed = if rule.event == HookEvent::PermissionRequest {
        parse_permission_verdict(&raw_output.content, raw_output.stop_reason.as_deref())
    } else {
        parse_verdict(&raw_output.content, raw_output.stop_reason.as_deref())
            .map(crate::verdict::GuardVerdict::into_hook_result)
    };
    match parsed {
        Ok(result) => RuleOutcome::Evaluated(result),
        Err(err) => RuleOutcome::Failed(err),
    }
}

async fn execute_host_call<R, W>(
    request: HostCallRequest<'_>,
    lines: &mut LineReader<R>,
    writer: &mut W,
) -> HostCallOutcome
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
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
            match request_host::<_, _, _, HostCompleteResult>(
                lines,
                writer,
                request.callback_wire_id,
                HOST_METHOD_COMPLETE,
                &params,
                request.hook_request_id,
            )
            .await
            {
                Ok(result) => HostCallOutcome::Ok(RawGuardOutput {
                    content: result.content,
                    stop_reason: result.stop_reason,
                }),
                Err(HostRpcError::Cancelled) => HostCallOutcome::Cancelled,
                Err(HostRpcError::Failed(err)) => HostCallOutcome::Failed(err),
            }
        }

        GuardKind::Agent => {
            let arguments =
                match build_subagent_arguments(request.rule, request.prompt, request.system) {
                    Ok(args) => args,
                    Err(err) => return HostCallOutcome::Failed(err),
                };
            let params = HostInvokeToolParams {
                name: INVOKE_SUBAGENT_TOOL.to_owned(),
                arguments,
                session_id: request.session_id,
            };
            match request_host::<_, _, _, HostInvokeToolResult>(
                lines,
                writer,
                request.callback_wire_id,
                HOST_METHOD_INVOKE_TOOL,
                &params,
                request.hook_request_id,
            )
            .await
            {
                Ok(result) => {
                    if result.is_error {
                        let detail = result.content.trim();
                        return HostCallOutcome::Failed(anyhow!(
                            "subagent tool returned error: {detail}"
                        ));
                    }
                    HostCallOutcome::Ok(RawGuardOutput {
                        content: result.content,
                        stop_reason: None,
                    })
                }
                Err(HostRpcError::Cancelled) => HostCallOutcome::Cancelled,
                Err(HostRpcError::Failed(err)) => HostCallOutcome::Failed(err),
            }
        }
    }
}

fn build_subagent_arguments(rule: &GuardRule, prompt: String, system: String) -> Result<Value> {
    let mut args = Map::new();
    args.insert("prompt".to_owned(), Value::String(prompt));
    args.insert("system_prompt".to_owned(), Value::String(system));
    args.insert(
        "max_turns".to_owned(),
        Value::from(rule.max_turns.unwrap_or(DEFAULT_AGENT_MAX_TURNS)),
    );

    if let Some(profile) = &rule.profile {
        args.insert("profile".to_owned(), Value::String(profile.clone()));
    }
    if let Some(model) = &rule.model {
        args.insert("model".to_owned(), Value::String(model.clone()));
    }
    if let Some(effort) = rule.reasoning_effort {
        args.insert(
            "reasoning_effort".to_owned(),
            serde_json::to_value(effort).context("failed to serialize reasoning_effort")?,
        );
    }
    if let Some(allowed_tools) = &rule.allowed_tools {
        args.insert(
            "allowed_tools".to_owned(),
            serde_json::to_value(allowed_tools).context("failed to serialize allowed_tools")?,
        );
    }

    Ok(Value::Object(args))
}

async fn request_host<R, W, P, T>(
    lines: &mut LineReader<R>,
    writer: &mut W,
    callback_wire_id: &str,
    method: &str,
    params: &P,
    hook_request_id: &Value,
) -> std::result::Result<T, HostRpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    P: serde::Serialize + ?Sized,
    T: serde::de::DeserializeOwned,
{
    call_peer_cancellable(
        lines,
        writer,
        callback_wire_id,
        method,
        params,
        hook_request_id,
    )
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

async fn send_cancel_callback<W>(writer: &mut W, callback_wire_id: &str)
where
    W: AsyncWrite + Unpin,
{
    let notification = Notification::cancel_request(callback_wire_id);
    _ = write_message(writer, &notification).await;
}

async fn handle_rule_failure<W>(
    rule: &GuardRule,
    label: &str,
    circuit_key: &CircuitKey,
    err: &anyhow::Error,
    circuit_breaker: &mut RuleCircuitBreaker,
    writer: &mut W,
) -> Option<PluginHookResult>
where
    W: AsyncWrite + Unpin,
{
    let raw_detail = format!("{err:#}");
    let redacted_detail = redact_diagnostic_text(&raw_detail);
    let detail = if redacted_detail.is_empty() {
        "unknown error".to_owned()
    } else {
        redacted_detail
    };

    let trip = circuit_breaker.record_failure(circuit_key, detail.clone(), Instant::now());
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
    emit_host_log(writer, HostLogLevel::Warn, &log_message).await;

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

async fn emit_host_log<W>(writer: &mut W, level: HostLogLevel, message: &str)
where
    W: AsyncWrite + Unpin,
{
    let params = HostLogParams {
        level,
        message: message.to_owned(),
        target: Some(PLUGIN_NAME.to_owned()),
    };
    if let Ok(params_val) = serde_json::to_value(params) {
        let notification = Notification::new(HOST_METHOD_LOG, params_val);
        _ = write_message(writer, &notification).await;
    }
}

#[cfg(test)]
mod tests;
