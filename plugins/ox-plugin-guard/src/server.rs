//! NDJSON-RPC 2.0 stdio server loop and `hook/invoke` dispatch for `ox-plugin-guard`.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_jsonrpc::{
    DispatchAction, LineReader, Notification, Response, RpcError, call_peer, parse_optional_params,
    serve_ndjson, write_message,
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

use crate::config::{
    CompiledGuardConfig, DEFAULT_AGENT_MAX_TURNS, GuardConfig, GuardErrorPolicy, GuardKind,
    GuardRule,
};
use crate::render::{DEFAULT_PERMISSION_SYSTEM_PROMPT, DEFAULT_SYSTEM_PROMPT, render_template};
use crate::verdict::{parse_permission_verdict, parse_verdict};

const PLUGIN_NAME: &str = "ox-plugin-guard";
const INVOKE_SUBAGENT_TOOL: &str = "invoke_subagent";

#[derive(Debug, Deserialize)]
struct HookInvokeMeta {
    event: HookEvent,
    cwd: Option<String>,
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
    mut base_config: GuardConfig,
    overlay_configs: Vec<GuardConfig>,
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
            ) {
                Ok(manifest) => DispatchAction::Reply(Response::ok_serialize(id, &manifest)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "hook/invoke" => match handle_hook_invoke(
                params,
                &active_config,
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
    params: Value,
    config: &CompiledGuardConfig,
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
        let outcome = evaluate_rule(rule, &params, lines, writer, next_callback_id).await;

        match outcome {
            Ok(result) => {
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

            Err(err) => {
                let message = format!("guard rule `{label}` failed: {err:#}");
                emit_host_log(writer, HostLogLevel::Warn, &message).await;

                match rule.on_error {
                    GuardErrorPolicy::Block => {
                        return Ok(PluginHookResult {
                            block: true,
                            reason: Some(message),
                            system_message: None,
                            hook_specific_output: None,
                        });
                    }
                    GuardErrorPolicy::Ask => {
                        return Ok(PluginHookResult {
                            block: false,
                            reason: None,
                            system_message: None,
                            hook_specific_output: Some(HookSpecificOutput {
                                permission_decision: Some(PermissionDecision::Ask),
                                permission_decision_reason: Some(message),
                                ..HookSpecificOutput::default()
                            }),
                        });
                    }
                    GuardErrorPolicy::Allow => {}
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

#[derive(Debug)]
struct RawGuardOutput {
    content: String,
    stop_reason: Option<String>,
}

async fn evaluate_rule<R, W>(
    rule: &GuardRule,
    hook_input: &Value,
    lines: &mut LineReader<R>,
    writer: &mut W,
    next_callback_id: &mut u64,
) -> Result<PluginHookResult>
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

    let session_id = hook_input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let call = async {
        match rule.kind {
            GuardKind::Prompt => {
                let params = HostCompleteParams {
                    prompt,
                    system: Some(system),
                    profile: rule.profile.clone(),
                    model: rule.model.clone(),
                    reasoning_effort: rule.reasoning_effort,
                    max_tokens: rule.max_tokens,
                    session_id,
                };
                let result: HostCompleteResult =
                    request_host(lines, writer, callback_id, HOST_METHOD_COMPLETE, &params).await?;
                Ok(RawGuardOutput {
                    content: result.content,
                    stop_reason: result.stop_reason,
                })
            }

            GuardKind::Agent => {
                let arguments = build_subagent_arguments(rule, prompt, system)?;
                let params = HostInvokeToolParams {
                    name: INVOKE_SUBAGENT_TOOL.to_owned(),
                    arguments,
                    session_id,
                };
                let result: HostInvokeToolResult =
                    request_host(lines, writer, callback_id, HOST_METHOD_INVOKE_TOOL, &params)
                        .await?;
                if result.is_error {
                    return Err(anyhow!(
                        "subagent tool returned error: {}",
                        result.content.trim()
                    ));
                }
                Ok(RawGuardOutput {
                    content: result.content,
                    stop_reason: None,
                })
            }
        }
    };

    let raw_output = match rule.timeout_ms {
        Some(ms) if ms > 0 => tokio::time::timeout(Duration::from_millis(ms), call)
            .await
            .map_err(|_| anyhow!("timed out after {ms}ms"))??,
        _ => call.await?,
    };

    if rule.event == HookEvent::PermissionRequest {
        parse_permission_verdict(&raw_output.content, raw_output.stop_reason.as_deref())
    } else {
        let verdict = parse_verdict(&raw_output.content, raw_output.stop_reason.as_deref())?;
        Ok(verdict.into_hook_result())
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
    callback_id: u64,
    method: &str,
    params: &P,
) -> Result<T>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    P: serde::Serialize + ?Sized,
    T: serde::de::DeserializeOwned,
{
    call_peer(
        lines,
        writer,
        format!("guard-{callback_id}"),
        method,
        params,
    )
    .await
    .map_err(|err| anyhow!("`{method}` RPC error ({}): {}", err.code, err.message))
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
