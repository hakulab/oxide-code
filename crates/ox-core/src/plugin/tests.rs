use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Mutex as StdMutex, OnceLock};

use futures_util::StreamExt as _;
use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
use ox_sys::process::{is_pid_alive, wait_for_pid_file};
use tempfile::tempdir;
use tokio::sync::Notify;

use super::*;
use crate::agent::{AgentEvent, RunOptions};
use crate::hooks::PermissionDecision;
use crate::message::{Message, ToolSpec};
use crate::permissions::SessionMode;
use crate::test_support::{
    AgentTestBuilder, RestartPluginFixture, ScriptedPlugin, ScriptedReply, ScriptedWire,
    TEST_MODEL, TEST_PROVIDER, fixture_script, test_manifest, text_turn, tool_call_turn,
};
use crate::tools::{Tool as _, ToolContext, ToolError, ToolRegistry};

#[tokio::test]
async fn initialize_forwards_plugin_config() {
    let custom_config = json!({
        "endpoint": "https://example.com",
        "retries": 2,
        "nested": { "flag": true },
    });
    let cases = [
        (
            "null defaults to empty object",
            "bare",
            Value::Null,
            json!({}),
        ),
        (
            "opaque json forwarded verbatim",
            "cfg",
            custom_config.clone(),
            custom_config,
        ),
    ];

    for (label, name, input_config, expected_config) in cases {
        let captured = Arc::new(StdMutex::new(None));
        let captured_ref = Arc::clone(&captured);

        let client = ScriptedPlugin::new(test_manifest(name))
            .with_config(input_config)
            .on_request("initialize", move |params| {
                *captured_ref.lock().unwrap() = Some(params);
                ScriptedReply::Result(serde_json::to_value(test_manifest(name)).unwrap())
            })
            .connect()
            .await
            .unwrap();

        assert!(
            format!("{client:?}").contains("PluginClient"),
            "case `{label}`"
        );
        assert_eq!(
            captured.lock().unwrap().as_ref().unwrap()["config"],
            expected_config,
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn plugin_tool_and_call_tool_forward_and_omit_caller_metadata() {
    let seen_params = Arc::new(StdMutex::new(Vec::new()));
    let seen_params_ref = Arc::clone(&seen_params);

    let mut manifest = test_manifest("meta-tools");
    manifest.tools.push(ToolDefinition {
        name: "probe".into(),
        description: "Record tool/call params".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        read_only: false,
        parallel_safe: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: None,
    });
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("tool/call", move |params| {
                seen_params_ref.lock().unwrap().push(params);
                ScriptedReply::Result(json!({ "content": "ok" }))
            })
            .connect()
            .await
            .unwrap(),
    );

    let mut registry = ToolRegistry::new();
    register_plugin_tools(&mut registry, &client);

    for (ctx, case) in [
        (
            ToolContext::new("/workspace")
                .with_session_id("session-1")
                .with_agent_id("root")
                .with_trusted(true),
            "tool_with_meta",
        ),
        (
            ToolContext::new("/workspace").with_trusted(false),
            "tool_untrusted",
        ),
        (ToolContext::new("/workspace"), "tool_without_meta"),
    ] {
        let out = registry
            .execute(&ctx, "probe", json!({ "case": case }))
            .await
            .unwrap_or_else(|e| panic!("case `{case}`: {e:?}"));
        assert_eq!(out, ToolOutput::ok("ok"), "case `{case}`");
    }

    for (options, case) in [
        (
            ToolCallOptions::default()
                .with_session_id("session-2")
                .with_agent_id("subagent-7")
                .with_trusted(true),
            "direct_with_meta",
        ),
        (
            ToolCallOptions::default()
                .with_cwd(Path::new("/workspace"))
                .with_trusted(false),
            "direct_untrusted",
        ),
        (ToolCallOptions::default(), "direct_without_meta"),
    ] {
        let out = client
            .call_tool("probe", json!({ "case": case }), options)
            .await
            .unwrap_or_else(|e| panic!("case `{case}`: {e:?}"));
        assert_eq!(out, ToolOutput::ok("ok"), "case `{case}`");
    }

    assert_eq!(
        *seen_params.lock().unwrap(),
        vec![
            json!({
                "agent_id": "root", "arguments": { "case": "tool_with_meta" },
                "cwd": "/workspace", "name": "probe", "session_id": "session-1", "trusted": true,
            }),
            json!({
                "arguments": { "case": "tool_untrusted" }, "cwd": "/workspace",
                "name": "probe", "trusted": false,
            }),
            json!({ "arguments": { "case": "tool_without_meta" }, "cwd": "/workspace", "name": "probe" }),
            json!({
                "agent_id": "subagent-7", "arguments": { "case": "direct_with_meta" },
                "name": "probe", "session_id": "session-2", "trusted": true,
            }),
            json!({
                "arguments": { "case": "direct_untrusted" }, "cwd": "/workspace",
                "name": "probe", "trusted": false,
            }),
            json!({ "arguments": { "case": "direct_without_meta" }, "name": "probe" }),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn unbounded_rpc_timeout_allows_slow_tool_call_and_respects_cancel() {
    let call_started = Arc::new(Notify::new());
    let call_started_peer = Arc::clone(&call_started);
    let cancel_seen = Arc::new(Notify::new());
    let cancel_seen_peer = Arc::clone(&cancel_seen);

    let client = ScriptedPlugin::from_peer(
        Value::Null,
        None,
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("unbounded")).unwrap(),
            )
            .await;

            // Slow tool call sleeping past DEFAULT_PLUGIN_TIMEOUT_MS completes without timing out.
            let slow = peer.read_message().await.unwrap();
            assert_eq!(slow["method"], "tool/call");
            tokio::time::sleep(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS + 1_000)).await;
            peer.respond_ok(&slow["id"], json!({ "content": "slow-done" }))
                .await;

            // Unbounded tool call must still honor CancellationToken via $/cancelRequest.
            let cancellable = peer.read_message().await.unwrap();
            let cancel_id = cancellable["id"].clone();
            call_started_peer.notify_one();

            let cancel = peer.read_message().await.unwrap();
            assert_eq!(cancel["method"], CANCEL_REQUEST_METHOD);
            assert_eq!(cancel["params"]["id"], cancel_id);
            cancel_seen_peer.notify_one();
        },
    )
    .await
    .unwrap();

    let out = client
        .call_tool("slow_op", json!({}), ToolCallOptions::default())
        .await
        .unwrap();
    assert_eq!(out, ToolOutput::ok("slow-done"));

    let token = CancellationToken::new();
    let cancel_trigger = token.clone();
    tokio::spawn(async move {
        call_started.notified().await;
        cancel_trigger.cancel();
    });

    let err = client
        .call_tool(
            "cancellable_op",
            json!({}),
            ToolCallOptions::default().with_cancel(&token),
        )
        .await
        .expect_err("unbounded tool call should still honor cancellation");
    assert!(matches!(err, PluginError::Cancelled));

    tokio::time::timeout(Duration::from_secs(2), cancel_seen.notified())
        .await
        .expect("peer should receive $/cancelRequest");
}

#[tokio::test]
async fn shutdown_succeeds_when_peer_closes_without_replying() {
    let client = ScriptedPlugin::new(test_manifest("close-shutdown"))
        .on_request("shutdown", |_| ScriptedReply::Close)
        .connect()
        .await
        .unwrap();

    client
        .shutdown()
        .await
        .expect("shutdown should treat peer close as already shut down");
}

#[tokio::test]
async fn shutdown_succeeds_when_peer_stdin_breaks_before_reply() {
    let reader_dropped = Arc::new(Notify::new());
    let reader_dropped_ref = Arc::clone(&reader_dropped);
    let keep_stdout_open = Arc::new(Notify::new());
    let keep_stdout_ref = Arc::clone(&keep_stdout_open);

    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Some(Duration::from_secs(2)),
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            let init = peer.read_message().await.expect("read initialize");
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("broken-pipe-shutdown"))
                    .expect("serialize manifest"),
            )
            .await;
            let (reader, writer) = peer.into_parts();
            drop(reader);
            reader_dropped_ref.notify_one();
            keep_stdout_ref.notified().await;
            drop(writer);
        },
    )
    .await
    .expect("initialize client");

    reader_dropped.notified().await;
    client
        .shutdown()
        .await
        .expect("shutdown should treat broken pipe as already shut down");
    keep_stdout_open.notify_one();
}

#[tokio::test]
async fn shutdown_times_out_when_plugin_hangs() {
    let client = ScriptedPlugin::new(test_manifest("hang-shutdown"))
        .with_timeout(Duration::from_millis(100))
        .on_request("shutdown", |_| ScriptedReply::Hang)
        .connect()
        .await
        .unwrap();
    let shutdown_err = client
        .shutdown()
        .await
        .expect_err("hanging shutdown must time out");
    assert!(
        matches!(shutdown_err, PluginError::Timeout(100)),
        "unexpected shutdown error: {shutdown_err:?}"
    );
}

#[tokio::test]
async fn plugin_call_tool_decodes_and_clamps_display_payload() {
    let mut manifest = test_manifest("display-tools");
    manifest.tools.push(ToolDefinition {
        name: "inspect".into(),
        description: "Inspect target".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        read_only: false,
        parallel_safe: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("target".into()),
    });

    let expected_display = json!({
        "summary": "  target\nname\t",
        "preview": "225 lines",
        "blocks": [{
            "type": "text",
            "title": "  stdout\n",
            "content": "row 0\nrow 1",
        }],
    });
    let reply_display = expected_display.clone();

    let client = ScriptedPlugin::new(manifest)
        .on_request("tool/call", move |_| {
            ScriptedReply::Result(json!({
                "content": "raw model text",
                "is_error": false,
                "display": reply_display,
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
        .call_tool(
            "inspect",
            json!({ "target": "demo" }),
            ToolCallOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "raw model text");
    assert!(!out.is_error);
    assert_eq!(out.display, Some(expected_display));
}

#[tokio::test]
async fn list_commands_and_invoke_command_use_dynamic_rpc() {
    let seen_trusted = Arc::new(StdMutex::new(Vec::new()));
    let seen_trusted_ref = Arc::clone(&seen_trusted);

    let mut manifest = test_manifest("prompts");
    manifest.commands.push(PluginCommand {
        name: "srv:old".into(),
        description: "Old".into(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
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
        .on_request("command/invoke", move |params| {
            assert_eq!(params["name"], json!("srv:review"));
            assert_eq!(params["args"], json!("42"));
            assert_eq!(params["context"]["model"], json!(TEST_MODEL));
            assert_eq!(params["context"]["session_id"], json!("session-1"));
            seen_trusted_ref
                .lock()
                .unwrap()
                .push(params.get("trusted").cloned());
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
        session_id: Some("session-1".into()),
        cwd: None,
        model: Some(TEST_MODEL.into()),
        provider: Some(TEST_PROVIDER.into()),
        session_context: None,
        render: None,
    };
    let expected = PluginCommandOutput {
        content: "Review PR #42".into(),
        description: Some("Review PR".into()),
        mode: PluginCommandOutputMode::Prompt,
        view: None,
        manifest: None,
        context_tags: Vec::new(),
    };
    for trusted in [None, Some(false), Some(true)] {
        let output = client
            .invoke_command("srv:review", "42", &ctx, trusted)
            .await
            .unwrap();
        assert_eq!(output, expected, "trusted={trusted:?}");
    }
    assert_eq!(
        *seen_trusted.lock().unwrap(),
        vec![None, Some(json!(false)), Some(json!(true))]
    );
}

#[tokio::test]
async fn invoke_command_updates_cached_manifest_when_output_carries_manifest() {
    let mut refreshed = test_manifest("mcp");
    refreshed.tools.push(ToolDefinition {
        name: "remote__ping".into(),
        description: "Ping remote".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        read_only: true,
        parallel_safe: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: None,
    });
    let expected_manifest = refreshed.clone();

    let client = ScriptedPlugin::new(test_manifest("mcp"))
        .on_request("command/invoke", move |_params| {
            let manifest = refreshed.clone();
            ScriptedReply::Result(json!({
                "content": "Reconnected MCP server `remote`: ready (1 tool).",
                "mode": "markdown",
                "manifest": manifest,
            }))
        })
        .connect()
        .await
        .unwrap();

    assert_eq!(client.manifest().tools.len(), 0);

    let output = client
        .invoke_command(
            "mcp",
            "reconnect remote",
            &PluginCommandContext::default(),
            None,
        )
        .await
        .expect("invoke_command succeeds");
    assert_eq!(output.manifest.as_ref(), Some(&expected_manifest));
    assert_eq!(client.manifest().tools.len(), 1);
    assert_eq!(client.manifest().tools[0].name, "remote__ping");
}

#[tokio::test]
async fn manifest_refresh_renegotiates_protocol_and_rejects_incompatible_version() {
    let mut refreshed_ok = test_manifest("mcp");
    refreshed_ok.capabilities.cancellation = true;
    refreshed_ok.capabilities.service_restart = true;

    let mut refreshed_bad = test_manifest("mcp");
    refreshed_bad.protocol_version = Some(999);

    let client = ScriptedPlugin::new(test_manifest("mcp"))
        .on_request("command/invoke", move |params| {
            let arg = params["args"].as_str().unwrap_or_default();
            let manifest = if arg == "bad" {
                refreshed_bad.clone()
            } else {
                refreshed_ok.clone()
            };
            ScriptedReply::Result(json!({
                "content": "ok",
                "mode": "markdown",
                "manifest": manifest,
            }))
        })
        .connect()
        .await
        .unwrap();

    assert!(!client.negotiated_protocol().capabilities.cancellation);

    _ = client
        .invoke_command("mcp", "good", &PluginCommandContext::default(), None)
        .await
        .expect("compatible manifest refresh should succeed");
    assert!(client.negotiated_protocol().capabilities.cancellation);
    assert!(client.negotiated_protocol().capabilities.service_restart);

    let err = client
        .invoke_command("mcp", "bad", &PluginCommandContext::default(), None)
        .await
        .expect_err("incompatible protocol version must fail");
    assert!(matches!(err, PluginError::IncompatibleProtocol(_)));
    assert_eq!(client.manifest().protocol_version, Some(PROTOCOL_VERSION));
    assert!(client.negotiated_protocol().capabilities.cancellation);
}

#[tokio::test]
async fn invoke_command_forwards_session_context_render_and_opaque_view() {
    let expected_view = json!({
        "title": "Usage Stats",
        "tabs": [{
            "id": "overview",
            "label": "Overview",
            "lines": ["hello \x1b[1m world\x1b[0m"],
        }],
    });
    let reply_view = expected_view.clone();
    let client = ScriptedPlugin::new(test_manifest("stats"))
        .on_request("command/invoke", move |params| {
            assert_eq!(
                params["context"]["session_context"]["model"],
                json!(TEST_MODEL)
            );
            assert_eq!(
                params["context"]["session_context"]["latest_context_tokens"],
                json!(12_000)
            );
            assert_eq!(params["context"]["render"]["width"], json!(100));
            ScriptedReply::Result(json!({
                "content": "fallback markdown",
                "mode": "markdown",
                "view": reply_view,
            }))
        })
        .connect()
        .await
        .unwrap();

    let ctx = PluginCommandContext {
        session_context: Some(SessionContextSnapshot {
            model: TEST_MODEL.into(),
            latest_context_tokens: 12_000,
            ..SessionContextSnapshot::default()
        }),
        render: Some(json!({ "width": 100, "height": 24 })),
        ..PluginCommandContext::default()
    };
    let output = client
        .invoke_command("stats", "", &ctx, None)
        .await
        .unwrap();
    assert_eq!(output.view, Some(expected_view));
}

#[tokio::test]
async fn list_commands_falls_back_on_method_not_found_and_propagates_other_rpc_errors() {
    let mut static_manifest = test_manifest("static");
    static_manifest.commands.push(PluginCommand {
        name: "hello".into(),
        description: "Say hello".into(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    let fallback_client = ScriptedPlugin::new(static_manifest.clone())
        .connect()
        .await
        .unwrap();

    let cmds = fallback_client.list_commands().await.unwrap();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].name, "hello");

    let failing_client = ScriptedPlugin::new(static_manifest)
        .on_request("command/list", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal failure"))
        })
        .connect()
        .await
        .unwrap();

    let err = failing_client.list_commands().await.unwrap_err();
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
            if params.get("cwd").and_then(Value::as_str) == Some("/workspace/demo")
                && params.get("trusted").and_then(Value::as_bool) == Some(true)
            {
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "plugin_dynamic", "content": "Dynamic body." }],
                }))
            } else {
                ScriptedReply::Error(RpcError::invalid_params("missing cwd or trusted"))
            }
        })
        .connect()
        .await
        .unwrap();
    let params = PromptSectionsParams {
        cwd: Some(PathBuf::from("/workspace/demo")),
        trusted: Some(true),
        pinned_context: Vec::new(),
    };

    let result = client.prompt_sections(&params).await.unwrap();

    assert_eq!(
        result.sections,
        vec![PromptSection::new("plugin_dynamic", "Dynamic body.")]
    );
    assert_eq!(result.context_tags, Vec::<String>::new());
}

#[tokio::test]
async fn prompt_sections_falls_back_on_method_not_found_and_propagates_other_rpc_errors() {
    let mut static_manifest = test_manifest("stat");
    static_manifest
        .prompt_sections
        .push(PromptSection::new("plugin_static", "Static body."));
    let fallback_client = ScriptedPlugin::new(static_manifest)
        .connect()
        .await
        .unwrap();

    let result = fallback_client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .unwrap();
    assert_eq!(
        result.sections,
        vec![PromptSection::new("plugin_static", "Static body.")]
    );
    assert_eq!(result.context_tags, Vec::<String>::new());

    let failing_client = ScriptedPlugin::new(test_manifest("err"))
        .on_request("prompt/sections", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal error"))
        })
        .connect()
        .await
        .unwrap();

    let err = failing_client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
}

#[tokio::test]
async fn refresh_dynamic_prompt_sections_returns_sections_when_enabled() {
    let mut manifest = test_manifest("dyn-refresh");
    manifest.capabilities.dynamic_prompt_sections = true;
    let client = ScriptedPlugin::new(manifest)
        .on_request("prompt/sections", |params| {
            if params.get("cwd").and_then(Value::as_str) == Some("/workspace/demo")
                && params.get("trusted").and_then(Value::as_bool) == Some(true)
            {
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "plugin_dynamic", "content": "Refreshed body." }],
                }))
            } else {
                ScriptedReply::Error(RpcError::invalid_params("missing cwd or trusted"))
            }
        })
        .connect()
        .await
        .unwrap();
    let params = PromptSectionsParams {
        cwd: Some(PathBuf::from("/workspace/demo")),
        trusted: Some(true),
        pinned_context: Vec::new(),
    };

    let sections = client.refresh_dynamic_prompt_sections(&params).await;

    assert_eq!(
        sections,
        Some(vec![PromptSection::new(
            "plugin_dynamic",
            "Refreshed body.",
        )])
    );
}

#[tokio::test]
async fn refresh_dynamic_prompt_sections_skips_rpc_when_capability_disabled() {
    let rpc_count = Arc::new(AtomicU64::new(0));
    let rpc_count_ref = Arc::clone(&rpc_count);
    let mut manifest = test_manifest("static-refresh");
    manifest.capabilities.dynamic_prompt_sections = false;
    let client = ScriptedPlugin::new(manifest)
        .on_request("prompt/sections", move |_| {
            rpc_count_ref.fetch_add(1, Ordering::Relaxed);
            ScriptedReply::Result(json!({
                "sections": [{ "name": "unexpected", "content": "should not be called" }],
            }))
        })
        .connect()
        .await
        .unwrap();

    let sections = client
        .refresh_dynamic_prompt_sections(&PromptSectionsParams::default())
        .await;

    assert_eq!(sections, None);
    assert_eq!(rpc_count.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn refresh_dynamic_prompt_sections_returns_none_on_rpc_error() {
    let rpc_count = Arc::new(AtomicU64::new(0));
    let rpc_count_ref = Arc::clone(&rpc_count);
    let mut manifest = test_manifest("err-refresh");
    manifest.capabilities.dynamic_prompt_sections = true;
    let client = ScriptedPlugin::new(manifest)
        .on_request("prompt/sections", move |_| {
            rpc_count_ref.fetch_add(1, Ordering::Relaxed);
            ScriptedReply::Error(RpcError::new(-32603, "internal error"))
        })
        .connect()
        .await
        .unwrap();

    let sections = client
        .refresh_dynamic_prompt_sections(&PromptSectionsParams::default())
        .await;

    assert_eq!(sections, None);
    assert_eq!(rpc_count.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn prompt_suggest_returns_suggestion_handles_method_not_found_and_propagates_errors() {
    let mut ok_manifest = test_manifest("suggest-ok");
    ok_manifest.capabilities.prompt_suggest = true;
    let ok_client = ScriptedPlugin::new(ok_manifest)
        .on_request(METHOD_PROMPT_SUGGEST, |params| {
            if params.get("draft").and_then(Value::as_str) == Some("cargo ")
                && params.get("cursor").and_then(Value::as_u64) == Some(6)
                && params.get("cwd").and_then(Value::as_str) == Some("/home/u/src/app")
                && params.get("session_id").and_then(Value::as_str) == Some("session-42")
            {
                ScriptedReply::Result(json!({ "suggestion": "test --workspace" }))
            } else {
                ScriptedReply::Error(RpcError::invalid_params("unexpected params"))
            }
        })
        .connect()
        .await
        .unwrap();
    let params = PromptSuggestParams {
        draft: "cargo ".into(),
        cursor: 6,
        cwd: Some(PathBuf::from("/home/u/src/app")),
        session_id: Some("session-42".into()),
    };

    assert_eq!(
        ok_client.prompt_suggest(&params).await.unwrap(),
        Some("test --workspace".into())
    );

    let mut missing_manifest = test_manifest("suggest-missing");
    missing_manifest.capabilities.prompt_suggest = true;
    let missing_client = ScriptedPlugin::new(missing_manifest)
        .on_request(METHOD_PROMPT_SUGGEST, |_| {
            ScriptedReply::Error(RpcError::method_not_found(METHOD_PROMPT_SUGGEST))
        })
        .connect()
        .await
        .unwrap();

    assert_eq!(missing_client.prompt_suggest(&params).await.unwrap(), None);

    let mut err_manifest = test_manifest("suggest-err");
    err_manifest.capabilities.prompt_suggest = true;
    let err_client = ScriptedPlugin::new(err_manifest)
        .on_request(METHOD_PROMPT_SUGGEST, |_| {
            ScriptedReply::Error(RpcError::new(-32603, "internal error"))
        })
        .connect()
        .await
        .unwrap();

    let err = err_client.prompt_suggest(&params).await.unwrap_err();
    assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
}

#[tokio::test]
async fn prompt_suggest_skips_rpc_when_capability_disabled() {
    let rpc_count = Arc::new(AtomicU64::new(0));
    let rpc_count_ref = Arc::clone(&rpc_count);
    let mut manifest = test_manifest("no-suggest");
    manifest.capabilities.prompt_suggest = false;
    let client = ScriptedPlugin::new(manifest)
        .on_request(METHOD_PROMPT_SUGGEST, move |_| {
            rpc_count_ref.fetch_add(1, Ordering::Relaxed);
            ScriptedReply::Result(json!({ "suggestion": "unexpected" }))
        })
        .connect()
        .await
        .unwrap();

    let params = PromptSuggestParams {
        draft: "cargo ".into(),
        cursor: 6,
        cwd: None,
        session_id: None,
    };
    let result = client.prompt_suggest(&params).await.unwrap();

    assert_eq!(result, None);
    assert_eq!(rpc_count.load(Ordering::Relaxed), 0);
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
            messages: vec![WireMessage {
                role: WireRole::User,
                content: vec![WireContentBlock::Text {
                    text: "hello".into(),
                }],
            }],
            previous_summary: None,
            previous_modified_files: Vec::new(),
            previous_read_files: Vec::new(),
            focus: Some("keep errors".into()),
            hook_guidance: None,
            trigger: "manual".into(),
            model: "mock-model".into(),
            cwd: Some(PathBuf::from("/workspace")),
            trusted: Some(true),
            prompt_file: None,
            prompt_override: None,
            prompt_append: None,
            session_id: None,
        })
        .await
        .unwrap();
    assert_eq!(result.summary, "## Goal\nPlugin summary");
}

#[tokio::test]
async fn convert_attachment_maps_allowed_blocks() {
    let mut converter_manifest = test_manifest("converter");
    converter_manifest.attachment_converters = vec!["application/pdf".into()];

    let valid = ScriptedPlugin::new(converter_manifest)
        .on_request("attachment/convert", |_| {
            ScriptedReply::Result(json!({
                "blocks": [
                    { "type": "text", "text": "page 1" },
                    {
                        "type": "attachment",
                        "media_type": "image/png",
                        "filename": "page-1.png",
                        "source": { "kind": "base64", "data": "aGVsbG8=" }
                    }
                ]
            }))
        })
        .connect()
        .await
        .expect("connect valid converter");

    let params = AttachmentConvertParams {
        media_type: "application/pdf".into(),
        filename: Some("doc.pdf".into()),
        path: None,
        data_base64: Some("aGVsbG8=".into()),
        target_modalities: Vec::new(),
    };
    let blocks = valid
        .convert_attachment(&params)
        .await
        .expect("convert valid blocks");
    assert_eq!(
        blocks,
        vec![
            ContentBlock::text("page 1"),
            ContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("page-1.png".into()),
                source: AttachmentSource::Base64 {
                    data: "aGVsbG8=".into(),
                },
            },
        ]
    );
}

#[tokio::test]
async fn convert_attachment_rejects_disallowed_wire_blocks() {
    let mut converter_manifest = test_manifest("converter");
    converter_manifest.attachment_converters = vec!["application/pdf".into()];
    let params = AttachmentConvertParams {
        media_type: "application/pdf".into(),
        filename: Some("doc.pdf".into()),
        path: None,
        data_base64: Some("aGVsbG8=".into()),
        target_modalities: Vec::new(),
    };

    let rejected_cases = [
        (
            "blob_ref_source",
            json!({
                "type": "attachment",
                "media_type": "application/pdf",
                "source": { "kind": "blob_ref", "sha256": "deadbeef", "size_bytes": 42 }
            }),
            "blob_ref",
        ),
        (
            "omitted_source",
            json!({
                "type": "attachment",
                "media_type": "image/png",
                "source": { "kind": "omitted", "size_bytes": 5 }
            }),
            "omitted source",
        ),
        (
            "missing_source",
            json!({ "type": "attachment", "media_type": "image/png" }),
            "missing source",
        ),
        (
            "tool_call",
            json!({ "type": "tool_call", "id": "c1", "name": "bash", "arguments": {} }),
            "tool_call",
        ),
        (
            "tool_result",
            json!({ "type": "tool_result", "call_id": "c1", "content": "injected" }),
            "tool_result",
        ),
        (
            "reasoning",
            json!({ "type": "reasoning", "text": "thought" }),
            "reasoning",
        ),
        (
            "redacted_reasoning",
            json!({ "type": "redacted_reasoning", "data": "opaque" }),
            "redacted_reasoning",
        ),
    ];

    for (label, bad_block, expected_needle) in rejected_cases {
        let client = ScriptedPlugin::new(converter_manifest.clone())
            .on_request("attachment/convert", move |_| {
                ScriptedReply::Result(json!({ "blocks": [bad_block.clone()] }))
            })
            .connect()
            .await
            .expect("connect invalid converter");
        let err = client
            .convert_attachment(&params)
            .await
            .expect_err("disallowed converter block must fail");
        assert!(
            matches!(&err, PluginError::Protocol(msg) if msg.contains(expected_needle)),
            "case `{label}`: unexpected error {err:?}"
        );
    }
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

    let out = client
        .call_tool("ask", json!({}), ToolCallOptions::default())
        .await
        .unwrap();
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

    let out = client
        .call_tool("check", json!({}), ToolCallOptions::default())
        .await
        .unwrap();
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
            session_id: None,
        }]
    );
}

#[tokio::test]
async fn find_attachment_converter_prefers_exact_over_wildcards() {
    let catchall = Arc::new(
        ScriptedPlugin::new(test_manifest("catchall"))
            .connect()
            .await
            .unwrap(),
    );
    let wildcard = Arc::new(
        ScriptedPlugin::new(test_manifest("wildcard"))
            .connect()
            .await
            .unwrap(),
    );
    let exact = Arc::new(
        ScriptedPlugin::new(test_manifest("exact"))
            .connect()
            .await
            .unwrap(),
    );
    let manifest_only = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            attachment_converters: vec!["application/pdf".into()],
            ..test_manifest("manifest-pdf")
        })
        .connect()
        .await
        .unwrap(),
    );

    let manager = PluginManager::from_clients(vec![catchall, wildcard, exact, manifest_only]);
    let mut overrides = BTreeMap::new();
    overrides.insert("*/*".into(), "catchall".into());
    overrides.insert("image/*".into(), "wildcard".into());
    overrides.insert("image/png".into(), "exact".into());

    let cases = [
        (
            "exact beats type wildcard and catchall",
            "image/png",
            &overrides,
            Some("exact"),
        ),
        (
            "type wildcard beats catchall",
            "image/jpeg",
            &overrides,
            Some("wildcard"),
        ),
        (
            "catchall handles unmatched type",
            "audio/mpeg",
            &overrides,
            Some("catchall"),
        ),
        (
            "empty overrides falls back to manifest",
            "application/pdf",
            &BTreeMap::new(),
            Some("manifest-pdf"),
        ),
    ];

    for (label, media_type, map, expected) in cases {
        let found = manager
            .find_attachment_converter(media_type, map)
            .map(|c| c.manifest().name.clone());
        assert_eq!(found.as_deref(), expected, "case `{label}`");
    }
}

#[tokio::test]
async fn spawn_rejects_invalid_command() {
    type ErrorPredicate = fn(&PluginError) -> bool;

    let cases: [(&str, Vec<String>, ErrorPredicate); 2] = [
        ("empty command", Vec::new(), |err| {
            matches!(err, PluginError::EmptyCommand)
        }),
        (
            "missing binary",
            vec!["/nonexistent/ox-plugin-binary".into()],
            |err| matches!(err, PluginError::Spawn { .. }),
        ),
    ];

    for (label, command, predicate) in cases {
        let cfg = PluginConfig {
            name: label.into(),
            command,
            enabled: None,
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        let err = PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect_err(label);
        assert!(predicate(&err), "case `{label}` got unexpected {err:?}");
    }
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
async fn timeout_sends_cancel_and_keeps_transport_usable() {
    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_millis(100),
        Arc::new(NoopHostCallback),
        |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("slow")).unwrap(),
            )
            .await;

            let slow = peer.read_message().await.unwrap();
            assert_eq!(slow["method"], "tool/call");
            let slow_id = slow["id"].clone();

            let cancel = peer.read_message().await.unwrap();
            assert_eq!(cancel["method"], CANCEL_REQUEST_METHOD);
            assert_eq!(cancel["params"]["id"], slow_id);
            assert!(cancel.get("id").is_none());

            // Send a late cancellation error response, which the host should ignore.
            peer.respond_err(&slow_id, &RpcError::request_cancelled("timed out"))
                .await;

            // Subsequent request must still succeed on the same transport.
            let next = peer.read_message().await.unwrap();
            assert_eq!(next["method"], "tool/call");
            peer.respond_ok(&next["id"], json!({ "content": "recovered" }))
                .await;
        },
    )
    .await
    .unwrap();

    assert!(matches!(
        client
            .call_tool("hang", json!({}), ToolCallOptions::default())
            .await,
        Err(PluginError::Timeout(100))
    ));
    let out = client
        .call_tool("after_timeout", json!({}), ToolCallOptions::default())
        .await
        .expect("transport should remain usable after timeout");
    assert_eq!(out, ToolOutput::ok("recovered"));
}

#[tokio::test]
async fn concurrent_tool_calls_correlate_out_of_order_responses() {
    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(5),
        Arc::new(NoopHostCallback),
        |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("concurrent")).unwrap(),
            )
            .await;

            let first = peer.read_message().await.unwrap();
            let second = peer.read_message().await.unwrap();
            assert_eq!(first["method"], "tool/call");
            assert_eq!(second["method"], "tool/call");

            // Reply out of order: second request first, then first request.
            let second_name = second["params"]["name"].as_str().unwrap().to_owned();
            let first_name = first["params"]["name"].as_str().unwrap().to_owned();
            peer.respond_ok(
                &second["id"],
                json!({ "content": format!("reply:{second_name}") }),
            )
            .await;
            peer.respond_ok(
                &first["id"],
                json!({ "content": format!("reply:{first_name}") }),
            )
            .await;
        },
    )
    .await
    .unwrap();

    let (res_a, res_b) = tokio::join!(
        client.call_tool("tool_a", json!({}), ToolCallOptions::default()),
        client.call_tool("tool_b", json!({}), ToolCallOptions::default()),
    );
    assert_eq!(res_a.unwrap(), ToolOutput::ok("reply:tool_a"));
    assert_eq!(res_b.unwrap(), ToolOutput::ok("reply:tool_b"));
}

#[tokio::test]
async fn reentrant_host_callback_invokes_second_tool_call_without_deadlock() {
    let callback = Arc::new(ReentrantCallback::new());
    let client = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            Duration::from_secs(5),
            callback.clone(),
            |mut peer| async move {
                let init = peer.read_message().await.unwrap();
                peer.respond_ok(
                    &init["id"],
                    serde_json::to_value(test_manifest("reentrant")).unwrap(),
                )
                .await;

                let call_a = peer.read_message().await.unwrap();
                assert_eq!(call_a["params"]["name"], "outer");

                // Plugin invokes host/invoke_tool which re-enters tool/call B on the same client.
                peer.write_json(&json!({
                    "jsonrpc": "2.0",
                    "id": "cb-reenter",
                    "method": HOST_METHOD_INVOKE_TOOL,
                    "params": { "name": "inner", "arguments": {} },
                }))
                .await;

                let mut call_b_replied = false;
                let mut cb_reply: Option<Value> = None;
                while !(call_b_replied && cb_reply.is_some()) {
                    let msg = peer.read_message().await.unwrap();
                    if msg.get("method").and_then(Value::as_str) == Some("tool/call") {
                        assert_eq!(msg["params"]["name"], "inner");
                        peer.respond_ok(&msg["id"], json!({ "content": "from-inner" }))
                            .await;
                        call_b_replied = true;
                    } else if msg.get("id") == Some(&json!("cb-reenter")) {
                        cb_reply = Some(msg);
                    }
                }

                let inner_content = cb_reply.unwrap()["result"]["content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                peer.respond_ok(
                    &call_a["id"],
                    json!({ "content": format!("outer({inner_content})") }),
                )
                .await;
            },
        )
        .await
        .unwrap(),
    );
    callback.set_client(Arc::clone(&client));

    let out = client
        .call_tool("outer", json!({}), ToolCallOptions::default())
        .await
        .unwrap();
    assert_eq!(out, ToolOutput::ok("outer(from-inner)"));
}

#[tokio::test]
async fn cancel_token_sends_cancel_request_ignores_late_response_and_keeps_transport_usable() {
    let call_started = Arc::new(Notify::new());
    let call_started_peer = Arc::clone(&call_started);

    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(5),
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("cancellable")).unwrap(),
            )
            .await;

            let call = peer.read_message().await.unwrap();
            let call_id = call["id"].clone();
            call_started_peer.notify_one();

            let cancel = peer.read_message().await.unwrap();
            assert_eq!(cancel["method"], CANCEL_REQUEST_METHOD);
            assert_eq!(cancel["params"]["id"], call_id);
            assert!(cancel.get("id").is_none());

            peer.respond_ok(&call_id, json!({ "content": "stale" }))
                .await;

            let next = peer.read_message().await.unwrap();
            assert_eq!(next["params"]["name"], "follow_up");
            peer.respond_ok(&next["id"], json!({ "content": "fresh" }))
                .await;
        },
    )
    .await
    .unwrap();

    let token = CancellationToken::new();
    let cancel_trigger = token.clone();
    tokio::spawn(async move {
        call_started.notified().await;
        cancel_trigger.cancel();
    });

    let err = client
        .call_tool(
            "slow",
            json!({}),
            ToolCallOptions::default().with_cancel(&token),
        )
        .await
        .expect_err("expected Cancelled error");
    assert!(matches!(err, PluginError::Cancelled));

    let out = client
        .call_tool("follow_up", json!({}), ToolCallOptions::default())
        .await
        .expect("follow-up request should succeed");
    assert_eq!(out, ToolOutput::ok("fresh"));
}

#[tokio::test]
async fn dropped_request_future_sends_cancel_request_and_keeps_transport_usable() {
    let call_started = Arc::new(Notify::new());
    let call_started_peer = Arc::clone(&call_started);

    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(5),
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("drop-cancel")).unwrap(),
            )
            .await;

            let call = peer.read_message().await.unwrap();
            let call_id = call["id"].clone();
            call_started_peer.notify_one();

            let cancel = peer.read_message().await.unwrap();
            assert_eq!(cancel["method"], CANCEL_REQUEST_METHOD);
            assert_eq!(cancel["params"]["id"], call_id);

            let next = peer.read_message().await.unwrap();
            assert_eq!(next["params"]["name"], "after_drop");
            peer.respond_ok(&next["id"], json!({ "content": "ok-after-drop" }))
                .await;
        },
    )
    .await
    .unwrap();

    let dropped = tokio::select! {
        biased;
        () = call_started.notified() => true,
        _ = client.call_tool("slow", json!({}), ToolCallOptions::default()) => false,
    };
    assert!(dropped, "select! should drop in-flight call_tool future");

    let out = client
        .call_tool("after_drop", json!({}), ToolCallOptions::default())
        .await
        .expect("subsequent request should succeed");
    assert_eq!(out, ToolOutput::ok("ok-after-drop"));
}

#[tokio::test]
async fn pre_cancelled_token_returns_immediately_without_writing() {
    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(5),
        Arc::new(NoopHostCallback),
        |mut peer| async move {
            let init = peer.read_message().await.unwrap();
            peer.respond_ok(
                &init["id"],
                serde_json::to_value(test_manifest("pre-cancel")).unwrap(),
            )
            .await;

            let call = peer.read_message().await.unwrap();
            assert_eq!(call["method"], "tool/call");
            assert_eq!(call["params"]["name"], "real_call");
            peer.respond_ok(&call["id"], json!({ "content": "ran" }))
                .await;
        },
    )
    .await
    .unwrap();

    let token = CancellationToken::new();
    token.cancel();

    let err = client
        .call_tool(
            "skipped",
            json!({}),
            ToolCallOptions::default().with_cancel(&token),
        )
        .await
        .expect_err("pre-cancelled token should fail immediately");
    assert!(matches!(err, PluginError::Cancelled));

    let out = client
        .call_tool("real_call", json!({}), ToolCallOptions::default())
        .await
        .unwrap();
    assert_eq!(out, ToolOutput::ok("ran"));
}

#[tokio::test]
async fn agent_run_with_cancel_sends_cancel_request_and_emits_interrupted_tool_result() {
    let call_started = Arc::new(Notify::new());
    let call_started_peer = Arc::clone(&call_started);
    let cancel_seen = Arc::new(Notify::new());
    let cancel_seen_peer = Arc::clone(&cancel_seen);

    let mut manifest = test_manifest("agent-cancel");
    manifest.tools.push(ToolDefinition {
        name: "slow_plugin_tool".into(),
        description: "Slow plugin tool".into(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        read_only: false,
        parallel_safe: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: None,
    });
    let manifest_for_peer = manifest.clone();

    let client = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            Duration::from_secs(5),
            Arc::new(NoopHostCallback),
            move |mut peer| async move {
                let init = peer.read_message().await.unwrap();
                peer.respond_ok(
                    &init["id"],
                    serde_json::to_value(&manifest_for_peer).unwrap(),
                )
                .await;

                let call = peer.read_message().await.unwrap();
                assert_eq!(call["method"], "tool/call");
                assert_eq!(call["params"]["name"], "slow_plugin_tool");
                let call_id = call["id"].clone();
                call_started_peer.notify_one();

                let cancel = peer.read_message().await.unwrap();
                assert_eq!(cancel["method"], CANCEL_REQUEST_METHOD);
                assert_eq!(cancel["params"]["id"], call_id);
                cancel_seen_peer.notify_one();
            },
        )
        .await
        .unwrap(),
    );

    let mut registry = ToolRegistry::new();
    register_plugin_tools(&mut registry, &client);

    let dir = tempdir().unwrap();
    let agent = AgentTestBuilder::new(dir.path())
        .turns([tool_call_turn("call_1", "slow_plugin_tool", json!({}))])
        .tools(registry)
        .session_mode(crate::permissions::SessionMode::Yolo)
        .build();

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        call_started.notified().await;
        cancel_trigger.cancel();
    });

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("run slow tool")],
            RunOptions::default().with_cancel(cancel),
        )
        .collect()
        .await;

    tokio::time::timeout(Duration::from_secs(2), cancel_seen.notified())
        .await
        .expect("peer should receive $/cancelRequest");

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult {
            name,
            content,
            is_error: true,
            ..
        } if name == "slow_plugin_tool" && content == "Cancelled by user interrupt"
    )));
}

#[test]
fn resolve_plugin_binary_in_prefers_exe_dir_skips_relative_path_and_checks_exec_bit() {
    let exe_dir = tempfile::tempdir().expect("exe dir");
    let path_dir = tempfile::tempdir().expect("path dir");

    let write_bin = |dir: &std::path::Path, name: &str, mode: u32| {
        let path = dir.join(name);
        std::fs::write(&path, []).expect("write stub");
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

#[tokio::test]
async fn initialize_negotiates_capabilities_and_rejects_incompatible_version() {
    let captured = Arc::new(StdMutex::new(None));
    let captured_ref = Arc::clone(&captured);

    let mut manifest = test_manifest("caps");
    manifest.protocol_version = Some(PROTOCOL_VERSION);
    manifest.capabilities = PluginCapabilities {
        cancellation: true,
        dynamic_commands: true,
        ..PluginCapabilities::default()
    };
    let reply_manifest = manifest.clone();

    let client = ScriptedPlugin::new(manifest)
        .on_request("initialize", move |params| {
            *captured_ref.lock().unwrap() = Some(params);
            ScriptedReply::Result(serde_json::to_value(&reply_manifest).unwrap())
        })
        .connect()
        .await
        .unwrap();

    let init_params: InitializeParams =
        serde_json::from_value(captured.lock().unwrap().clone().unwrap()).unwrap();
    assert_eq!(init_params.protocol_version, PROTOCOL_VERSION);
    assert_eq!(
        init_params.supported_protocol_versions,
        SUPPORTED_PROTOCOL_VERSIONS
    );
    assert_eq!(init_params.capabilities, HostCapabilities::v1_default());
    assert_eq!(
        client.negotiated_protocol(),
        NegotiatedProtocol {
            version: PROTOCOL_VERSION,
            capabilities: PluginCapabilities {
                cancellation: true,
                dynamic_commands: true,
                ..PluginCapabilities::default()
            },
        }
    );

    let mut incompatible = test_manifest("future");
    incompatible.protocol_version = Some(99);
    let err = ScriptedPlugin::new(incompatible)
        .connect()
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PluginError::IncompatibleProtocol(ProtocolVersionMismatch {
                ref host_versions,
                ref plugin_versions,
            }) if host_versions == SUPPORTED_PROTOCOL_VERSIONS && plugin_versions == &[99]
        ),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn reload_refreshes_negotiated_protocol_capabilities() {
    let dir = tempdir().expect("tempdir");
    let cfg = RestartPluginFixture::new("cap-shift", dir.path().join("plugin's count"))
        .change_capabilities()
        .build();

    let client = PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("initial spawn");
    let initial = client.negotiated_protocol();
    assert!(!initial.capabilities.dynamic_commands);
    assert!(!initial.capabilities.service_restart);

    client.reload().await.expect("reload should succeed");
    let reloaded = client.negotiated_protocol();
    assert!(reloaded.capabilities.dynamic_commands);
    assert!(reloaded.capabilities.service_restart);

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn call_raw_and_notify_exchange_arbitrary_jsonrpc_messages() {
    let seen_notifications = Arc::new(StdMutex::new(Vec::new()));
    let seen_notifications_ref = Arc::clone(&seen_notifications);
    let manifest = test_manifest("raw");

    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(2),
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            while let Some(msg) = peer.read_message().await {
                let method = msg["method"].as_str().unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                match (msg.get("id"), method) {
                    (Some(id), "initialize") => {
                        peer.respond_ok(
                            id,
                            serde_json::to_value(&manifest).expect("serialize manifest"),
                        )
                        .await;
                    }
                    (Some(id), "custom/echo") => peer.respond_ok(id, params).await,
                    (None, method) => {
                        seen_notifications_ref
                            .lock()
                            .unwrap()
                            .push((method.to_owned(), params));
                    }
                    (Some(id), method) => {
                        peer.respond_err(id, &RpcError::method_not_found(method))
                            .await;
                    }
                }
            }
        },
    )
    .await
    .unwrap();

    client
        .notify(CANCEL_REQUEST_METHOD, json!({ "id": 42 }))
        .unwrap();
    let echoed = client
        .call_raw(
            "custom/echo",
            json!({ "ok": true }),
            Some(Duration::from_secs(2)),
        )
        .await
        .unwrap();
    assert_eq!(echoed, json!({ "ok": true }));
    assert_eq!(
        *seen_notifications.lock().unwrap(),
        vec![(CANCEL_REQUEST_METHOD.to_owned(), json!({ "id": 42 }))]
    );
}

#[tokio::test]
async fn idle_dead_plugin_restarts_before_sending_next_request() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let call_count_file = dir.path().join("call-count");
    let cfg = RestartPluginFixture::new("idle-exit", &count_file)
        .exit_after_first_init()
        .call_count_file(&call_count_file)
        .content_prefix("recovered-idle")
        .with_write_tool()
        .build();

    let disconnected = Arc::new(Notify::new());
    let callback = Arc::new(DisconnectCallback {
        disconnected: Arc::clone(&disconnected),
    });
    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = PluginClient::spawn(&cfg, None, callback, None)
        .await
        .expect("initial spawn")
        .with_restart_backoffs([Duration::from_millis(5); MAX_PLUGIN_RESTART_ATTEMPTS])
        .with_lifecycle_sender(lifecycle_tx);

    tokio::time::timeout(Duration::from_secs(5), disconnected.notified())
        .await
        .expect("idle child exit should mark transport closed before next RPC");

    let out = client
        .call_tool("write", json!({}), ToolCallOptions::default())
        .await
        .expect("unsent mutating RPC should restart closed transport and succeed");
    assert_eq!(out, ToolOutput::ok("recovered-idle-2"));
    assert!(!client.is_unavailable());
    assert_eq!(read_spawn_count(&count_file), 2);
    assert_eq!(read_spawn_count(&call_count_file), 1);

    let mut events = Vec::new();
    while let Ok(event) = lifecycle_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events,
        vec![
            PluginLifecycleEvent::Restarting {
                plugin: "idle-exit".into(),
                attempt: 1,
                max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            },
            PluginLifecycleEvent::Restarted {
                plugin: "idle-exit".into(),
            },
        ]
    );

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn crashed_plugin_restarts_with_backoff_and_retries_call() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("crash-once", &count_file)
        .crash_first_tool()
        .content_prefix("recovered-on-spawn")
        .with_ping_tool()
        .build();

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("initial spawn")
        .with_restart_backoffs([
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(40),
            Duration::from_millis(80),
        ])
        .with_lifecycle_sender(lifecycle_tx);

    let out = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect("call should recover after crash");
    assert_eq!(out, ToolOutput::ok("recovered-on-spawn-2"));
    assert!(!client.is_unavailable());
    assert_eq!(client.unavailable_reason(), None);
    assert_eq!(read_spawn_count(&count_file), 2);

    let mut events = Vec::new();
    while let Ok(event) = lifecycle_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events,
        vec![
            PluginLifecycleEvent::Restarting {
                plugin: "crash-once".into(),
                attempt: 1,
                max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            },
            PluginLifecycleEvent::Restarted {
                plugin: "crash-once".into(),
            },
        ]
    );

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn consecutive_restart_counter_escalates_within_window_and_resets_after_healthy_uptime() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("healthy-reset", &count_file)
        .with_ping_tool()
        .build();

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("initial spawn")
        .with_restart_backoffs([Duration::ZERO; MAX_PLUGIN_RESTART_ATTEMPTS])
        .with_lifecycle_sender(lifecycle_tx);

    // First restart starts at attempt 1, and an immediate second restart escalates to attempt 2.
    _ = client
        .ensure_restarted(0, None)
        .await
        .expect("first restart");
    _ = client
        .ensure_restarted(1, None)
        .await
        .expect("second restart within window");

    // Staying healthy past HEALTHY_RESTART_RESET_DURATION resets the counter back to attempt 1.
    tokio::time::pause();
    tokio::time::advance(HEALTHY_RESTART_RESET_DURATION + Duration::from_secs(1)).await;
    tokio::time::resume();
    _ = client
        .ensure_restarted(2, None)
        .await
        .expect("third restart after healthy window");

    let mut events = Vec::new();
    while let Ok(event) = lifecycle_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events,
        vec![
            PluginLifecycleEvent::Restarting {
                plugin: "healthy-reset".into(),
                attempt: 1,
                max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            },
            PluginLifecycleEvent::Restarted {
                plugin: "healthy-reset".into(),
            },
            PluginLifecycleEvent::Restarting {
                plugin: "healthy-reset".into(),
                attempt: 2,
                max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            },
            PluginLifecycleEvent::Restarted {
                plugin: "healthy-reset".into(),
            },
            PluginLifecycleEvent::Restarting {
                plugin: "healthy-reset".into(),
                attempt: 1,
                max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            },
            PluginLifecycleEvent::Restarted {
                plugin: "healthy-reset".into(),
            },
        ]
    );

    // Rapid restarts exhausting the remaining attempts within the healthy window mark the plugin
    // unavailable on the (MAX_PLUGIN_RESTART_ATTEMPTS + 1)th crash.
    for generation in 3..=(MAX_PLUGIN_RESTART_ATTEMPTS as u64 + 1) {
        _ = client
            .ensure_restarted(generation, None)
            .await
            .expect("rapid restart within budget");
    }
    while lifecycle_rx.try_recv().is_ok() {}

    let err = client
        .ensure_restarted(MAX_PLUGIN_RESTART_ATTEMPTS as u64 + 2, None)
        .await
        .err()
        .expect("crash after exhausting rapid restart budget must mark unavailable");
    assert!(
        matches!(
            err,
            PluginError::Unavailable {
                ref plugin,
                attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
                ..
            } if plugin == "healthy-reset"
        ),
        "unexpected error: {err:?}"
    );
    assert!(client.is_unavailable());
    assert!(matches!(
        lifecycle_rx.try_recv(),
        Ok(PluginLifecycleEvent::Unavailable { ref plugin, .. }) if plugin == "healthy-reset"
    ));

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn exhausted_restarts_mark_unavailable_fast_fail_and_reload_recovers() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("flaky", &count_file)
        .fail_spawns(2, 7)
        .crash_first_tool()
        .content_prefix("reloaded-ok")
        .with_ping_tool()
        .build();

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("initial spawn")
            .with_restart_backoffs([Duration::from_millis(5); MAX_PLUGIN_RESTART_ATTEMPTS])
            .with_lifecycle_sender(lifecycle_tx),
    );
    assert!(!client.is_unavailable());

    let err = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect_err("should fail after 5 restart attempts");
    assert!(
        matches!(
            err,
            PluginError::Unavailable {
                ref plugin,
                attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
                ..
            } if plugin == "flaky"
        ),
        "unexpected error: {err:?}"
    );
    assert!(err.to_string().contains(&format!(
        "{MAX_PLUGIN_RESTART_ATTEMPTS} failed restart attempts"
    )));
    assert!(err.to_string().contains("/plugin reload"));
    assert!(client.is_unavailable());
    assert!(client.unavailable_reason().is_some());
    assert_eq!(
        read_spawn_count(&count_file),
        MAX_PLUGIN_RESTART_ATTEMPTS + 1
    );

    assert_exhausted_lifecycle_events(&mut lifecycle_rx, "flaky");

    let singular = PluginError::Unavailable {
        plugin: "flaky".into(),
        attempts: 1,
        last_error: "boom".into(),
    };
    assert!(
        singular.to_string().contains("1 failed restart attempt ("),
        "got: {singular}"
    );

    assert_unavailable_fast_fails(&client, dir.path(), &count_file).await;

    client
        .reload()
        .await
        .expect_err("failing manual reload should return error");
    assert!(client.is_unavailable());
    assert!(client.unavailable_reason().is_some());
    assert_eq!(
        read_spawn_count(&count_file),
        MAX_PLUGIN_RESTART_ATTEMPTS + 2
    );
    assert!(matches!(
        lifecycle_rx.try_recv(),
        Ok(PluginLifecycleEvent::Unavailable { ref plugin, .. }) if plugin == "flaky"
    ));

    client.reload().await.expect("manual reload should recover");
    assert!(!client.is_unavailable());
    assert_eq!(client.unavailable_reason(), None);
    assert_eq!(
        read_spawn_count(&count_file),
        MAX_PLUGIN_RESTART_ATTEMPTS + 3
    );
    assert_eq!(
        lifecycle_rx.try_recv().ok(),
        Some(PluginLifecycleEvent::Restarted {
            plugin: "flaky".into(),
        })
    );

    let out = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect("call after reload should succeed");
    assert_eq!(out, ToolOutput::ok("reloaded-ok-8"));

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn crash_recovery_replays_read_only_tool_but_not_mutating_tool() {
    let dir = tempdir().expect("tempdir");

    let readonly_spawns = dir.path().join("readonly-spawns");
    let readonly_calls = dir.path().join("readonly-calls");
    let readonly_cfg = RestartPluginFixture::new("readonly-crash", &readonly_spawns)
        .crash_first_tool()
        .call_count_file(&readonly_calls)
        .with_ping_tool()
        .build();

    let readonly_client =
        PluginClient::spawn(&readonly_cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("spawn read-only fixture")
            .with_restart_backoffs([Duration::from_millis(5); MAX_PLUGIN_RESTART_ATTEMPTS]);

    let readonly_out = readonly_client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect("read-only tool call should replay after crash");
    assert_eq!(readonly_out, ToolOutput::ok("ok-2"));
    assert_eq!(read_spawn_count(&readonly_spawns), 2);
    assert_eq!(read_spawn_count(&readonly_calls), 2);
    readonly_client
        .shutdown()
        .await
        .expect("shutdown readonly_client");

    let mutating_spawns = dir.path().join("mutating-spawns");
    let mutating_calls = dir.path().join("mutating-calls");
    let mutating_cfg = RestartPluginFixture::new("mutating-crash", &mutating_spawns)
        .crash_first_tool()
        .call_count_file(&mutating_calls)
        .with_ping_tool()
        .with_write_tool()
        .build();

    let mutating_client =
        PluginClient::spawn(&mutating_cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("spawn mutating fixture")
            .with_restart_backoffs([Duration::from_millis(5); MAX_PLUGIN_RESTART_ATTEMPTS]);

    let err = mutating_client
        .call_tool("write", json!({}), ToolCallOptions::default())
        .await
        .expect_err("mutating tool call must not replay after in-flight crash");
    assert!(
        matches!(err, PluginError::Closed | PluginError::Io(_)),
        "expected crash error, got: {err:?}"
    );
    assert!(!mutating_client.is_unavailable());
    assert_eq!(read_spawn_count(&mutating_spawns), 2);
    assert_eq!(read_spawn_count(&mutating_calls), 1);

    let follow_up = mutating_client
        .call_tool("write", json!({}), ToolCallOptions::default())
        .await
        .expect("subsequent call should use the restarted plugin");
    assert_eq!(follow_up, ToolOutput::ok("ok-2"));
    assert_eq!(read_spawn_count(&mutating_spawns), 2);
    assert_eq!(read_spawn_count(&mutating_calls), 2);
    mutating_client
        .shutdown()
        .await
        .expect("shutdown mutating_client");
}

#[tokio::test]
async fn crash_recovery_skips_replay_when_restarted_manifest_withdraws_read_only() {
    let dir = tempdir().expect("tempdir");
    let spawns = dir.path().join("downgrade-spawns");
    let calls = dir.path().join("downgrade-calls");
    let cfg = RestartPluginFixture::new("downgrade-crash", &spawns)
        .crash_first_tool()
        .call_count_file(&calls)
        .with_ping_tool()
        .downgrade_ping_after_first()
        .build();

    let client = PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn downgrade fixture")
        .with_restart_backoffs([Duration::from_millis(5); MAX_PLUGIN_RESTART_ATTEMPTS]);

    let err = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect_err("tool call must not replay when restarted manifest withdraws read_only");
    assert!(
        matches!(&err, PluginError::Protocol(msg) if msg.contains("ping") && msg.contains("no longer read-only after restart")),
        "expected post-restart read-only error, got: {err:?}"
    );
    assert!(!client.is_unavailable());
    assert_eq!(read_spawn_count(&spawns), 2);
    assert_eq!(read_spawn_count(&calls), 1);

    let follow_up = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect("subsequent call should run on restarted plugin");
    assert_eq!(follow_up, ToolOutput::ok("ok-2"));
    assert_eq!(read_spawn_count(&spawns), 2);
    assert_eq!(read_spawn_count(&calls), 2);
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn plan_mode_rejects_plugin_tool_after_restart_downgrades_read_only() {
    let dir = tempdir().expect("tempdir");
    let spawns = dir.path().join("plan-downgrade-spawns");
    let calls = dir.path().join("plan-downgrade-calls");
    let cfg = RestartPluginFixture::new("plan-downgrade", &spawns)
        .call_count_file(&calls)
        .with_ping_tool()
        .downgrade_ping_after_first()
        .build();

    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("spawn plan-downgrade fixture"),
    );

    let mut registry = ToolRegistry::new();
    register_plugin_tools(&mut registry, &client);
    assert_eq!(registry.is_read_only("ping"), Some(true));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call-1", "ping", json!({})),
        text_turn("before-restart-done"),
        tool_call_turn("call-2", "ping", json!({})),
        text_turn("after-restart-done"),
    ]));
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(registry)
        .build();
    agent.set_session_mode(SessionMode::Plan);

    let first_events: Vec<AgentEvent> = agent
        .run(vec![Message::user("run ping")], RunOptions::default())
        .collect()
        .await;
    assert!(
        first_events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult {
                name,
                content,
                is_error: false,
                ..
            } if name == "ping" && content == "ok-1"
        )),
        "expected read-only ping to succeed in Plan mode before restart: {first_events:?}"
    );
    assert_eq!(read_spawn_count(&calls), 1);

    client.reload().await.expect("restart plugin");
    assert_eq!(agent.tools().is_read_only("ping"), Some(false));

    let second_events: Vec<AgentEvent> = agent
        .run(vec![Message::user("run ping again")], RunOptions::default())
        .collect()
        .await;
    assert!(
        second_events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult {
                name,
                content,
                is_error: true,
                ..
            } if name == "ping" && content.contains("disabled in Plan mode")
        )),
        "expected downgraded ping tool to be blocked in Plan mode after restart: {second_events:?}"
    );
    assert_eq!(read_spawn_count(&calls), 1);

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn pre_send_restart_rejects_downgraded_read_only_tool() {
    let dir = tempdir().expect("tempdir");
    let spawns = dir.path().join("presend-downgrade-spawns");
    let calls = dir.path().join("presend-downgrade-calls");
    let cfg = RestartPluginFixture::new("presend-downgrade", &spawns)
        .exit_after_first_init()
        .call_count_file(&calls)
        .with_ping_tool()
        .downgrade_ping_after_first()
        .build();

    let disconnected = Arc::new(Notify::new());
    let callback = Arc::new(DisconnectCallback {
        disconnected: Arc::clone(&disconnected),
    });
    let client = PluginClient::spawn(&cfg, None, callback, None)
        .await
        .expect("spawn presend-downgrade fixture")
        .with_restart_backoffs([Duration::from_millis(5); MAX_PLUGIN_RESTART_ATTEMPTS]);

    tokio::time::timeout(Duration::from_secs(2), disconnected.notified())
        .await
        .expect("first plugin process should exit after initialize");

    let err = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect_err("pre-send restart must reject tool that lost read_only");
    assert!(
        matches!(&err, PluginError::Protocol(msg) if msg.contains("ping") && msg.contains("no longer read-only after restart")),
        "expected post-restart read-only error, got: {err:?}"
    );
    assert_eq!(read_spawn_count(&spawns), 2);
    assert!(
        !calls.exists(),
        "no tool call should have reached the plugin"
    );
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn read_only_filtered_registry_hides_downgraded_plugin_tool_after_restart() {
    let dir = tempdir().expect("tempdir");
    let spawns = dir.path().join("ro-filter-spawns");
    let cfg = RestartPluginFixture::new("ro-filter", &spawns)
        .with_ping_tool()
        .downgrade_ping_after_first()
        .build();

    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("spawn ro-filter fixture"),
    );

    let mut base_registry = ToolRegistry::new();
    register_plugin_tools(&mut base_registry, &client);
    let read_only_registry = crate::subagent::filter_tool_registry(&base_registry, None, true);
    assert!(read_only_registry.get("ping").is_some());
    assert_eq!(read_only_registry.specs().len(), 1);

    client.reload().await.expect("restart plugin");

    assert!(read_only_registry.get("ping").is_none());
    assert_eq!(read_only_registry.specs(), Vec::<ToolSpec>::new());
    let err = read_only_registry
        .execute(&ToolContext::new(dir.path()), "ping", json!({}))
        .await
        .expect_err("read-only registry must reject downgraded tool after restart");
    assert!(
        matches!(err, ToolError::NotFound(ref name) if name == "ping"),
        r#"expected ToolError::NotFound("ping"), got: {err:?}"#
    );

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn plugin_tool_fails_cleanly_when_restart_removes_tool() {
    let dir = tempdir().expect("tempdir");
    let spawns = dir.path().join("remove-spawns");
    let cfg = RestartPluginFixture::new("remove-tool", &spawns)
        .with_ping_tool()
        .remove_ping_after_first()
        .build();

    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("spawn remove-tool fixture"),
    );
    let mut fallback = client.manifest().tools[0].clone();
    fallback.parallel_safe = true;
    let tool = PluginTool::new(Arc::clone(&client), fallback);
    let mut registry = ToolRegistry::new();
    register_plugin_tools(&mut registry, &client);
    assert!(tool.spec().read_only);
    assert!(tool.is_available());
    assert_eq!(registry.specs().len(), 1);

    client.reload().await.expect("restart plugin");
    assert!(!tool.spec().read_only);
    assert!(!tool.spec().parallel_safe);
    assert!(!tool.is_available());
    assert!(registry.get("ping").is_none());
    assert_eq!(registry.specs(), Vec::<ToolSpec>::new());
    let (load_out, activated) = crate::tools::execute_load_tool_schemas_filtered(
        &json!({ "names": ["ping"] }),
        &registry,
        false,
    );
    assert!(load_out.is_error);
    assert_eq!(activated, Vec::<String>::new());

    let err = tool
        .execute(&ToolContext::new(dir.path()), json!({}))
        .await
        .expect_err("removed tool must fail cleanly");
    assert!(
        matches!(err, ToolError::NotFound(ref name) if name == "ping"),
        r#"expected ToolError::NotFound("ping"), got: {err:?}"#
    );

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_callers_share_single_restart_attempt() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("concurrent", &count_file)
        .crash_first_tool()
        .with_ping_tool()
        .build();

    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("initial spawn")
            .with_restart_backoffs([Duration::from_millis(20); MAX_PLUGIN_RESTART_ATTEMPTS]),
    );

    let (first, second) = tokio::join!(
        client.call_tool("ping", json!({}), ToolCallOptions::default()),
        client.call_tool("ping", json!({}), ToolCallOptions::default()),
    );
    assert_eq!(first.expect("first call"), ToolOutput::ok("ok-2"));
    assert_eq!(second.expect("second call"), ToolOutput::ok("ok-2"));
    assert_eq!(read_spawn_count(&count_file), 2);

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_restart_backoff_aborts_without_marking_unavailable() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("cancel-backoff", &count_file)
        .crash_first_tool()
        .build();

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("initial spawn")
            .with_restart_backoffs([Duration::from_secs(30); MAX_PLUGIN_RESTART_ATTEMPTS])
            .with_lifecycle_sender(lifecycle_tx),
    );

    let cancel = CancellationToken::new();
    let call_client = Arc::clone(&client);
    let call_cancel = cancel.clone();
    let call_task = tokio::spawn(async move {
        call_client
            .call_tool(
                "ping",
                json!({}),
                ToolCallOptions {
                    cancel: Some(&call_cancel),
                    ..ToolCallOptions::default()
                },
            )
            .await
    });

    let restarting = tokio::time::timeout(Duration::from_secs(5), lifecycle_rx.recv())
        .await
        .expect("restarting lifecycle event should arrive")
        .expect("lifecycle channel should stay open");
    assert_eq!(
        restarting,
        PluginLifecycleEvent::Restarting {
            plugin: "cancel-backoff".into(),
            attempt: 1,
            max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
        }
    );

    cancel.cancel();

    let err = tokio::time::timeout(Duration::from_secs(2), call_task)
        .await
        .expect("cancelled backoff should abort promptly")
        .expect("call task should join")
        .expect_err("cancelled backoff should return Cancelled");
    assert!(matches!(err, PluginError::Cancelled), "got {err:?}");
    assert!(!client.is_unavailable());
    assert_eq!(read_spawn_count(&count_file), 1);

    let cancelled = tokio::time::timeout(Duration::from_secs(2), lifecycle_rx.recv())
        .await
        .expect("restart-cancelled lifecycle event should arrive")
        .expect("lifecycle channel should stay open");
    assert_eq!(
        cancelled,
        PluginLifecycleEvent::RestartCancelled {
            plugin: "cancel-backoff".into(),
        }
    );
    assert_eq!(lifecycle_rx.try_recv().ok(), None);

    let pre_cancelled = client
        .call_tool(
            "ping",
            json!({}),
            ToolCallOptions {
                cancel: Some(&cancel),
                ..ToolCallOptions::default()
            },
        )
        .await
        .expect_err("pre-cancelled call on closed transport should abort");
    assert!(
        matches!(pre_cancelled, PluginError::Cancelled),
        "got {pre_cancelled:?}"
    );
    assert_eq!(lifecycle_rx.try_recv().ok(), None);
    assert_eq!(read_spawn_count(&count_file), 1);

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_restart_init_aborts_without_marking_unavailable() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let second_started = dir.path().join("second-started");
    let cfg = RestartPluginFixture::new("cancel-init", &count_file)
        .crash_first_tool()
        .hang_init_after_first(&second_started)
        .with_ping_tool()
        .build();

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("initial spawn")
            .with_restart_backoffs([Duration::ZERO; MAX_PLUGIN_RESTART_ATTEMPTS])
            .with_lifecycle_sender(lifecycle_tx),
    );

    let cancel = CancellationToken::new();
    let call_client = Arc::clone(&client);
    let call_cancel = cancel.clone();
    let call_task = tokio::spawn(async move {
        call_client
            .call_tool(
                "ping",
                json!({}),
                ToolCallOptions {
                    cancel: Some(&call_cancel),
                    ..ToolCallOptions::default()
                },
            )
            .await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !second_started.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for second plugin spawn during restart"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    cancel.cancel();

    let err = tokio::time::timeout(Duration::from_secs(3), call_task)
        .await
        .expect("cancelled spawn_and_init should abort promptly")
        .expect("call task should join")
        .expect_err("cancelled restart init should return Cancelled");
    assert!(matches!(err, PluginError::Cancelled), "got {err:?}");
    assert!(
        !client.is_unavailable(),
        "caller cancellation during spawn_and_init must not mark plugin unavailable"
    );

    let mut events = Vec::new();
    while let Ok(ev) = lifecycle_rx.try_recv() {
        events.push(ev);
    }
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, PluginLifecycleEvent::RestartCancelled { plugin } if plugin == "cancel-init")),
        "expected RestartCancelled lifecycle event, got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, PluginLifecycleEvent::Unavailable { .. })),
        "must not emit Unavailable on caller cancel: {events:?}"
    );

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn spawn_cancellable_cancels_mid_handshake_and_reaps_child() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("hang-init.pid");
    let cfg = PluginConfig {
        name: "cancel-spawn".into(),
        command: vec![
            "sh".into(),
            fixture_script("mock_plugin.sh")
                .to_string_lossy()
                .into_owned(),
            "hang_init_pid".into(),
            pid_file.to_string_lossy().into_owned(),
        ],
        enabled: None,
        timeout_ms: Some(30_000),
        startup_timeout_ms: Some(30_000),
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let empty_cmd_cfg = PluginConfig {
        command: Vec::new(),
        ..cfg.clone()
    };
    let pre_err = PluginClient::spawn(
        &empty_cmd_cfg,
        None,
        Arc::new(NoopHostCallback),
        Some(&pre_cancelled),
    )
    .await
    .expect_err("pre-cancelled token should fail before spawning");
    assert!(matches!(pre_err, PluginError::Cancelled), "got {pre_err:?}");

    let cancel = CancellationToken::new();
    let spawn_cancel = cancel.clone();
    let spawn_cfg = cfg.clone();
    let spawn_task = tokio::spawn(async move {
        PluginClient::spawn(
            &spawn_cfg,
            None,
            Arc::new(NoopHostCallback),
            Some(&spawn_cancel),
        )
        .await
    });

    let pid = wait_for_pid_file(&pid_file).await;
    assert!(is_pid_alive(pid), "plugin subprocess should be running");

    cancel.cancel();

    let err = tokio::time::timeout(Duration::from_secs(3), spawn_task)
        .await
        .expect("cancelled spawn should abort promptly")
        .expect("spawn task should join")
        .expect_err("cancelled spawn should return Cancelled");
    assert!(matches!(err, PluginError::Cancelled), "got {err:?}");
    assert!(
        !is_pid_alive(pid),
        "cancelled spawn must shut down and reap child process {pid} before returning"
    );
}

#[tokio::test]
async fn shutdown_aborts_in_progress_restart_backoff_promptly() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("shutdown-backoff", &count_file)
        .crash_first_tool()
        .build();

    let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
            .await
            .expect("initial spawn")
            .with_restart_backoffs([Duration::from_secs(30); MAX_PLUGIN_RESTART_ATTEMPTS])
            .with_lifecycle_sender(lifecycle_tx),
    );

    let caller_client = Arc::clone(&client);
    let call_task = tokio::spawn(async move {
        caller_client
            .call_tool("ping", json!({}), ToolCallOptions::default())
            .await
    });

    let restarting = tokio::time::timeout(Duration::from_secs(5), lifecycle_rx.recv())
        .await
        .expect("restarting lifecycle event should arrive")
        .expect("lifecycle channel should stay open");
    assert_eq!(
        restarting,
        PluginLifecycleEvent::Restarting {
            plugin: "shutdown-backoff".into(),
            attempt: 1,
            max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
        }
    );

    tokio::time::timeout(Duration::from_secs(2), client.shutdown())
        .await
        .expect("shutdown should not wait behind restart backoff")
        .expect("shutdown should succeed");

    let call_err = tokio::time::timeout(Duration::from_secs(2), call_task)
        .await
        .expect("in-flight call should abort promptly on shutdown")
        .expect("call task should join")
        .expect_err("call aborted by shutdown should return Closed");
    assert!(matches!(call_err, PluginError::Closed), "got {call_err:?}");
    assert_eq!(read_spawn_count(&count_file), 1);
}

#[tokio::test]
async fn stream_backed_from_io_plugin_does_not_respawn_and_rejects_reload() {
    let manifest = test_manifest("stream-only");
    let peer_exited = Arc::new(Notify::new());
    let peer_exited_ref = Arc::clone(&peer_exited);

    let client = ScriptedPlugin::from_peer(
        Value::Null,
        Duration::from_secs(2),
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            if let Some(msg) = peer.read_message().await {
                peer.respond_ok(
                    &msg["id"],
                    serde_json::to_value(&manifest).expect("manifest json"),
                )
                .await;
            }
            drop(peer);
            peer_exited_ref.notify_one();
        },
    )
    .await
    .expect("from_io init");
    peer_exited.notified().await;

    let err = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect_err("closed stream should fail");
    assert!(matches!(err, PluginError::Closed), "got {err:?}");
    assert!(!client.is_unavailable());

    let reload_err = client
        .reload()
        .await
        .expect_err("from_io reload should fail");
    assert!(
        matches!(reload_err, PluginError::Protocol(_)),
        "got {reload_err:?}"
    );
}

#[tokio::test]
async fn shutdown_prevents_subsequent_restart() {
    let dir = tempdir().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("shutdown-once", &count_file)
        .crash_first_tool()
        .build();

    let client = PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("initial spawn")
        .with_restart_backoffs([Duration::ZERO; MAX_PLUGIN_RESTART_ATTEMPTS]);

    client.shutdown().await.expect("shutdown");

    let err = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect_err("request after shutdown must fail");
    assert!(matches!(err, PluginError::Closed), "got {err:?}");

    let reload_err = client
        .reload()
        .await
        .expect_err("reload after shutdown must fail");
    assert!(
        matches!(reload_err, PluginError::Closed),
        "got {reload_err:?}"
    );
    assert_eq!(read_spawn_count(&count_file), 1);
}

#[tokio::test]
async fn cancel_task_round_trips_through_client_and_manager_and_notifies_disconnect() {
    let mut manifest = test_manifest("tools");
    manifest.capabilities.background_tasks = true;
    let disconnected = Arc::new(Notify::new());
    let callback = Arc::new(DisconnectCallback {
        disconnected: Arc::clone(&disconnected),
    });
    let manifest_json = serde_json::to_value(&manifest).expect("serialize manifest");
    let peer_done = Arc::new(Notify::new());
    let peer_done_ref = Arc::clone(&peer_done);

    let client = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            Duration::from_secs(2),
            callback,
            move |mut peer| async move {
                for _ in 0..3 {
                    let req = peer
                        .read_message()
                        .await
                        .expect("unexpected EOF from client");
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "initialize" => manifest_json.clone(),
                        METHOD_TASK_CANCEL => {
                            let task_id = req["params"]["task_id"].as_str().unwrap_or("");
                            json!({ "cancelled": task_id == "task-1" })
                        }
                        other => panic!("unexpected RPC method: {other}"),
                    };
                    peer.respond_ok(&req["id"], result).await;
                }
                drop(peer);
                peer_done_ref.notify_one();
            },
        )
        .await
        .expect("connect client"),
    );
    assert_eq!(
        client.cancel_task("task-1").await.expect("cancel task-1"),
        TaskCancelResult { cancelled: true }
    );
    assert_eq!(
        client.cancel_task("unknown").await.expect("cancel unknown"),
        TaskCancelResult { cancelled: false }
    );

    peer_done.notified().await;
    tokio::time::timeout(Duration::from_secs(2), disconnected.notified())
        .await
        .expect("handle_disconnect should fire on transport EOF");
}

#[tokio::test]
async fn task_detach_rpc_sends_request_id_and_gates_supports_background() {
    let mut manifest = test_manifest("bg-tools");
    manifest.capabilities.task_detach = true;
    manifest.tools = vec![
        ToolDefinition {
            name: "bash".to_owned(),
            description: "Backgroundable shell".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: true,
            subagent_only: false,
            display_arg: None,
        },
        ToolDefinition {
            name: "read".to_owned(),
            description: "Foreground-only read".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        },
    ];

    let tool_started = Arc::new(Notify::new());
    let detach_seen = Arc::new(StdMutex::new(None::<(Value, Value)>));
    let manifest_json = serde_json::to_value(&manifest).expect("serialize manifest");

    let started_tx = Arc::clone(&tool_started);
    let detach_tx = Arc::clone(&detach_seen);
    let client = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            Duration::from_secs(5),
            Arc::new(NoopHostCallback),
            move |mut peer| async move {
                let init = peer.read_message().await.expect("read initialize");
                peer.respond_ok(&init["id"], manifest_json).await;

                let call = peer.read_message().await.expect("read tool/call");
                assert_eq!(call["method"], "tool/call");
                let call_id = call["id"].clone();
                started_tx.notify_one();

                let detach = peer.read_message().await.expect("read task/detach");
                assert_eq!(detach["method"], METHOD_TASK_DETACH);
                *detach_tx.lock().expect("lock detach_seen") =
                    Some((call_id.clone(), detach["params"].clone()));
                peer.respond_ok(
                    &detach["id"],
                    json!({ "detached": true, "task_id": "bg-42" }),
                )
                .await;
                peer.respond_ok(
                    &call_id,
                    json!({ "content": "Promoted to background task bg-42", "is_error": false }),
                )
                .await;
            },
        )
        .await
        .expect("connect detach client"),
    );

    let bg_tool = PluginTool::new(Arc::clone(&client), manifest.tools[0].clone());
    let fg_tool = PluginTool::new(Arc::clone(&client), manifest.tools[1].clone());
    assert!(bg_tool.supports_background());
    assert!(!fg_tool.supports_background());

    // Without `capabilities.task_detach`, even a `backgroundable = true` tool must report false.
    let mut no_detach_manifest = test_manifest("no-detach");
    no_detach_manifest.capabilities.task_detach = false;
    no_detach_manifest.tools = vec![manifest.tools[0].clone()];
    let no_detach_client = Arc::new(
        ScriptedPlugin::new(no_detach_manifest.clone())
            .connect()
            .await
            .expect("connect no-detach client"),
    );
    let gated_bg_tool = PluginTool::new(no_detach_client, no_detach_manifest.tools[0].clone());
    assert!(!gated_bg_tool.supports_background());

    let detach = CancellationToken::new();
    let detach_trigger = detach.clone();
    let trigger_task = tokio::spawn(async move {
        tool_started.notified().await;
        detach_trigger.cancel();
    });

    let output = client
        .call_tool(
            "bash",
            json!({ "command": "sleep 60" }),
            ToolCallOptions::default().with_detach(&detach),
        )
        .await
        .expect("detached tool/call should resolve");
    trigger_task.await.expect("trigger task");

    assert!(!output.is_error);
    assert!(output.content.contains("bg-42"));
    let (expected_call_id, detach_params) = detach_seen
        .lock()
        .expect("lock detach_seen")
        .clone()
        .expect("plugin must receive task/detach");
    assert_eq!(detach_params["request_id"], expected_call_id);
}

#[tokio::test]
async fn restart_service_updates_cached_manifest_in_place_and_full_replace() {
    let mut manifest = test_manifest("bridge");
    manifest.capabilities.service_restart = true;
    manifest.services = vec![
        PluginServiceStatus {
            name: "alpha".into(),
            state: PluginServiceState::Failed,
            summary: None,
            error: Some("initial error".into()),
        },
        PluginServiceStatus {
            name: "beta".into(),
            state: PluginServiceState::Ready,
            summary: Some("1 tool".into()),
            error: None,
        },
    ];
    let refreshed_manifest = PluginManifest {
        services: vec![
            PluginServiceStatus {
                name: "alpha".into(),
                state: PluginServiceState::Ready,
                summary: Some("2 tools".into()),
                error: None,
            },
            PluginServiceStatus {
                name: "beta".into(),
                state: PluginServiceState::Ready,
                summary: Some("3 tools".into()),
                error: None,
            },
        ],
        ..manifest.clone()
    };

    let client = ScriptedPlugin::new(manifest)
        .on_request(METHOD_SERVICE_RESTART, move |params| {
            let parsed: ServiceRestartParams =
                serde_json::from_value(params).expect("parse ServiceRestartParams");
            match parsed.name.as_str() {
                "alpha" => ScriptedReply::Result(
                    serde_json::to_value(ServiceRestartResult {
                        service: PluginServiceStatus {
                            name: "alpha".into(),
                            state: PluginServiceState::Ready,
                            summary: Some("2 tools".into()),
                            error: None,
                        },
                        manifest: None,
                    })
                    .unwrap(),
                ),
                "beta" => ScriptedReply::Result(
                    serde_json::to_value(ServiceRestartResult {
                        service: PluginServiceStatus {
                            name: "beta".into(),
                            state: PluginServiceState::Ready,
                            summary: Some("3 tools".into()),
                            error: None,
                        },
                        manifest: Some(refreshed_manifest.clone()),
                    })
                    .unwrap(),
                ),
                other => ScriptedReply::Error(RpcError::invalid_params(format!(
                    "unknown service `{other}`"
                ))),
            }
        })
        .connect()
        .await
        .expect("connect scripted plugin");

    assert!(client.negotiated_protocol().capabilities.service_restart);

    let alpha = client
        .restart_service("alpha")
        .await
        .expect("restart alpha");
    assert_eq!(alpha.service.state, PluginServiceState::Ready);
    assert_eq!(
        client.manifest().services[0].summary.as_deref(),
        Some("2 tools")
    );
    assert_eq!(
        client.manifest().services[1].summary.as_deref(),
        Some("1 tool")
    );

    let beta = client.restart_service("beta").await.expect("restart beta");
    assert_eq!(beta.service.summary.as_deref(), Some("3 tools"));
    assert_eq!(
        client.manifest().services[1].summary.as_deref(),
        Some("3 tools")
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

struct ReentrantCallback {
    client: OnceLock<Arc<PluginClient>>,
}

impl ReentrantCallback {
    fn new() -> Self {
        Self {
            client: OnceLock::new(),
        }
    }

    fn set_client(&self, client: Arc<PluginClient>) {
        assert!(self.client.set(client).is_ok(), "client already set");
    }
}

#[async_trait]
impl HostCallback for ReentrantCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::InvokeTool(req)) => {
                let client = self
                    .client
                    .get()
                    .ok_or_else(|| RpcError::internal_error("client not initialized"))?;
                let out = client
                    .call_tool(&req.name, req.arguments, ToolCallOptions::default())
                    .await
                    .map_err(|err| RpcError::internal_error(err.to_string()))?;
                Ok(serde_json::to_value(HostInvokeToolResult {
                    content: out.content,
                    is_error: out.is_error,
                })
                .unwrap())
            }

            _ => Err(RpcError::method_not_found(method)),
        }
    }
}

struct DisconnectCallback {
    disconnected: Arc<Notify>,
}

#[async_trait]
impl HostCallback for DisconnectCallback {
    async fn handle_request(&self, method: &str, _params: Value) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(method))
    }

    async fn handle_disconnect(&self) {
        self.disconnected.notify_one();
    }
}

fn read_spawn_count(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .expect("read spawn log")
        .lines()
        .count()
}

fn assert_exhausted_lifecycle_events(
    rx: &mut mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    expected_plugin: &str,
) {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(events.len(), MAX_PLUGIN_RESTART_ATTEMPTS + 1);
    for attempt in 1..=MAX_PLUGIN_RESTART_ATTEMPTS {
        assert_eq!(
            events[attempt - 1],
            PluginLifecycleEvent::Restarting {
                plugin: expected_plugin.to_owned(),
                attempt,
                max_attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            }
        );
    }
    assert!(matches!(
        &events[MAX_PLUGIN_RESTART_ATTEMPTS],
        PluginLifecycleEvent::Unavailable { plugin, reason }
            if plugin == expected_plugin && !reason.is_empty()
    ));
}

async fn assert_unavailable_fast_fails(client: &Arc<PluginClient>, dir: &Path, count_file: &Path) {
    let fast_fail = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect_err("unavailable plugin should fast-fail");
    assert!(matches!(fast_fail, PluginError::Unavailable { .. }));
    assert_eq!(
        read_spawn_count(count_file),
        MAX_PLUGIN_RESTART_ATTEMPTS + 1
    );

    let tool = PluginTool::new(Arc::clone(client), client.manifest().tools[0].clone());
    let tool_err = tool
        .execute(&ToolContext::new(dir), json!({}))
        .await
        .expect_err("PluginTool should surface unavailable error");
    assert!(
        matches!(tool_err, ToolError::PreconditionFailed(ref msg) if msg.contains("/plugin reload")),
        "unexpected tool error: {tool_err:?}"
    );

    let cmd_err = client
        .invoke_command("ping", "", &PluginCommandContext::default(), None)
        .await
        .expect_err("unavailable plugin command should fast-fail");
    assert!(matches!(cmd_err, PluginError::Unavailable { .. }));
    assert!(cmd_err.to_string().contains("/plugin reload"));
    assert_eq!(
        read_spawn_count(count_file),
        MAX_PLUGIN_RESTART_ATTEMPTS + 1
    );
}

#[tokio::test]
async fn plugin_client_and_plugin_tool_propagate_file_changes() {
    let expected = FileChangeSnapshot {
        path: PathBuf::from("/tmp/edited.rs"),
        existed: true,
        staged_pre_path: Some(PathBuf::from("/tmp/ox-snap-demo")),
        pre_size_bytes: Some(12),
        pre_mode: Some(0o644),
        oversized: false,
        post_sha256: "deadbeef".into(),
    };
    let manifest = PluginManifest {
        tools: vec![ToolDefinition {
            name: "edit".into(),
            description: "edit file".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }],
        ..test_manifest("snapshot-plugin")
    };
    let reply_snapshot = expected.clone();
    let client = Arc::new(
        ScriptedPlugin::new(manifest.clone())
            .on_request("tool/call", move |_| {
                ScriptedReply::Result(
                    serde_json::to_value(ToolCallResult {
                        content: "edited".into(),
                        is_error: false,
                        display: None,
                        file_changes: vec![reply_snapshot.clone()],
                        context_tags: Vec::new(),
                    })
                    .expect("serialize tool result"),
                )
            })
            .connect()
            .await
            .expect("connect"),
    );

    let via_client = client
        .call_tool("edit", json!({}), ToolCallOptions::default())
        .await
        .expect("call_tool");
    assert_eq!(via_client.file_changes, vec![expected.clone()]);

    let tool = PluginTool::new(Arc::clone(&client), manifest.tools[0].clone());
    let via_tool = tool
        .execute(&ToolContext::new("/tmp"), json!({}))
        .await
        .expect("PluginTool::execute");
    assert_eq!(via_tool.file_changes, vec![expected]);
}

#[tokio::test]
async fn auth_resolve_crash_recovery_replays_normal_but_forbids_force_refresh() {
    let dir = tempdir().expect("tempdir");

    let normal_spawns = dir.path().join("normal-spawns");
    let normal_calls = dir.path().join("normal-calls");
    let normal_cfg = RestartPluginFixture::new("auth-normal", &normal_spawns)
        .crash_first_tool()
        .call_count_file(&normal_calls)
        .content_prefix("tok")
        .build();
    let normal_client = PluginClient::spawn(&normal_cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn normal")
        .with_restart_backoffs([Duration::ZERO; MAX_PLUGIN_RESTART_ATTEMPTS]);

    let resolved = normal_client
        .auth_resolve(&AuthResolveParams {
            provider: "primary".into(),
            wire: "openai".into(),
            force_refresh: false,
            account: None,
        })
        .await
        .expect("non-refresh auth_resolve should replay after crash");
    assert_eq!(resolved.token.as_deref(), Some("tok-2"));
    assert_eq!(read_spawn_count(&normal_spawns), 2);
    assert_eq!(read_spawn_count(&normal_calls), 2);
    normal_client.shutdown().await.expect("shutdown normal");

    let refresh_spawns = dir.path().join("refresh-spawns");
    let refresh_calls = dir.path().join("refresh-calls");
    let refresh_cfg = RestartPluginFixture::new("auth-refresh", &refresh_spawns)
        .crash_first_tool()
        .call_count_file(&refresh_calls)
        .content_prefix("tok")
        .build();
    let refresh_client = PluginClient::spawn(&refresh_cfg, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn refresh")
        .with_restart_backoffs([Duration::ZERO; MAX_PLUGIN_RESTART_ATTEMPTS]);

    let err = refresh_client
        .auth_resolve(&AuthResolveParams {
            provider: "primary".into(),
            wire: "openai".into(),
            force_refresh: true,
            account: None,
        })
        .await
        .expect_err("force_refresh auth_resolve must not replay after crash");
    assert!(
        matches!(err, PluginError::Closed | PluginError::Io(_)),
        "expected crash error, got {err:?}"
    );
    assert_eq!(read_spawn_count(&refresh_spawns), 2);
    assert_eq!(read_spawn_count(&refresh_calls), 1);
    refresh_client.shutdown().await.expect("shutdown refresh");
}

#[tokio::test(start_paused = true)]
async fn auth_login_status_and_logout_round_trip_and_support_cancellation() {
    let hang_login_seen = Arc::new(Notify::new());
    let client = connect_auth_rpc_peer(Arc::clone(&hang_login_seen)).await;

    let login = client
        .auth_login_cancellable(
            &AuthLoginParams {
                provider: Some("primary".into()),
                account: None,
                method: Some("slow".into()),
                no_browser: true,
            },
            None,
        )
        .await
        .expect("interactive auth_login must not hit default 50ms RPC timeout");
    assert!(login.authenticated);
    assert_eq!(login.account_id.as_deref(), Some("acct-1"));

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        hang_login_seen.notified().await;
        cancel_trigger.cancel();
    });
    let cancel_err = client
        .auth_login_cancellable(
            &AuthLoginParams {
                provider: Some("primary".into()),
                account: None,
                method: Some("hang".into()),
                no_browser: false,
            },
            Some(&cancel),
        )
        .await
        .expect_err("cancelled auth_login must fail");
    assert!(
        matches!(cancel_err, PluginError::Cancelled),
        "expected PluginError::Cancelled, got {cancel_err:?}"
    );

    let status = client
        .auth_status(&AuthAccountParams {
            provider: Some("primary".into()),
            account: None,
        })
        .await
        .expect("auth_status");
    assert!(status.authenticated);
    assert_eq!(status.detail.as_deref(), Some("active"));

    let logout = client
        .auth_logout(&AuthAccountParams {
            provider: Some("primary".into()),
            account: Some("work".into()),
        })
        .await
        .expect("auth_logout");
    assert!(logout.logged_out);
    assert_eq!(logout.message.as_deref(), Some("cleared"));
}

async fn connect_auth_rpc_peer(hang_login_seen: Arc<Notify>) -> PluginClient {
    let mut manifest = test_manifest("auth-rpc");
    manifest.capabilities.provider_auth = true;

    ScriptedPlugin::from_peer(
        Value::Null,
        Some(Duration::from_millis(50)),
        Arc::new(NoopHostCallback),
        move |mut peer| async move {
            while let Some(msg) = peer.read_message().await {
                let Some(method) = msg.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params").cloned().unwrap_or(Value::Null);

                match method {
                    "initialize" => {
                        peer.respond_ok(
                            &id,
                            serde_json::to_value(&manifest).expect("serialize manifest"),
                        )
                        .await;
                    }
                    METHOD_AUTH_LOGIN => {
                        let req: AuthLoginParams =
                            serde_json::from_value(params).expect("parse AuthLoginParams");
                        if req.method.as_deref() == Some("slow") {
                            // Exceed the 50ms default client timeout to verify auth_login disables
                            // per-RPC timeouts for interactive flows.
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            peer.respond_ok(
                                &id,
                                serde_json::to_value(AuthLoginResult {
                                    authenticated: true,
                                    account_id: Some("acct-1".into()),
                                    account_label: Some("user@example.com".into()),
                                    expires_at: Some(4_102_444_800),
                                    message: Some("signed in".into()),
                                })
                                .expect("serialize AuthLoginResult"),
                            )
                            .await;
                        } else {
                            hang_login_seen.notify_one();
                            let cancel_msg = peer.read_message().await.expect("cancel message");
                            assert_eq!(
                                cancel_msg.get("method").and_then(Value::as_str),
                                Some(CANCEL_REQUEST_METHOD)
                            );
                        }
                    }
                    METHOD_AUTH_STATUS => {
                        let req: AuthAccountParams =
                            serde_json::from_value(params).expect("parse AuthAccountParams");
                        assert_eq!(req.provider.as_deref(), Some("primary"));
                        peer.respond_ok(
                            &id,
                            serde_json::to_value(AuthStatusResult {
                                authenticated: true,
                                account_id: Some("acct-1".into()),
                                account_label: Some("user@example.com".into()),
                                expires_at: Some(4_102_444_800),
                                detail: Some("active".into()),
                            })
                            .expect("serialize AuthStatusResult"),
                        )
                        .await;
                    }
                    METHOD_AUTH_LOGOUT => {
                        let req: AuthAccountParams =
                            serde_json::from_value(params).expect("parse AuthAccountParams");
                        assert_eq!(req.account.as_deref(), Some("work"));
                        peer.respond_ok(
                            &id,
                            serde_json::to_value(AuthLogoutResult {
                                logged_out: true,
                                message: Some("cleared".into()),
                            })
                            .expect("serialize AuthLogoutResult"),
                        )
                        .await;
                    }
                    "shutdown" => {
                        peer.respond_ok(&id, json!({})).await;
                        break;
                    }
                    other => {
                        peer.respond_err(&id, &RpcError::method_not_found(other))
                            .await;
                    }
                }
            }
        },
    )
    .await
    .expect("connect peer")
}

#[tokio::test]
async fn plugin_manager_collect_prompt_sections_combines_static_dynamic_and_error_fallback() {
    let mut static_manifest = test_manifest("static-plugin");
    static_manifest.prompt_sections = vec![PromptSection::new("static_sec", "from manifest")];
    let static_client = Arc::new(
        ScriptedPlugin::new(static_manifest)
            .connect()
            .await
            .expect("connect static plugin"),
    );

    let mut dynamic_ok_manifest = test_manifest("dynamic-ok");
    dynamic_ok_manifest.capabilities.dynamic_prompt_sections = true;
    dynamic_ok_manifest.prompt_sections =
        vec![PromptSection::new("unused_fallback", "should not appear")];
    let dynamic_ok_client = Arc::new(
        ScriptedPlugin::new(dynamic_ok_manifest)
            .on_request("prompt/sections", |_| {
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "dyn_sec", "content": "from dynamic" }],
                    "context_tags": ["tag-a"],
                }))
            })
            .connect()
            .await
            .expect("connect dynamic-ok plugin"),
    );

    let mut dynamic_err_manifest = test_manifest("dynamic-err");
    dynamic_err_manifest.capabilities.dynamic_prompt_sections = true;
    dynamic_err_manifest.prompt_sections =
        vec![PromptSection::new("fallback_sec", "from fallback")];
    let dynamic_err_client = Arc::new(
        ScriptedPlugin::new(dynamic_err_manifest)
            .on_request("prompt/sections", |_| {
                ScriptedReply::Error(RpcError::internal_error("dynamic failure"))
            })
            .connect()
            .await
            .expect("connect dynamic-err plugin"),
    );

    let manager = PluginManager::from_clients(vec![
        Arc::clone(&static_client),
        Arc::clone(&dynamic_ok_client),
        Arc::clone(&dynamic_err_client),
    ]);

    let (sections, context_tags) = manager
        .collect_prompt_sections(&PromptSectionsParams::default())
        .await;

    assert_eq!(
        sections,
        vec![
            PromptSection::new("static_sec", "from manifest"),
            PromptSection::new("dyn_sec", "from dynamic"),
            PromptSection::new("fallback_sec", "from fallback"),
        ]
    );
    assert_eq!(context_tags, vec!["tag-a".to_owned()]);

    _ = static_client.shutdown().await;
    _ = dynamic_ok_client.shutdown().await;
    _ = dynamic_err_client.shutdown().await;
}
