//! NDJSON-RPC 2.0 stdio server loop and `hook/invoke` dispatch for `ox-plugin-guard`.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_jsonrpc::{
    Request, Response, RpcError, parse_optional_params, parse_request, read_line_into,
    write_message,
};
use ox_protocol::plugin::{
    HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LOG, HookErrorPolicy, HookEvent,
    HookSpecificOutput, HostCompleteParams, HostCompleteResult, HostInvokeToolParams,
    HostInvokeToolResult, HostLogLevel, HostLogParams, PluginHookResult, PluginManifest,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader};

use crate::config::{DEFAULT_AGENT_MAX_TURNS, GuardConfig, GuardKind, GuardRule};
use crate::render::{DEFAULT_SYSTEM_PROMPT, render_template};
use crate::verdict::parse_verdict;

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
    tool_name: Option<String>,
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, mut writer: W, initial_config: GuardConfig) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut active_config = initial_config;
    let mut next_callback_id: u64 = 1;

    while let Some(line) = read_line_into(&mut lines, &mut line_buf)
        .await
        .context("failed to read NDJSON-RPC message")?
    {
        if is_response_frame(&line) {
            continue;
        }

        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                write_message(&mut writer, &err_resp)
                    .await
                    .context("failed to write JSON-RPC error response")?;
                continue;
            }
        };

        let Some(id) = req.id else {
            continue;
        };
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            "initialize" => {
                let resp = match handle_initialize(params, &mut active_config) {
                    Ok(manifest) => Response::ok(id, manifest),
                    Err(err) => Response::err(id, err),
                };
                write_message(&mut writer, &resp)
                    .await
                    .context("failed to write initialize response")?;
            }

            "hook/invoke" => {
                let resp = match handle_hook_invoke(
                    params,
                    &active_config,
                    &mut lines,
                    &mut line_buf,
                    &mut writer,
                    &mut next_callback_id,
                )
                .await
                {
                    Ok(value) => Response::ok(id, value),
                    Err(err) => Response::err(id, err),
                };
                write_message(&mut writer, &resp)
                    .await
                    .context("failed to write hook/invoke response")?;
            }

            "shutdown" => {
                write_message(&mut writer, &Response::ok(id, json!({})))
                    .await
                    .context("failed to write shutdown response")?;
                break;
            }

            other => {
                write_message(
                    &mut writer,
                    &Response::err(id, RpcError::method_not_found(other)),
                )
                .await
                .context("failed to write method-not-found response")?;
            }
        }
    }

    Ok(())
}

fn is_response_frame(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|val| {
        val.get("method").is_none() && (val.get("result").is_some() || val.get("error").is_some())
    })
}

fn handle_initialize(
    params: Value,
    active_config: &mut GuardConfig,
) -> std::result::Result<Value, RpcError> {
    let parsed: InitializeParams = parse_optional_params("initialize", params)?;

    if !parsed.config.rules.is_empty() {
        active_config.rules.extend(parsed.config.rules);
    }

    active_config
        .validate()
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;

    let manifest = PluginManifest {
        name: PLUGIN_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: Some(ox_protocol::plugin::PROTOCOL_VERSION),
        supported_protocol_versions: Vec::new(),
        capabilities: ox_protocol::plugin::PluginCapabilities::default(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: active_config.subscriptions(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
        services: Vec::new(),
    };

    serde_json::to_value(manifest).map_err(|err| {
        RpcError::internal_error(format!("failed to serialize plugin manifest: {err}"))
    })
}

async fn handle_hook_invoke<R, W>(
    params: Value,
    config: &GuardConfig,
    lines: &mut R,
    line_buf: &mut Vec<u8>,
    writer: &mut W,
    next_callback_id: &mut u64,
) -> std::result::Result<Value, RpcError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let meta: HookInvokeMeta = serde_json::from_value(params.clone())
        .map_err(|err| RpcError::invalid_params(format!("invalid hook/invoke params: {err}")))?;

    let mut system_messages = Vec::new();
    let mut additional_contexts = Vec::new();

    for (idx, rule) in config.rules.iter().enumerate() {
        if !rule.matches(meta.event, meta.tool_name.as_deref()) {
            continue;
        }

        let label = rule.label(idx);
        let outcome = evaluate_rule(rule, &params, lines, line_buf, writer, next_callback_id).await;

        match outcome {
            Ok(result) => {
                if result.block {
                    return serialize_hook_result(&result);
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

                if rule.on_error == HookErrorPolicy::Block {
                    let blocked = PluginHookResult {
                        block: true,
                        reason: Some(message),
                        system_message: None,
                        hook_specific_output: None,
                    };
                    return serialize_hook_result(&blocked);
                }
            }
        }
    }

    let combined = PluginHookResult {
        block: false,
        reason: None,
        system_message: (!system_messages.is_empty()).then(|| system_messages.join("\n")),
        hook_specific_output: (!additional_contexts.is_empty()).then(|| HookSpecificOutput {
            additional_context: Some(additional_contexts.join("\n")),
            ..HookSpecificOutput::default()
        }),
    };
    serialize_hook_result(&combined)
}

async fn evaluate_rule<R, W>(
    rule: &GuardRule,
    hook_input: &Value,
    lines: &mut R,
    line_buf: &mut Vec<u8>,
    writer: &mut W,
    next_callback_id: &mut u64,
) -> Result<PluginHookResult>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let prompt = render_template(&rule.prompt, hook_input);
    let system = rule.system.as_deref().map_or_else(
        || DEFAULT_SYSTEM_PROMPT.to_owned(),
        |template| render_template(template, hook_input),
    );

    let callback_id = *next_callback_id;
    *next_callback_id = next_callback_id.saturating_add(1);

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
                };
                let result: HostCompleteResult = request_host(
                    lines,
                    line_buf,
                    writer,
                    callback_id,
                    HOST_METHOD_COMPLETE,
                    params,
                )
                .await?;
                Ok(result.content)
            }

            GuardKind::Agent => {
                let arguments = build_subagent_arguments(rule, prompt, system)?;
                let params = HostInvokeToolParams {
                    name: INVOKE_SUBAGENT_TOOL.to_owned(),
                    arguments,
                };
                let result: HostInvokeToolResult = request_host(
                    lines,
                    line_buf,
                    writer,
                    callback_id,
                    HOST_METHOD_INVOKE_TOOL,
                    params,
                )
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

    let verdict = parse_verdict(&raw_output)?;
    Ok(verdict.into_hook_result())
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
    lines: &mut R,
    line_buf: &mut Vec<u8>,
    writer: &mut W,
    callback_id: u64,
    method: &str,
    params: P,
) -> Result<T>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    P: serde::Serialize,
    T: serde::de::DeserializeOwned,
{
    let req_id = Value::from(format!("guard-{callback_id}"));
    let params_val =
        serde_json::to_value(params).with_context(|| format!("failed to serialize `{method}`"))?;
    let host_req = Request::new(req_id.clone(), method, params_val);

    write_message(writer, &host_req)
        .await
        .with_context(|| format!("failed to write `{method}` request"))?;

    loop {
        let Some(line) = read_line_into(lines, line_buf)
            .await
            .with_context(|| format!("failed to read `{method}` response"))?
        else {
            return Err(anyhow!(
                "host closed connection while awaiting `{method}` response"
            ));
        };

        if !is_response_frame(&line) {
            continue;
        }

        let Ok(resp) = serde_json::from_str::<Response>(&line) else {
            continue;
        };

        if resp.id != req_id {
            continue;
        }

        let result = resp
            .into_result()
            .map_err(|err| anyhow!("`{method}` RPC error ({}): {}", err.code, err.message))?;
        return serde_json::from_value(result)
            .with_context(|| format!("invalid `{method}` result payload"));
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
        let notification = Request::notification(HOST_METHOD_LOG, params_val);
        _ = write_message(writer, &notification).await;
    }
}

fn serialize_hook_result(result: &PluginHookResult) -> std::result::Result<Value, RpcError> {
    serde_json::to_value(result).map_err(|err| {
        RpcError::internal_error(format!("failed to serialize hook/invoke result: {err}"))
    })
}

#[cfg(test)]
mod tests {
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
        let _shutdown = read_json(&mut host_in).await;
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
        let _init = read_json(&mut host_in).await;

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
        let _shutdown = read_json(&mut host_in).await;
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
            let _init = read_json(&mut host_in).await;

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
            let _shutdown = read_json(&mut host_in).await;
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
        let _init = read_json(&mut host_in).await;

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

        // Deliver the late callback response after the rule already timed out.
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
        let _shutdown = read_json(&mut host_in).await;
        server.await.expect("join").expect("clean shutdown");
    }
}
