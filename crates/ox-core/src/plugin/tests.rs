use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

use tempfile::tempdir;

use crate::hooks::{HookErrorPolicy, HookEvent, PermissionDecision};
use crate::message::Message;
use crate::test_support::{ScriptedPlugin, ScriptedReply};

use super::*;

fn test_manifest(name: &str) -> PluginManifest {
    PluginManifest {
        name: name.into(),
        version: "0.1.0".into(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
    }
}

struct RecordingCallback {
    calls: StdMutex<Vec<(String, Value)>>,
}

impl RecordingCallback {
    fn new() -> Self {
        Self {
            calls: StdMutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl HostCallback for RecordingCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), params.clone()));
        match method {
            "ui/confirm" => Ok(json!({ "confirmed": true })),

            _ => Err(RpcError::method_not_found(method)),
        }
    }
}

#[test]
fn plugin_config_timeout_uses_default_and_override() {
    let default_cfg = PluginConfig {
        name: "default".into(),
        command: vec!["sh".into()],
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };
    assert_eq!(
        default_cfg.timeout(),
        Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)
    );

    let custom_cfg = PluginConfig {
        name: "custom".into(),
        command: vec!["sh".into()],
        timeout_ms: Some(250),
        env: BTreeMap::new(),
        config: Value::Null,
    };
    assert_eq!(custom_cfg.timeout(), Duration::from_millis(250));
}

#[tokio::test]
async fn noop_host_callback_returns_method_not_found() {
    let err = NoopHostCallback
        .handle_request("ui/select", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, RPC_METHOD_NOT_FOUND);
    assert!(err.message.contains("ui/select"));
}

#[tokio::test]
async fn spawn_initialize_call_tool_invoke_command_and_shutdown() {
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_plugin.sh");
    let mut cfg = PluginConfig {
        name: "demo".into(),
        command: vec!["sh".into(), fixture_path.to_string_lossy().into_owned()],
        timeout_ms: Some(5_000),
        env: BTreeMap::new(),
        config: Value::Null,
    };
    cfg.env.insert("PLUGIN_TEST_ENV".into(), "from-env".into());

    let client = PluginClient::spawn(&cfg, Arc::new(NoopHostCallback))
        .await
        .unwrap();
    assert_eq!(client.manifest().name, "demo");
    assert_eq!(client.manifest().version, "0.1.0");
    assert_eq!(client.manifest().tools.len(), 1);
    assert_eq!(client.manifest().commands.len(), 1);
    assert_eq!(
        client.manifest().commands[0].default_keybinding.as_deref(),
        Some("ctrl+h")
    );

    let tool_out = client
        .call_tool("echo_tool", json!({ "msg": "hi" }))
        .await
        .unwrap();
    assert_eq!(tool_out, ToolOutput::ok("tool ok"));

    let cmd_out = client
        .invoke_command("hello", "world", &PluginCommandContext::default())
        .await
        .unwrap();
    assert_eq!(
        cmd_out,
        PluginCommandOutput {
            content: "ran: from-env".into(),
            description: None,
            mode: PluginCommandOutputMode::Markdown,
        }
    );

    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn list_commands_and_invoke_command_with_fallback() {
    let mut dynamic_manifest = test_manifest("prompts");
    dynamic_manifest.commands.push(PluginCommand {
        name: "srv:old".into(),
        description: "Old".into(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let client = ScriptedPlugin::new(dynamic_manifest)
        .on_request("command/list", |_| {
            ScriptedReply::Result(json!({
                "commands": [{
                    "name": "srv:review",
                    "description": "Review PR",
                    "arguments": [{
                        "name": "pr",
                        "description": "PR number",
                        "required": true,
                    }],
                }],
            }))
        })
        .on_request("command/invoke", |params| {
            assert_eq!(params["name"], json!("srv:review"));
            assert_eq!(params["args"], json!("42"));
            assert_eq!(params["context"]["model"], json!("claude-sonnet"));
            assert_eq!(
                params["context"]["state_db_path"],
                json!("/tmp/ox-state.db")
            );
            ScriptedReply::Result(json!({
                "content": "Review PR #42",
                "description": "Review PR",
                "mode": "prompt",
            }))
        })
        .connect()
        .await
        .unwrap();

    let cmds = client.list_commands().await.unwrap();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].name, "srv:review");
    assert_eq!(cmds[0].arguments.len(), 1);
    assert!(cmds[0].arguments[0].required);

    let ctx = PluginCommandContext {
        state_db_path: Some(PathBuf::from("/tmp/ox-state.db")),
        session_id: Some("session-1".into()),
        cwd: None,
        model: Some("claude-sonnet".into()),
        provider: Some("anthropic".into()),
    };
    let output = client
        .invoke_command("srv:review", "42", &ctx)
        .await
        .unwrap();
    assert_eq!(
        output,
        PluginCommandOutput {
            content: "Review PR #42".into(),
            description: Some("Review PR".into()),
            mode: PluginCommandOutputMode::Prompt,
        }
    );

    // Fallback to manifest commands when plugin does not implement command/list (-32601).
    let mut static_manifest = test_manifest("static");
    static_manifest.commands.push(PluginCommand {
        name: "hello".into(),
        description: "Say hello".into(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let static_client = ScriptedPlugin::new(static_manifest)
        .connect()
        .await
        .unwrap();
    let fallback_cmds = static_client.list_commands().await.unwrap();
    assert_eq!(fallback_cmds.len(), 1);
    assert_eq!(fallback_cmds[0].name, "hello");

    // Non--32601 RPC errors from command/list propagate instead of falling back.
    let mut error_manifest = test_manifest("broken");
    error_manifest.commands.push(PluginCommand {
        name: "hello".into(),
        description: "Say hello".into(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let error_client = ScriptedPlugin::new(error_manifest)
        .on_request("command/list", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal failure"))
        })
        .connect()
        .await
        .unwrap();
    let err = error_client.list_commands().await.unwrap_err();
    assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
}

#[tokio::test]
async fn bidirectional_host_callback_during_tool_call() {
    let callback = Arc::new(RecordingCallback::new());
    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(5),
        callback.clone(),
        |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("cb")).unwrap(),
            )
            .await;

            let call = peer.read_message().await.unwrap();
            let cb_reply = peer
                .call_host("cb-1", "ui/confirm", json!({ "prompt": "proceed?" }))
                .await;
            let err_reply = peer.call_host("cb-2", "ui/unknown", json!({})).await;
            peer.notify_host("log/notify", json!({ "msg": "ignored" }))
                .await;

            if cb_reply["result"]["confirmed"] == true && err_reply["error"]["code"] == -32601 {
                peer.respond_ok(
                    &call["id"],
                    json!({ "content": "confirmed", "is_error": false }),
                )
                .await;
            } else {
                peer.respond_ok(
                    &call["id"],
                    json!({ "content": "unexpected", "is_error": true }),
                )
                .await;
            }
        },
    )
    .await
    .unwrap();

    let out = client.call_tool("ask", json!({})).await.unwrap();
    assert_eq!(out, ToolOutput::ok("confirmed"));

    let calls = callback.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "ui/confirm");
    assert_eq!(calls[0].1, json!({ "prompt": "proceed?" }));
    assert_eq!(calls[1].0, "ui/unknown");
}

#[tokio::test]
async fn plugin_tool_registers_and_executes_via_tool_registry() {
    let mut manifest = test_manifest("tools");
    manifest.tools.push(ToolDefinition {
        name: "greet".into(),
        description: "Greet user".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
    });
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("tool/call", |_| {
                ScriptedReply::Result(json!({ "content": "hello from plugin" }))
            })
            .connect()
            .await
            .unwrap(),
    );

    let mut registry = ToolRegistry::new();
    register_plugin_tools(&mut registry, &client);
    assert!(registry.get("greet").is_some());

    let dir = tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let out = registry
        .execute(&ctx, "greet", json!({ "name": "ox" }))
        .await
        .unwrap();
    assert_eq!(out, ToolOutput::ok("hello from plugin"));
}

#[tokio::test]
async fn error_paths_empty_command_spawn_rpc_json_eof_and_timeout() {
    // Empty command
    let empty = PluginConfig {
        name: "empty".into(),
        command: Vec::new(),
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };
    assert!(matches!(
        PluginClient::spawn(&empty, Arc::new(NoopHostCallback)).await,
        Err(PluginError::EmptyCommand)
    ));

    // Spawn failure
    let missing = PluginConfig {
        name: "missing".into(),
        command: vec!["/nonexistent/ox-plugin-binary".into()],
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };
    assert!(matches!(
        PluginClient::spawn(&missing, Arc::new(NoopHostCallback)).await,
        Err(PluginError::Spawn { .. })
    ));

    // RPC error response
    assert!(matches!(
        ScriptedPlugin::new(test_manifest("rpc-err"))
            .on_request("initialize", |_| {
                ScriptedReply::Error(RpcError::new(-32000, "boom"))
            })
            .connect()
            .await,
        Err(PluginError::Rpc { code: -32000, ref message }) if message == "boom"
    ));

    // Invalid JSON response
    assert!(matches!(
        ScriptedPlugin::new(test_manifest("bad-json"))
            .on_request("initialize", |_| ScriptedReply::Raw("not-json".into()))
            .connect()
            .await,
        Err(PluginError::Serialize(_))
    ));

    // Unexpected EOF
    assert!(matches!(
        ScriptedPlugin::new(test_manifest("eof"))
            .on_request("initialize", |_| ScriptedReply::Close)
            .connect()
            .await,
        Err(PluginError::Closed)
    ));

    // Protocol error: mismatched response id
    assert!(matches!(
        ScriptedPlugin::new(test_manifest("bad-id"))
            .on_request("initialize", |_| {
                ScriptedReply::Raw(r#"{"jsonrpc":"2.0","id":99,"result":{}}"#.into())
            })
            .connect()
            .await,
        Err(PluginError::Protocol(_))
    ));

    // Timeout
    assert!(matches!(
        ScriptedPlugin::new(test_manifest("timeout"))
            .with_timeout(Duration::from_millis(100))
            .on_request("initialize", |_| ScriptedReply::Hang)
            .connect()
            .await,
        Err(PluginError::Timeout(100))
    ));
}

#[tokio::test]
async fn timeout_poisons_transport_for_subsequent_requests() {
    let client = ScriptedPlugin::new(test_manifest("slow"))
        .with_timeout(Duration::from_millis(100))
        .on_request("tool/call", |_| ScriptedReply::Hang)
        .connect()
        .await
        .unwrap();

    assert!(matches!(
        client.call_tool("hang", json!({})).await,
        Err(PluginError::Timeout(100))
    ));
    assert!(matches!(
        client.call_tool("after_timeout", json!({})).await,
        Err(PluginError::Closed)
    ));
}

#[tokio::test]
async fn opaque_plugin_config_serialization_and_initialize_forwarding() {
    let bare = PluginConfig {
        name: "bare".into(),
        command: vec!["sh".into()],
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };
    assert_eq!(bare.config, Value::Null);
    let serialized_bare = serde_json::to_value(&bare).unwrap();
    assert!(serialized_bare.get("config").is_none());

    let captured_empty = Arc::new(StdMutex::new(None));
    let captured_empty_ref = Arc::clone(&captured_empty);
    let empty_client = ScriptedPlugin::new(test_manifest("bare"))
        .on_request("initialize", move |params| {
            *captured_empty_ref.lock().unwrap() = Some(params);
            ScriptedReply::Result(serde_json::to_value(test_manifest("bare")).unwrap())
        })
        .connect()
        .await
        .unwrap();
    assert!(format!("{empty_client:?}").contains("PluginClient"));
    assert_eq!(
        captured_empty.lock().unwrap().as_ref().unwrap()["config"],
        json!({})
    );

    let custom_config = json!({
        "endpoint": "https://example.com",
        "retries": 2,
        "nested": { "flag": true },
    });
    let captured_custom = Arc::new(StdMutex::new(None));
    let captured_custom_ref = Arc::clone(&captured_custom);
    let _client = ScriptedPlugin::new(test_manifest("cfg"))
        .with_config(custom_config.clone())
        .on_request("initialize", move |params| {
            *captured_custom_ref.lock().unwrap() = Some(params);
            ScriptedReply::Result(serde_json::to_value(test_manifest("cfg")).unwrap())
        })
        .connect()
        .await
        .unwrap();
    assert_eq!(
        captured_custom.lock().unwrap().as_ref().unwrap()["config"],
        custom_config
    );
}

#[test]
fn manifest_hooks_default_and_subscription_matcher() {
    let minimal: PluginManifest =
        serde_json::from_value(json!({ "name": "minimal", "version": "0.1.0" })).unwrap();
    assert_eq!(minimal.hooks, Vec::new());
    assert_eq!(minimal.prompt_sections, Vec::new());
    let minimal_json = serde_json::to_value(&minimal).unwrap();
    assert!(minimal_json.get("hooks").is_none());
    assert!(minimal_json.get("prompt_sections").is_none());

    let with_hooks: PluginManifest = serde_json::from_value(json!({
        "name": "guard",
        "version": "0.1.0",
        "hooks": [
            { "event": "PreToolUse", "matcher": "mcp__*", "on_error": "block" },
            { "event": "Stop" },
        ],
    }))
    .unwrap();
    assert_eq!(with_hooks.hooks.len(), 2);
    assert_eq!(with_hooks.hooks[0].on_error, HookErrorPolicy::Block);
    assert_eq!(with_hooks.hooks[1].on_error, HookErrorPolicy::Allow);

    let sub = &with_hooks.hooks[0];
    let cases = [
        (HookEvent::PreToolUse, Some("mcp__github__list"), true),
        (HookEvent::PreToolUse, Some("bash"), false),
        (HookEvent::PreToolUse, None, false),
        (HookEvent::PostToolUse, Some("mcp__github__list"), false),
    ];
    for (event, tool_name, expected) in cases {
        assert_eq!(
            sub.matches(event, tool_name),
            expected,
            "event={event:?} tool_name={tool_name:?}"
        );
    }
}

#[tokio::test]
async fn prompt_sections_dynamic_fallback_and_error_propagation() {
    let mut dynamic_manifest = test_manifest("dyn");
    dynamic_manifest
        .prompt_sections
        .push(PromptSection::new("static", "ignored"));
    let dynamic_client = ScriptedPlugin::new(dynamic_manifest)
        .on_request("prompt/sections", |params| {
            if params.get("cwd").and_then(Value::as_str) == Some("/workspace/demo") {
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "plugin_dynamic", "content": "Dynamic body." }],
                }))
            } else {
                ScriptedReply::Error(RpcError::invalid_params("missing cwd"))
            }
        })
        .connect()
        .await
        .unwrap();

    let params = PromptSectionsParams {
        cwd: Some(PathBuf::from("/workspace/demo")),
    };
    let sections = dynamic_client.prompt_sections(&params).await.unwrap();
    assert_eq!(
        sections,
        vec![PromptSection::new("plugin_dynamic", "Dynamic body.")]
    );

    let mut fallback_manifest = test_manifest("stat");
    fallback_manifest
        .prompt_sections
        .push(PromptSection::new("plugin_static", "Static body."));
    let fallback_client = ScriptedPlugin::new(fallback_manifest)
        .connect()
        .await
        .unwrap();
    let fallback_sections = fallback_client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .unwrap();
    assert_eq!(
        fallback_sections,
        vec![PromptSection::new("plugin_static", "Static body.")]
    );

    let err_client = ScriptedPlugin::new(test_manifest("err"))
        .on_request("prompt/sections", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal error"))
        })
        .connect()
        .await
        .unwrap();
    let err = err_client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
}

#[test]
fn host_request_parse_handles_all_methods_unknown_and_invalid_params() {
    let valid_cases = [
        (
            HOST_METHOD_LOG,
            json!({ "level": "warn", "message": "disk low", "target": "storage" }),
            HostRequest::Log(HostLogParams {
                level: HostLogLevel::Warn,
                message: "disk low".into(),
                target: Some("storage".into()),
            }),
        ),
        (
            HOST_METHOD_ASK_PERMISSION,
            json!({ "tool_name": "bash", "arguments": { "cmd": "ls" }, "reason": "inspect" }),
            HostRequest::AskPermission(HostAskPermissionParams {
                tool_name: "bash".into(),
                arguments: json!({ "cmd": "ls" }),
                reason: Some("inspect".into()),
            }),
        ),
        (
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "read", "arguments": { "path": "README.md" } }),
            HostRequest::InvokeTool(HostInvokeToolParams {
                name: "read".into(),
                arguments: json!({ "path": "README.md" }),
            }),
        ),
        (
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "summarize", "system": "be brief", "max_tokens": 64 }),
            HostRequest::Complete(HostCompleteParams {
                prompt: "summarize".into(),
                system: Some("be brief".into()),
                max_tokens: Some(64),
            }),
        ),
    ];
    for (method, params, expected) in valid_cases {
        assert_eq!(
            HostRequest::parse(method, params).unwrap(),
            Some(expected),
            "method `{method}`"
        );
    }

    assert_eq!(
        HostRequest::parse("ui/confirm", json!({ "prompt": "ok?" })).unwrap(),
        None
    );

    for method in [
        HOST_METHOD_LOG,
        HOST_METHOD_ASK_PERMISSION,
        HOST_METHOD_INVOKE_TOOL,
        HOST_METHOD_COMPLETE,
    ] {
        let err = HostRequest::parse(method, json!({})).unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS, "method `{method}`");
        assert!(err.message.contains(method), "method `{method}`");
    }
}

struct StandardizedCallback {
    notifications: StdMutex<Vec<HostLogParams>>,
    permission_requests: StdMutex<Vec<HostAskPermissionParams>>,
}

impl StandardizedCallback {
    fn new() -> Self {
        Self {
            notifications: StdMutex::new(Vec::new()),
            permission_requests: StdMutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl HostCallback for StandardizedCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::AskPermission(req)) => {
                self.permission_requests.lock().unwrap().push(req);
                let reply = HostAskPermissionResult {
                    decision: PermissionDecision::Allow,
                    reason: Some("approved by test host".into()),
                };
                Ok(serde_json::to_value(reply).unwrap())
            }

            _ => Err(RpcError::method_not_found(method)),
        }
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        if let Ok(Some(HostRequest::Log(log))) = HostRequest::parse(method, params) {
            self.notifications.lock().unwrap().push(log);
        }
    }
}

#[tokio::test]
async fn bidirectional_host_log_notification_and_ask_permission_request() {
    let callback = Arc::new(StandardizedCallback::new());
    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(5),
        callback.clone(),
        |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("std-cb")).unwrap(),
            )
            .await;

            let call = peer.read_message().await.unwrap();
            peer.notify_host(
                HOST_METHOD_LOG,
                json!({ "level": "info", "message": "starting check" }),
            )
            .await;
            let perm_reply = peer
                .call_host(
                    "perm-1",
                    HOST_METHOD_ASK_PERMISSION,
                    json!({ "tool_name": "bash", "arguments": { "command": "ls" } }),
                )
                .await;
            if perm_reply["result"]["decision"] == "allow" {
                peer.respond_ok(
                    &call["id"],
                    json!({ "content": "allowed", "is_error": false }),
                )
                .await;
            } else {
                peer.respond_ok(
                    &call["id"],
                    json!({ "content": "denied", "is_error": true }),
                )
                .await;
            }
        },
    )
    .await
    .unwrap();

    let out = client.call_tool("check", json!({})).await.unwrap();
    assert_eq!(out, ToolOutput::ok("allowed"));

    let logs = callback.notifications.lock().unwrap();
    assert_eq!(
        *logs,
        vec![HostLogParams {
            level: HostLogLevel::Info,
            message: "starting check".into(),
            target: None,
        }]
    );

    let perms = callback.permission_requests.lock().unwrap();
    assert_eq!(
        *perms,
        vec![HostAskPermissionParams {
            tool_name: "bash".into(),
            arguments: json!({ "command": "ls" }),
            reason: None,
        }]
    );
}

#[test]
fn plugin_hints_and_emit_hint_params_round_trip() {
    assert_eq!(HOST_METHOD_EMIT_HINT, "host/emit_hint");

    let mut manifest = test_manifest("hint-plugin");
    let empty_json = serde_json::to_value(&manifest).unwrap();
    assert!(empty_json.get("hints").is_none());

    manifest.hints.push(PluginHint {
        id: "hint.demo".into(),
        text: "Use /demo to run the demo".into(),
        priority: 15,
    });
    let encoded = serde_json::to_string(&manifest).unwrap();
    let decoded: PluginManifest = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.hints, manifest.hints);

    let params: PluginHint = serde_json::from_value(json!({
        "id": "hint.dynamic",
        "text": "Dynamic plugin tip",
    }))
    .unwrap();
    assert_eq!(params.id, "hint.dynamic");
    assert_eq!(params.text, "Dynamic plugin tip");
    assert_eq!(params.priority, 0);

    let parsed = HostRequest::parse(
        HOST_METHOD_EMIT_HINT,
        json!({
            "id": "hint.dynamic",
            "text": "Dynamic plugin tip",
            "priority": 42,
        }),
    )
    .unwrap();
    assert_eq!(
        parsed,
        Some(HostRequest::EmitHint(PluginHint {
            id: "hint.dynamic".into(),
            text: "Dynamic plugin tip".into(),
            priority: 42,
        }))
    );
}

#[tokio::test]
async fn compaction_rpc_and_find_compactor() {
    let mut compactor_manifest = test_manifest("compactor");
    compactor_manifest.compaction = true;
    let plain_manifest = test_manifest("plain");

    let plain = Arc::new(ScriptedPlugin::new(plain_manifest).connect().await.unwrap());
    let compactor = Arc::new(
        ScriptedPlugin::new(compactor_manifest)
            .on_request("compaction/compact", |params| {
                assert_eq!(params["trigger"], "manual");
                assert_eq!(params["model"], "mock-model");
                assert_eq!(params["focus"], "keep errors");
                ScriptedReply::Result(json!({ "summary": "## Goal\nPlugin summary" }))
            })
            .connect()
            .await
            .unwrap(),
    );

    let manager = PluginManager::from_clients(vec![plain, compactor]);
    let found = manager.find_compactor().expect("compactor plugin");
    assert_eq!(found.manifest().name, "compactor");

    let result = found
        .compact(&CompactionRpcParams {
            messages: vec![Message::user("hello")],
            previous_summary: None,
            focus: Some("keep errors".into()),
            hook_guidance: None,
            trigger: "manual".into(),
            model: "mock-model".into(),
        })
        .await
        .unwrap();
    assert_eq!(result.summary, "## Goal\nPlugin summary");
}
