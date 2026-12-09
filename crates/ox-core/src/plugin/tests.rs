use std::path::PathBuf;
use std::sync::Mutex as StdMutex;

use tempfile::tempdir;

use super::*;
use crate::hooks::PermissionDecision;
use crate::message::Message;
use crate::test_support::{ScriptedPlugin, ScriptedReply, test_manifest};

#[test]
fn plugin_config_omits_null_config_when_serialized() {
    let bare = PluginConfig {
        name: "bare".into(),
        command: vec!["sh".into()],
        enabled: None,
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    assert_eq!(bare.config, Value::Null);
    let serialized = serde_json::to_value(&bare).unwrap();
    assert!(serialized.get("config").is_none());
}

#[tokio::test]
async fn initialize_forwards_empty_object_for_null_plugin_config() {
    let captured = Arc::new(StdMutex::new(None));
    let captured_ref = Arc::clone(&captured);

    let client = ScriptedPlugin::new(test_manifest("bare"))
        .on_request("initialize", move |params| {
            *captured_ref.lock().unwrap() = Some(params);
            ScriptedReply::Result(serde_json::to_value(test_manifest("bare")).unwrap())
        })
        .connect()
        .await
        .unwrap();

    assert!(format!("{client:?}").contains("PluginClient"));
    assert_eq!(
        captured.lock().unwrap().as_ref().unwrap()["config"],
        json!({})
    );
}

#[tokio::test]
async fn initialize_forwards_opaque_plugin_config() {
    let custom_config = json!({
        "endpoint": "https://example.com",
        "retries": 2,
        "nested": { "flag": true },
    });
    let captured = Arc::new(StdMutex::new(None));
    let captured_ref = Arc::clone(&captured);

    let _client = ScriptedPlugin::new(test_manifest("cfg"))
        .with_config(custom_config.clone())
        .on_request("initialize", move |params| {
            *captured_ref.lock().unwrap() = Some(params);
            ScriptedReply::Result(serde_json::to_value(test_manifest("cfg")).unwrap())
        })
        .connect()
        .await
        .unwrap();

    assert_eq!(
        captured.lock().unwrap().as_ref().unwrap()["config"],
        custom_config
    );
}

#[tokio::test]
async fn plugin_tool_registers_and_executes_via_tool_registry() {
    let mut manifest = test_manifest("tools");
    manifest.tools.push(ToolDefinition {
        name: "greet".into(),
        description: "Greet user".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        display_arg: None,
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
async fn plugin_call_tool_decodes_and_clamps_display_payload() {
    let mut manifest = test_manifest("display-tools");
    manifest.tools.push(ToolDefinition {
        name: "inspect".into(),
        description: "Inspect target".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        display_arg: Some("target".into()),
    });

    let oversized_lines = (0..crate::tools::MAX_DISPLAY_LINES + 25)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let client = ScriptedPlugin::new(manifest)
        .on_request("tool/call", move |_| {
            ScriptedReply::Result(json!({
                "content": "raw model text",
                "is_error": false,
                "display": {
                    "summary": "  target\nname\t",
                    "preview": "225 lines",
                    "blocks": [{
                        "type": "text",
                        "title": "  stdout\n",
                        "content": oversized_lines,
                    }],
                },
            }))
        })
        .connect()
        .await
        .unwrap();

    assert_eq!(
        client.manifest().tools[0].display_arg.as_deref(),
        Some("target")
    );

    let out = client
        .call_tool("inspect", json!({ "target": "demo" }))
        .await
        .unwrap();
    assert_eq!(out.content, "raw model text");
    assert!(!out.is_error);
    let display = out.display.expect("plugin display should be decoded");
    assert_eq!(display.summary.as_deref(), Some("target name"));
    assert_eq!(display.preview.as_deref(), Some("225 lines"));
    match &display.blocks[0] {
        DisplayBlock::Text {
            title,
            content,
            is_error,
            truncated,
        } => {
            assert_eq!(title.as_deref(), Some("stdout"));
            assert_eq!(content.lines().count(), crate::tools::MAX_DISPLAY_LINES);
            assert!(!*is_error);
            assert!(*truncated);
        }
        other => panic!("expected Text block, got {other:?}"),
    }
}

#[tokio::test]
async fn list_commands_and_invoke_command_use_dynamic_rpc() {
    let mut manifest = test_manifest("prompts");
    manifest.commands.push(PluginCommand {
        name: "srv:old".into(),
        description: "Old".into(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let client = ScriptedPlugin::new(manifest)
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
}

#[tokio::test]
async fn list_commands_falls_back_to_manifest_on_method_not_found() {
    let mut manifest = test_manifest("static");
    manifest.commands.push(PluginCommand {
        name: "hello".into(),
        description: "Say hello".into(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let client = ScriptedPlugin::new(manifest).connect().await.unwrap();

    let cmds = client.list_commands().await.unwrap();

    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].name, "hello");
}

#[tokio::test]
async fn list_commands_propagates_non_method_not_found_rpc_error() {
    let mut manifest = test_manifest("broken");
    manifest.commands.push(PluginCommand {
        name: "hello".into(),
        description: "Say hello".into(),
        default_keybinding: None,
        arguments: Vec::new(),
    });
    let client = ScriptedPlugin::new(manifest)
        .on_request("command/list", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal failure"))
        })
        .connect()
        .await
        .unwrap();

    let err = client.list_commands().await.unwrap_err();

    assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
}

#[tokio::test]
async fn prompt_sections_returns_dynamic_rpc_sections() {
    let mut manifest = test_manifest("dyn");
    manifest
        .prompt_sections
        .push(PromptSection::new("static", "ignored"));
    let client = ScriptedPlugin::new(manifest)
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

    let sections = client.prompt_sections(&params).await.unwrap();

    assert_eq!(
        sections,
        vec![PromptSection::new("plugin_dynamic", "Dynamic body.")]
    );
}

#[tokio::test]
async fn prompt_sections_falls_back_to_manifest_on_method_not_found() {
    let mut manifest = test_manifest("stat");
    manifest
        .prompt_sections
        .push(PromptSection::new("plugin_static", "Static body."));
    let client = ScriptedPlugin::new(manifest).connect().await.unwrap();

    let sections = client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .unwrap();

    assert_eq!(
        sections,
        vec![PromptSection::new("plugin_static", "Static body.")]
    );
}

#[tokio::test]
async fn prompt_sections_propagates_non_method_not_found_rpc_error() {
    let client = ScriptedPlugin::new(test_manifest("err"))
        .on_request("prompt/sections", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal error"))
        })
        .connect()
        .await
        .unwrap();

    let err = client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .unwrap_err();

    assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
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
                assert_eq!(params["cwd"], "/workspace");
                assert_eq!(params["active_skills"], "<active-skills>\n</active-skills>");
                assert!(params.get("prompt_file").is_none());
                assert!(params.get("prompt_override").is_none());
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
            cwd: Some(PathBuf::from("/workspace")),
            prompt_file: None,
            prompt_override: None,
            active_skills: Some("<active-skills>\n</active-skills>".into()),
        })
        .await
        .unwrap();
    assert_eq!(result.summary, "## Goal\nPlugin summary");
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

#[tokio::test]
async fn spawn_rejects_empty_command() {
    let empty = PluginConfig {
        name: "empty".into(),
        command: Vec::new(),
        enabled: None,
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    assert!(matches!(
        PluginClient::spawn(&empty, Arc::new(NoopHostCallback)).await,
        Err(PluginError::EmptyCommand)
    ));
}

#[tokio::test]
async fn spawn_returns_error_for_missing_binary() {
    let missing = PluginConfig {
        name: "missing".into(),
        command: vec!["/nonexistent/ox-plugin-binary".into()],
        enabled: None,
        timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    assert!(matches!(
        PluginClient::spawn(&missing, Arc::new(NoopHostCallback)).await,
        Err(PluginError::Spawn { .. })
    ));
}

#[tokio::test]
async fn connect_reports_initialize_errors() {
    type ErrorPredicate = fn(&PluginError) -> bool;

    let cases: [(&str, ScriptedReply, ErrorPredicate); 5] = [
        (
            "rpc-err",
            ScriptedReply::Error(RpcError::new(-32000, "boom")),
            |err| matches!(err, PluginError::Rpc { code: -32000, message } if message == "boom"),
        ),
        ("bad-json", ScriptedReply::Raw("not-json".into()), |err| {
            matches!(err, PluginError::Serialize(_))
        }),
        ("eof", ScriptedReply::Close, |err| {
            matches!(err, PluginError::Closed)
        }),
        (
            "bad-id",
            ScriptedReply::Raw(r#"{"jsonrpc":"2.0","id":99,"result":{}}"#.into()),
            |err| matches!(err, PluginError::Protocol(_)),
        ),
        ("timeout", ScriptedReply::Hang, |err| {
            matches!(err, PluginError::Timeout(100))
        }),
    ];

    for (name, reply, matches_err) in cases {
        let err = ScriptedPlugin::new(test_manifest(name))
            .with_timeout(Duration::from_millis(100))
            .on_request("initialize", move |_| reply.clone())
            .connect()
            .await
            .expect_err(name);
        assert!(matches_err(&err), "case `{name}` got unexpected {err:?}");
    }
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

#[test]
fn resolve_plugin_binary_in_prefers_exe_dir_skips_relative_path_and_checks_exec_bit() {
    use std::os::unix::fs::PermissionsExt as _;

    let exe_dir = tempfile::tempdir().expect("exe dir");
    let path_dir = tempfile::tempdir().expect("path dir");

    let write_bin = |dir: &std::path::Path, name: &str, mode: u32| {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        path
    };

    let sibling = write_bin(exe_dir.path(), "ox-plugin-demo", 0o755);
    _ = write_bin(path_dir.path(), "ox-plugin-demo", 0o755);
    let from_path = write_bin(path_dir.path(), "ox-plugin-other", 0o755);
    let non_exec = write_bin(exe_dir.path(), "ox-plugin-plain", 0o644);

    assert!(is_executable_file(&sibling));
    assert!(!is_executable_file(&non_exec));
    assert!(!is_executable_file(exe_dir.path()));
    assert!(!is_executable_file(&exe_dir.path().join("missing")));

    let mixed_path = std::env::join_paths([
        std::path::Path::new(""),
        std::path::Path::new("."),
        path_dir.path(),
    ])
    .expect("join PATH");

    assert_eq!(
        resolve_plugin_binary_in("ox-plugin-demo", Some(exe_dir.path()), Some(&mixed_path)),
        Some(sibling)
    );
    assert_eq!(
        resolve_plugin_binary_in("ox-plugin-other", Some(exe_dir.path()), Some(&mixed_path)),
        Some(from_path)
    );
    assert_eq!(
        resolve_plugin_binary_in("ox-plugin-plain", Some(exe_dir.path()), Some(&mixed_path)),
        None
    );
    assert_eq!(
        resolve_plugin_binary_in("ox-plugin-other", None, None),
        None
    );
    assert_eq!(
        resolve_plugin_binary("ox-plugin-definitely-nonexistent-xyz"),
        None
    );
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
