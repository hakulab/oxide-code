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
    HostLogLevel, HostLogParams, PermissionDecision, PluginCapabilities, PluginHookResult,
    PluginManifest, SessionMode,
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

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    #[serde(default)]
    config: GuardConfig,
}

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
    let parsed: InitializeParams = parse_optional_params("initialize", params)?;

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
                Ok(result.content)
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
                Ok(result.content)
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
        parse_permission_verdict(&raw_output)
    } else {
        let verdict = parse_verdict(&raw_output)?;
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
mod tests {
    use std::time::Duration;

    use indoc::{formatdoc, indoc};
    use ox_jsonrpc::{Request, Response, read_line, write_message};
    use ox_protocol::plugin::{
        HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LOG, HookErrorPolicy, HookEvent,
        PluginHookResult, PluginManifest,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};

    use super::serve;
    use crate::config::GuardConfig;

    async fn read_json<R: AsyncBufRead + Unpin>(reader: &mut R) -> Value {
        let line = read_line(reader)
            .await
            .expect("read line")
            .expect("expected message");
        serde_json::from_str(&line).expect("valid json")
    }

    async fn send_json<W: AsyncWrite + Unpin>(writer: &mut W, msg: &impl serde::Serialize) {
        write_message(writer, msg).await.expect("write message");
    }

    #[tokio::test]
    async fn prompt_rule_calls_host_complete_with_profile_and_blocks() {
        let config = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "block-rm"
            event = "PreToolUse"
            kind = "prompt"
            matchers = ["bash"]
            profile = "fast"
            reasoning_effort = "low"
            max_tokens = 128
            prompt = "Inspect tool={{tool_name}} args={{tool_input}}"
        "#})
        .expect("valid config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        let init_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("init response");
        let manifest: PluginManifest =
            serde_json::from_value(init_resp.into_result().expect("init ok")).expect("manifest");
        assert_eq!(manifest.name, "ox-plugin-guard");
        assert_eq!(manifest.hooks.len(), 1);
        assert_eq!(manifest.hooks[0].event, HookEvent::PreToolUse);
        assert_eq!(manifest.hooks[0].matchers, vec!["bash"]);

        send_json(
            &mut host_out,
            &Request::new(
                2,
                "hook/invoke",
                json!({
                    "event": "PreToolUse",
                    "cwd": "/home/u/src/app",
                    "tool_name": "bash",
                    "tool_input": { "command": "rm -rf /" },
                }),
            ),
        )
        .await;

        let callback: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("host/complete request");
        assert_eq!(callback.method, HOST_METHOD_COMPLETE);
        let cb_params = callback.params.expect("callback params");
        assert_eq!(cb_params["profile"], "fast");
        assert_eq!(cb_params["reasoning_effort"], "low");
        assert_eq!(cb_params["max_tokens"], 128);
        assert_eq!(
            cb_params["prompt"],
            r#"Inspect tool=bash args={"command":"rm -rf /"}"#
        );

        send_json(
            &mut host_out,
            &Response::ok(
                callback.id.expect("callback id"),
                json!({ "content": r#"{"ok": false, "reason": "Destructive rm command"}"# }),
            ),
        )
        .await;

        let hook_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("hook response");
        let result: PluginHookResult =
            serde_json::from_value(hook_resp.into_result().expect("hook ok")).expect("hook result");
        assert!(result.block);
        assert_eq!(result.reason.as_deref(), Some("Destructive rm command"));

        send_json(&mut host_out, &Request::new(3, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn prompt_wait_selects_rules_by_wait_kind() {
        let config = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            event = "PromptWait"
            matchers = ["idle_prompt"]
            prompt = "Idle"

            [[rules]]
            event = "PromptWait"
            matchers = ["permission_confirm"]
            prompt = "Confirm {{tool_name}}"
        "#})
        .expect("valid config");

        let (mut host_out, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));
        let mut host_in = BufReader::new(host_rx);

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        _ = read_json(&mut host_in).await;

        for (id, wait_kind, tool_name, prompt) in [
            (2, "idle_prompt", None, "Idle"),
            (3, "permission_confirm", Some("bash"), "Confirm bash"),
        ] {
            let params = json!({
                "event": "PromptWait",
                "cwd": "/home/u/src/app",
                "wait_kind": wait_kind,
                "tool_name": tool_name,
            });
            send_json(&mut host_out, &Request::new(id, "hook/invoke", params)).await;

            let callback: Request =
                serde_json::from_value(read_json(&mut host_in).await).expect("complete request");
            assert_eq!(callback.method, HOST_METHOD_COMPLETE, "{wait_kind}");
            assert_eq!(
                callback.params.expect("params")["prompt"],
                prompt,
                "{wait_kind}"
            );

            send_json(
                &mut host_out,
                &Response::ok(
                    callback.id.expect("callback id"),
                    json!({ "content": r#"{"ok": true, "systemMessage": "handled"}"# }),
                ),
            )
            .await;
            let result = read_hook_result(&mut host_in).await;
            assert_eq!(
                result.system_message.as_deref(),
                Some("handled"),
                "{wait_kind}"
            );
        }

        send_json(&mut host_out, &Request::new(4, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn agent_rule_calls_invoke_subagent_and_accumulates_messages() {
        let config = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "verify-tests"
            event = "Stop"
            kind = "agent"
            profile = "verifier"
            allowed_tools = ["read", "bash"]
            max_turns = 4
            prompt = "Verify: {{last_assistant_message}}"

            [[rules]]
            name = "final-note"
            event = "Stop"
            kind = "prompt"
            prompt = "Summarize: {{last_assistant_message}}"
        "#})
        .expect("valid config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        _ = read_json(&mut host_in).await;

        send_json(
            &mut host_out,
            &Request::new(
                2,
                "hook/invoke",
                json!({
                    "event": "Stop",
                    "cwd": "/home/u/src/app",
                    "last_assistant_message": "All done.",
                }),
            ),
        )
        .await;

        let agent_cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("invoke_tool request");
        assert_eq!(agent_cb.method, HOST_METHOD_INVOKE_TOOL);
        let cb_params = agent_cb.params.expect("agent params");
        assert_eq!(cb_params["name"], "invoke_subagent");
        assert_eq!(cb_params["arguments"]["profile"], "verifier");
        assert_eq!(cb_params["arguments"]["max_turns"], 4);
        assert_eq!(
            cb_params["arguments"]["allowed_tools"],
            json!(["read", "bash"])
        );
        assert_eq!(cb_params["arguments"]["prompt"], "Verify: All done.");

        send_json(
            &mut host_out,
            &Response::ok(
                agent_cb.id.expect("agent cb id"),
                json!({ "content": r#"{"ok": true, "systemMessage": "Tests green."}"# }),
            ),
        )
        .await;

        let prompt_cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("complete request");
        assert_eq!(prompt_cb.method, HOST_METHOD_COMPLETE);
        send_json(
            &mut host_out,
            &Response::ok(
                prompt_cb.id.expect("prompt cb id"),
                json!({ "content": r#"{"ok": true, "systemMessage": "Checked."}"# }),
            ),
        )
        .await;

        let hook_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("hook response");
        let result: PluginHookResult =
            serde_json::from_value(hook_resp.into_result().expect("hook ok")).expect("hook result");
        assert!(!result.block);
        assert_eq!(
            result.system_message.as_deref(),
            Some("Tests green.\nChecked.")
        );

        send_json(&mut host_out, &Request::new(3, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn malformed_verdict_logs_warn_and_honors_on_error_policy() {
        for (policy, expect_block) in [
            (HookErrorPolicy::Allow, false),
            (HookErrorPolicy::Block, true),
        ] {
            let policy_str = match policy {
                HookErrorPolicy::Allow => "allow",
                HookErrorPolicy::Block => "block",
            };
            let config = GuardConfig::from_toml_str(&formatdoc! {r#"
                [[rules]]
                name = "strict-check"
                event = "Stop"
                on_error = "{policy_str}"
                prompt = "Check."
            "#})
            .expect("valid config");

            let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
            let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
            let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

            let mut host_in = BufReader::new(host_rx);
            let mut host_out = host_tx;

            send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
            _ = read_json(&mut host_in).await;

            send_json(
                &mut host_out,
                &Request::new(2, "hook/invoke", json!({ "event": "Stop", "cwd": "/tmp" })),
            )
            .await;

            let cb: Request =
                serde_json::from_value(read_json(&mut host_in).await).expect("complete request");
            send_json(
                &mut host_out,
                &Response::ok(
                    cb.id.expect("cb id"),
                    json!({ "content": "not valid json" }),
                ),
            )
            .await;

            let log_note: Request =
                serde_json::from_value(read_json(&mut host_in).await).expect("host/log note");
            assert_eq!(log_note.method, HOST_METHOD_LOG);
            assert!(log_note.id.is_none());
            let log_params = log_note.params.expect("log params");
            assert_eq!(log_params["level"], "warn");

            let hook_resp: Response =
                serde_json::from_value(read_json(&mut host_in).await).expect("hook response");
            let result: PluginHookResult =
                serde_json::from_value(hook_resp.into_result().expect("hook ok"))
                    .expect("hook result");
            assert_eq!(result.block, expect_block, "policy={policy_str}");

            send_json(&mut host_out, &Request::new(3, "shutdown", json!({}))).await;
            _ = read_json(&mut host_in).await;
            server.await.expect("join").expect("clean shutdown");
        }
    }

    #[tokio::test]
    async fn timed_out_rule_ignores_late_host_response_and_keeps_transport_usable() {
        let config = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "fast-timeout"
            event = "Stop"
            on_error = "allow"
            timeout_ms = 20
            prompt = "Check."
        "#})
        .expect("valid config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        _ = read_json(&mut host_in).await;

        send_json(
            &mut host_out,
            &Request::new(2, "hook/invoke", json!({ "event": "Stop", "cwd": "/tmp" })),
        )
        .await;

        let first_cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("first complete request");
        let first_cb_id = first_cb.id.expect("first callback id");

        let log_note: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("timeout host/log note");
        assert_eq!(log_note.method, HOST_METHOD_LOG);
        assert!(log_note.id.is_none());

        let first_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("first hook response");
        let first_result: PluginHookResult =
            serde_json::from_value(first_resp.into_result().expect("first hook ok"))
                .expect("first hook result");
        assert!(!first_result.block);

        send_json(
            &mut host_out,
            &Response::ok(
                first_cb_id,
                json!({ "content": r#"{"ok": false, "reason": "too late"}"# }),
            ),
        )
        .await;

        send_json(
            &mut host_out,
            &Request::new(3, "hook/invoke", json!({ "event": "Stop", "cwd": "/tmp" })),
        )
        .await;

        let second_cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("second complete request");
        assert_eq!(second_cb.method, HOST_METHOD_COMPLETE);
        send_json(
            &mut host_out,
            &Response::ok(
                second_cb.id.expect("second callback id"),
                json!({ "content": r#"{"ok": false, "reason": "Blocked on retry"}"# }),
            ),
        )
        .await;

        let second_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("second hook response");
        assert_eq!(second_resp.id, json!(3));
        let second_result: PluginHookResult =
            serde_json::from_value(second_resp.into_result().expect("second hook ok"))
                .expect("second hook result");
        assert!(second_result.block);
        assert_eq!(second_result.reason.as_deref(), Some("Blocked on retry"));

        send_json(&mut host_out, &Request::new(4, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn invalid_initialize_does_not_mutate_active_config() {
        let initial = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "existing"
            event = "Stop"
            prompt = "Check."
        "#})
        .expect("valid initial config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, initial));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(
            &mut host_out,
            &Request::new(
                1,
                "initialize",
                json!({
                    "config": {
                        "rules": [{
                            "name": "bad",
                            "event": "PreToolUse",
                            "prompt": "   "
                        }]
                    }
                }),
            ),
        )
        .await;
        let bad_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("bad init response");
        assert!(bad_resp.error.is_some());

        send_json(&mut host_out, &Request::new(2, "initialize", json!({}))).await;
        let ok_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("ok init response");
        let manifest: PluginManifest =
            serde_json::from_value(ok_resp.into_result().expect("init ok")).expect("manifest");
        assert_eq!(manifest.hooks.len(), 1);
        assert_eq!(manifest.hooks[0].event, HookEvent::Stop);

        send_json(&mut host_out, &Request::new(3, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    async fn read_hook_result<R: AsyncBufRead + Unpin>(host_in: &mut R) -> PluginHookResult {
        let resp: Response =
            serde_json::from_value(read_json(host_in).await).expect("hook response");
        serde_json::from_value(resp.into_result().expect("hook ok")).expect("hook result")
    }

    #[tokio::test]
    async fn auto_classifier_advertises_capability_skips_readonly_and_degrades_on_error() {
        let config = GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            enabled = true
            profile = "fast"
        "#})
        .expect("valid config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        let init_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("init response");
        let manifest: PluginManifest =
            serde_json::from_value(init_resp.into_result().expect("init ok")).expect("manifest");
        assert!(manifest.capabilities.permission_classifier);
        assert_eq!(manifest.hooks.len(), 1);
        assert_eq!(manifest.hooks[0].event, HookEvent::PermissionRequest);

        let perm_req = |id: u64, tool: &str, args: Value, read_only: bool| {
            Request::new(
                id,
                "hook/invoke",
                json!({
                    "event": "PermissionRequest",
                    "cwd": "/home/u/src/app",
                    "session_mode": "auto",
                    "tool_name": tool,
                    "tool_input": args,
                    "tool_read_only": read_only,
                }),
            )
        };

        send_json(
            &mut host_out,
            &perm_req(2, "read", json!({ "path": "Cargo.toml" }), true),
        )
        .await;
        let ro_result = read_hook_result(&mut host_in).await;
        assert!(!ro_result.block);
        assert!(ro_result.hook_specific_output.is_none());

        send_json(
            &mut host_out,
            &perm_req(3, "bash", json!({ "command": "cargo test" }), false),
        )
        .await;
        let cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("complete request");
        assert_eq!(cb.method, HOST_METHOD_COMPLETE);
        let cb_params = cb.params.expect("cb params");
        assert_eq!(cb_params["profile"], "fast");
        assert_eq!(cb_params["reasoning_effort"], "low");
        assert_eq!(cb_params["max_tokens"], 1_024);

        send_json(
            &mut host_out,
            &Response::ok(
                cb.id.expect("cb id"),
                json!({ "content": r#"{"decision": "allow", "reason": "Local test run"}"# }),
            ),
        )
        .await;
        let allow_result = read_hook_result(&mut host_in).await;
        assert_eq!(
            allow_result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Allow)
        );

        send_json(
            &mut host_out,
            &perm_req(4, "bash", json!({ "command": "git push" }), false),
        )
        .await;
        let err_cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("complete request");
        send_json(
            &mut host_out,
            &Response::ok(
                err_cb.id.expect("err cb id"),
                json!({ "content": "malformed" }),
            ),
        )
        .await;
        let log_note: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("log note");
        assert_eq!(log_note.method, HOST_METHOD_LOG);
        let ask_result = read_hook_result(&mut host_in).await;
        assert_eq!(
            ask_result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Ask)
        );

        send_json(&mut host_out, &Request::new(5, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn file_edits_short_circuits_without_llm_and_falls_through_outside_workspace() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(workspace.join("src")).expect("create src");
        std::fs::create_dir_all(workspace.join(".git/hooks")).expect("create hooks");
        std::fs::create_dir_all(&outside).expect("create outside");
        let cwd = workspace.to_string_lossy().into_owned();

        let config = GuardConfig::from_toml_str(indoc! {r#"
            [file_edits]
            enabled = true
            deny_paths = ["**/secrets/**"]

            [auto_classifier]
            enabled = true
            profile = "fast"
        "#})
        .expect("valid config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        let init_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("init response");
        let manifest: PluginManifest =
            serde_json::from_value(init_resp.into_result().expect("init ok")).expect("manifest");
        assert!(manifest.capabilities.permission_classifier);

        let edit_req = |id: u64, tool: &str, path: String| {
            Request::new(
                id,
                "hook/invoke",
                json!({
                    "event": "PermissionRequest",
                    "cwd": cwd,
                    "session_mode": "auto",
                    "tool_name": tool,
                    "tool_input": { "path": path },
                    "tool_read_only": false,
                }),
            )
        };

        send_json(
            &mut host_out,
            &edit_req(2, "edit", "src/main.rs".to_owned()),
        )
        .await;
        let allow_result = read_hook_result(&mut host_in).await;
        assert_eq!(
            allow_result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Allow)
        );

        send_json(
            &mut host_out,
            &edit_req(3, "write", ".git/hooks/pre-commit".to_owned()),
        )
        .await;
        let ask_path_result = read_hook_result(&mut host_in).await;
        assert_eq!(
            ask_path_result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Ask)
        );

        send_json(
            &mut host_out,
            &edit_req(4, "write", "config/secrets/prod.env".to_owned()),
        )
        .await;
        let deny_path_result = read_hook_result(&mut host_in).await;
        assert_eq!(
            deny_path_result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Deny)
        );

        let outside_path = outside.join("notes.txt").to_string_lossy().into_owned();
        send_json(&mut host_out, &edit_req(5, "write", outside_path)).await;
        let cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("classifier callback");
        assert_eq!(cb.method, HOST_METHOD_COMPLETE);
        send_json(
            &mut host_out,
            &Response::ok(
                cb.id.expect("cb id"),
                json!({ "content": r#"{"decision": "ask", "reason": "Outside workspace"}"# }),
            ),
        )
        .await;
        let fallthrough_result = read_hook_result(&mut host_in).await;
        assert_eq!(
            fallthrough_result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Ask)
        );

        send_json(&mut host_out, &Request::new(6, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn inline_initialize_config_replaces_builtin_ask_paths_when_no_file_loaded() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".ox")).expect("create .ox");
        let cwd = workspace.to_string_lossy().into_owned();

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, GuardConfig::builtin_default()));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(
            &mut host_out,
            &Request::new(
                1,
                "initialize",
                json!({
                    "config": {
                        "file_edits": {
                            "enabled": true,
                            "ask_paths": []
                        }
                    }
                }),
            ),
        )
        .await;
        let init_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("init response");
        assert!(init_resp.into_result().is_ok());

        send_json(
            &mut host_out,
            &Request::new(
                2,
                "hook/invoke",
                json!({
                    "event": "PermissionRequest",
                    "cwd": cwd,
                    "session_mode": "auto",
                    "tool_name": "edit",
                    "tool_input": { "path": ".ox/guard.toml" },
                    "tool_read_only": false,
                }),
            ),
        )
        .await;
        let result = read_hook_result(&mut host_in).await;
        assert_eq!(
            result
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Allow),
            "inline Layer 1 ask_paths = [] should replace default.toml ask_paths"
        );

        send_json(&mut host_out, &Request::new(3, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn serve_with_overlays_preserves_layer_semantics_across_inline_and_failed_initialize() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".ox")).expect("create .ox");
        std::fs::create_dir_all(workspace.join(".git/hooks")).expect("create hooks");
        let cwd = workspace.to_string_lossy().into_owned();

        let project_overlay = GuardConfig::from_toml_str(indoc! {r#"
            [file_edits]
            allow_paths_append = ["../shared"]
            ask_paths = []
            ask_paths_append = ["**/prod/**"]
            deny_paths = []
            deny_paths_append = ["**/keys/**"]
        "#})
        .expect("valid project overlay");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(super::serve_with_overlays(
            plugin_rx,
            plugin_tx,
            GuardConfig::builtin_default(),
            vec![project_overlay],
        ));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        // Failed initialize must not mutate base or active state.
        send_json(
            &mut host_out,
            &Request::new(
                1,
                "initialize",
                json!({
                    "config": {
                        "file_edits": {
                            "enabled": true,
                            "ask_paths": ["[unclosed"]
                        }
                    }
                }),
            ),
        )
        .await;
        let bad_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("invalid init response");
        assert!(bad_resp.error.is_some());

        // Subsequent valid inline Layer 1 config replaces Layer 0 ask_paths and sets global
        // deny_paths, then re-applies the Layer 2 project overlay without weakening them.
        send_json(
            &mut host_out,
            &Request::new(
                2,
                "initialize",
                json!({
                    "config": {
                        "file_edits": {
                            "enabled": true,
                            "ask_paths": ["**/.ox/**"],
                            "deny_paths": ["**/secrets/**"]
                        }
                    }
                }),
            ),
        )
        .await;
        let ok_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("valid init response");
        assert!(ok_resp.into_result().is_ok());

        let check = |id: u64, path: &str| {
            Request::new(
                id,
                "hook/invoke",
                json!({
                    "event": "PermissionRequest",
                    "cwd": cwd,
                    "session_mode": "auto",
                    "tool_name": "edit",
                    "tool_input": { "path": path },
                    "tool_read_only": false,
                }),
            )
        };

        // Layer 1 replaced default.toml ask_paths, so .git/hooks is now allowed.
        send_json(&mut host_out, &check(3, ".git/hooks/pre-commit")).await;
        assert_eq!(
            read_hook_result(&mut host_in)
                .await
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Allow)
        );

        // Layer 2 could not clear Layer 1 ask_paths (**/.ox/**) and appended **/prod/**.
        for (id, path) in [(4, ".ox/guard.toml"), (5, "deploy/prod/app.toml")] {
            send_json(&mut host_out, &check(id, path)).await;
            assert_eq!(
                read_hook_result(&mut host_in)
                    .await
                    .hook_specific_output
                    .and_then(|o| o.permission_decision),
                Some(ox_protocol::plugin::PermissionDecision::Ask),
                "path `{path}` expected Ask"
            );
        }

        // Layer 2 could not clear Layer 1 deny_paths (**/secrets/**) and appended **/keys/**.
        for (id, path) in [(6, "config/secrets/a.env"), (7, "certs/keys/tls.key")] {
            send_json(&mut host_out, &check(id, path)).await;
            assert_eq!(
                read_hook_result(&mut host_in)
                    .await
                    .hook_specific_output
                    .and_then(|o| o.permission_decision),
                Some(ox_protocol::plugin::PermissionDecision::Deny),
                "path `{path}` expected Deny"
            );
        }

        send_json(&mut host_out, &Request::new(8, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }

    #[tokio::test]
    async fn interleaved_permission_request_during_prompt_wait_receives_response() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(workspace.join("src")).expect("create src");
        let cwd = workspace.to_string_lossy().into_owned();

        let config = GuardConfig::from_toml_str(indoc! {r#"
            [file_edits]
            enabled = true

            [[rules]]
            event = "PromptWait"
            matchers = ["idle_prompt"]
            kind = "prompt"
            prompt = "Inspect prompt wait for {{wait_kind}}"
        "#})
        .expect("valid config");

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(serve(plugin_rx, plugin_tx, config));

        let mut host_in = BufReader::new(host_rx);
        let mut host_out = host_tx;

        send_json(&mut host_out, &Request::new(1, "initialize", json!({}))).await;
        let init_resp: Response =
            serde_json::from_value(read_json(&mut host_in).await).expect("init response");
        assert!(init_resp.into_result().is_ok());

        send_json(
            &mut host_out,
            &Request::new(
                2,
                "hook/invoke",
                json!({
                    "event": "PromptWait",
                    "wait_kind": "idle_prompt",
                    "cwd": cwd,
                }),
            ),
        )
        .await;

        let cb: Request =
            serde_json::from_value(read_json(&mut host_in).await).expect("host/complete request");
        assert_eq!(cb.method, HOST_METHOD_COMPLETE);
        let cb_id = cb.id.expect("callback id");

        send_json(
            &mut host_out,
            &Request::new(
                3,
                "hook/invoke",
                json!({
                    "event": "PermissionRequest",
                    "cwd": cwd,
                    "session_mode": "auto",
                    "tool_name": "edit",
                    "tool_input": { "path": "src/main.rs" },
                    "tool_read_only": false,
                }),
            ),
        )
        .await;
        send_json(
            &mut host_out,
            &Response::ok(
                cb_id,
                json!({ "content": r#"{"ok": true, "reason": "ready"}"# }),
            ),
        )
        .await;

        let wait_resp: Response = serde_json::from_value(
            tokio::time::timeout(Duration::from_secs(2), read_json(&mut host_in))
                .await
                .expect("PromptWait response should arrive"),
        )
        .expect("PromptWait response");
        assert_eq!(wait_resp.id, json!(2));
        let wait_hook: PluginHookResult =
            serde_json::from_value(wait_resp.into_result().expect("PromptWait ok"))
                .expect("PromptWait hook result");
        assert!(!wait_hook.block);

        let perm_resp: Response = serde_json::from_value(
            tokio::time::timeout(Duration::from_secs(2), read_json(&mut host_in))
                .await
                .expect("interleaved PermissionRequest response should arrive"),
        )
        .expect("PermissionRequest response");
        assert_eq!(perm_resp.id, json!(3));
        let perm_hook: PluginHookResult =
            serde_json::from_value(perm_resp.into_result().expect("PermissionRequest ok"))
                .expect("PermissionRequest hook result");
        assert_eq!(
            perm_hook
                .hook_specific_output
                .and_then(|o| o.permission_decision),
            Some(ox_protocol::plugin::PermissionDecision::Allow)
        );

        send_json(&mut host_out, &Request::new(4, "shutdown", json!({}))).await;
        _ = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }
}
