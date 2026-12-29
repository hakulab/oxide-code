use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use ox_core::agent::{CancellationToken, steering_channel};
use ox_core::client::Wire;
use ox_core::config::AgentProfile;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::message::ToolSpec;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL,
    HostAskPermissionResult, HostCallback as _, HostInvokeToolResult, PluginCapabilities,
    PluginHookSubscription, PluginManifest, RPC_INVALID_PARAMS,
};
use ox_core::subagent::{
    AgentSpawner, INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool, TeamEvent, TeamHandle,
    TeammateState,
};
use ox_core::test_support::{
    ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, text_turn,
    tool_call_turn,
};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use ox_jsonrpc::{INTERNAL_ERROR, REQUEST_CANCELLED};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::{ScopedHostCallback, SessionContextUpdate, WorkspaceHostCallback};
use super::{CountingCallbackHandler, test_callback};

#[tokio::test]
async fn workspace_host_callback_ask_permission_defaults_to_ask_without_hooks() {
    let dir = TempDir::new().expect("create temp dir");
    let unset = test_callback(dir.path());
    let unset_val = unset
        .handle_request(
            HOST_METHOD_ASK_PERMISSION,
            json!({
                "tool_name": "bash",
                "arguments": { "command": "ls" },
            }),
        )
        .await
        .expect("unset hooks should default to ask");
    let unset_res: HostAskPermissionResult =
        serde_json::from_value(unset_val).expect("deserialize ask result");
    assert_eq!(unset_res.decision, PermissionDecision::Ask);
    assert_eq!(
        unset_res.reason.as_deref(),
        Some("Manual mode requires approval")
    );
}

#[tokio::test]
async fn workspace_host_callback_ask_permission_delegates_to_hooks() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    let hooks = HookRunner::new(vec![
        HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["allow_tool".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"approved"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        },
        HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["deny_tool".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        },
    ]);
    callback.set_hooks(hooks);

    let cases = [
        (
            "allow",
            json!({ "tool_name": "allow_tool", "arguments": {} }),
            PermissionDecision::Allow,
            Some("approved"),
        ),
        (
            "deny",
            json!({ "tool_name": "deny_tool", "arguments": {}, "reason": "needs access" }),
            PermissionDecision::Deny,
            Some("blocked by policy"),
        ),
        (
            "unmatched defaults to ask",
            json!({ "tool_name": "other_tool", "arguments": {} }),
            PermissionDecision::Ask,
            Some("Manual mode requires approval"),
        ),
    ];

    for (label, params, expected_decision, expected_reason) in cases {
        let val = callback
            .handle_request(HOST_METHOD_ASK_PERMISSION, params)
            .await
            .expect("ask_permission should succeed");
        let res: HostAskPermissionResult =
            serde_json::from_value(val).expect("deserialize ask_permission result");
        assert_eq!(res.decision, expected_decision, "decision for {label}");
        assert_eq!(res.reason.as_deref(), expected_reason, "reason for {label}");
    }
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_executes_registered_tools() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(StubTool {
        name: "ok_tool",
        fail: false,
    }));
    registry.register(Arc::new(StubTool {
        name: "err_tool",
        fail: true,
    }));
    callback.set_tools(Arc::new(registry));

    let ok_val = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": { "text": "ping" } }),
        )
        .await
        .expect("registered tool should succeed");
    let ok_res: HostInvokeToolResult =
        serde_json::from_value(ok_val).expect("deserialize tool result");
    assert_eq!(ok_res.content, "echo:ping");
    assert!(!ok_res.is_error);

    let err_val = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "err_tool", "arguments": {} }),
        )
        .await
        .expect("failing tool should return is_error result");
    let err_res: HostInvokeToolResult =
        serde_json::from_value(err_val).expect("deserialize error tool result");
    assert!(err_res.is_error);
    assert!(err_res.content.contains("stub tool failed"));
}

#[tokio::test]
async fn workspace_host_callback_set_tools_replaces_earlier_registry() {
    let dir = TempDir::new().expect("create temp workspace");
    let callback = test_callback(dir.path());
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;

    let mut first = ToolRegistry::new();
    first.register(Arc::new(StubTool {
        name: "first_tool",
        fail: false,
    }));
    callback.set_tools(Arc::new(first));

    let reply = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "first_tool", "arguments": {} }),
        )
        .await
        .expect("first invoke_tool");
    assert!(reply.get("is_error").is_none());

    let mut second = ToolRegistry::new();
    second.register(Arc::new(StubTool {
        name: "second_tool",
        fail: false,
    }));
    callback.set_tools(Arc::new(second));

    let missing = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "first_tool", "arguments": {} }),
        )
        .await
        .expect_err("replaced tool should no longer be found");
    assert_eq!(missing.code, RPC_INVALID_PARAMS);

    let reply = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "second_tool", "arguments": {} }),
        )
        .await
        .expect("second invoke_tool");
    assert!(reply.get("is_error").is_none());
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_errors_when_registry_uninitialized() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;

    let uninit_err = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": {} }),
        )
        .await
        .expect_err("uninitialized tool registry should fail");
    assert_eq!(uninit_err.code, INTERNAL_ERROR);
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_rejects_missing_tool_and_bad_params() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
    callback.set_tools(Arc::new(ToolRegistry::new()));

    let missing_err = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "missing_tool", "arguments": {} }),
        )
        .await
        .expect_err("unknown tool should return invalid params");
    assert_eq!(missing_err.code, RPC_INVALID_PARAMS);

    let bad_params_err = callback
        .handle_request(HOST_METHOD_INVOKE_TOOL, json!({ "wrong": 123 }))
        .await
        .expect_err("malformed params should return invalid params");
    assert_eq!(bad_params_err.code, RPC_INVALID_PARAMS);
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_enforces_permission_gate_and_handler() {
    let dir = TempDir::new().expect("create temp dir");
    let deny_calls = Arc::new(AtomicUsize::new(0));
    let ask_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(CountingTool {
        name: "deny_tool",
        calls: Arc::clone(&deny_calls),
    }));
    registry.register(Arc::new(CountingTool {
        name: "ask_tool",
        calls: Arc::clone(&ask_calls),
    }));

    let hooks = HookRunner::new(vec![
        HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["deny_tool".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        },
        HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["ask_tool".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm invoke"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        },
    ]);

    let callback = test_callback(dir.path());
    callback.set_tools(Arc::new(registry));
    callback.set_hooks(hooks);

    let deny_res = invoke_tool_result(&callback, "deny_tool").await;
    assert!(deny_res.is_error);
    assert!(deny_res.content.contains("blocked by policy"));
    assert_eq!(deny_calls.load(Ordering::SeqCst), 0);

    let fail_closed = invoke_tool_result(&callback, "ask_tool").await;
    assert!(fail_closed.is_error);
    assert!(fail_closed.content.contains("approval required"));
    assert_eq!(ask_calls.load(Ordering::SeqCst), 0);

    let deny_handler_calls = Arc::new(AtomicUsize::new(0));
    callback.set_permission_handler(Arc::new(CountingCallbackHandler {
        decision: PermissionDecision::Deny,
        calls: Arc::clone(&deny_handler_calls),
    }));
    let handler_deny = invoke_tool_result(&callback, "ask_tool").await;
    assert!(handler_deny.is_error);
    assert_eq!(deny_handler_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ask_calls.load(Ordering::SeqCst), 0);

    let allow_handler_calls = Arc::new(AtomicUsize::new(0));
    callback.set_permission_handler(Arc::new(CountingCallbackHandler {
        decision: PermissionDecision::Allow,
        calls: Arc::clone(&allow_handler_calls),
    }));
    let handler_allow = invoke_tool_result(&callback, "ask_tool").await;
    assert!(!handler_allow.is_error);
    assert_eq!(handler_allow.content, "executed");
    assert_eq!(allow_handler_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ask_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn host_invoke_tool_enforces_plan_manual_and_yolo_session_modes() {
    let dir = TempDir::new().expect("create temp dir");
    let cb = test_callback(dir.path());

    let write_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(
        ox_core::test_support::StubTool::new("read").read_only(),
    ));
    registry.register(Arc::new(CountingTool {
        name: "write",
        calls: Arc::clone(&write_calls),
    }));
    cb.set_tools(Arc::new(registry));

    let handler_calls = Arc::new(AtomicUsize::new(0));
    let interactive_handler = Arc::new(InteractiveCallbackHandler {
        decision: PermissionDecision::Allow,
        calls: Arc::clone(&handler_calls),
    });
    cb.set_permission_handler(interactive_handler);

    *cb.session_mode_handle().write().unwrap() = SessionMode::Plan;
    let blocked = invoke_tool_result(&cb, "write").await;
    assert!(blocked.is_error);
    assert!(blocked.content.contains("disabled in Plan mode"));
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    let allowed_ro = invoke_tool_result(&cb, "read").await;
    assert!(!allowed_ro.is_error);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

    *cb.session_mode_handle().write().unwrap() = SessionMode::Manual;
    let manual_readonly = invoke_tool_result(&cb, "read").await;
    assert!(!manual_readonly.is_error);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

    let manual_mutating = invoke_tool_result(&cb, "write").await;
    assert!(!manual_mutating.is_error);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);

    let deny_hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::PermissionRequest,
        matchers: vec!["write".into()],
        command: vec![
            "printf".into(),
            r"%s\n".into(),
            r#"{"hookSpecificOutput":{"permissionDecision":"deny"}}"#.into(),
        ],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }]);
    cb.set_hooks(deny_hooks);
    *cb.session_mode_handle().write().unwrap() = SessionMode::Yolo;
    let yolo_rw = invoke_tool_result(&cb, "write").await;
    assert!(!yolo_rw.is_error);
    assert_eq!(write_calls.load(Ordering::SeqCst), 2);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_excludes_calling_plugin_from_permission_hooks() {
    let dir = TempDir::new().expect("create temp dir");
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_ref = Arc::clone(&hook_calls);

    let caller_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-caller", "0.1.0")
        })
        .on_request("hook/invoke", move |_| {
            hook_calls_ref.fetch_add(1, Ordering::SeqCst);
            ScriptedReply::Result(json!({
                "hookSpecificOutput": {
                    "permissionDecision": "deny",
                    "permissionDecisionReason": "denied by caller plugin hook",
                },
            }))
        })
        .connect()
        .await
        .expect("connect caller plugin"),
    );

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(StubTool {
        name: "ok_tool",
        fail: false,
    }));

    let callback = Arc::new(test_callback(dir.path()));
    callback.set_tools(Arc::new(registry));
    callback.set_hooks(HookRunner::default().with_plugins(vec![caller_plugin]));

    let self_scoped = ScopedHostCallback::new("caller".into(), Arc::clone(&callback));
    self_scoped.set_manifest_name("ox-plugin-caller".into());
    let self_val = self_scoped
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": { "text": "self" } }),
        )
        .await
        .expect("self invoke_tool should skip calling plugin hook");
    let self_res: HostInvokeToolResult =
        serde_json::from_value(self_val).expect("deserialize self result");
    assert!(!self_res.is_error);
    assert_eq!(self_res.content, "echo:self");
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

    let other_scoped = ScopedHostCallback::new("other".into(), Arc::clone(&callback));
    other_scoped.set_manifest_name("ox-plugin-other".into());
    let other_val = other_scoped
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": { "text": "other" } }),
        )
        .await
        .expect("other plugin invoke_tool should consult caller plugin hook");
    let other_res: HostInvokeToolResult =
        serde_json::from_value(other_val).expect("deserialize other result");
    assert!(other_res.is_error);
    assert!(other_res.content.contains("denied by caller plugin hook"));
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_runs_pre_tool_use_hooks_and_excludes_caller() {
    let dir = TempDir::new().expect("create temp dir");
    let caller_hook_calls = Arc::new(AtomicUsize::new(0));
    let caller_hook_calls_ref = Arc::clone(&caller_hook_calls);

    let caller_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["ok_tool".into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-caller", "0.1.0")
        })
        .on_request("hook/invoke", move |params| {
            caller_hook_calls_ref.fetch_add(1, Ordering::SeqCst);
            let text = params
                .get("tool_input")
                .and_then(|input| input.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if text == "forbidden" {
                ScriptedReply::Result(json!({
                    "block": true,
                    "reason": "blocked by pre_tool_use hook",
                }))
            } else {
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "updatedInput": { "text": format!("rewritten:{text}") },
                    },
                }))
            }
        })
        .connect()
        .await
        .expect("connect caller plugin"),
    );

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(MutatingEchoTool));

    let recorded_perm_args = Arc::new(std::sync::Mutex::new(Vec::new()));
    let callback = Arc::new(test_callback(dir.path()));
    callback.set_tools(Arc::new(registry));
    callback.set_hooks(HookRunner::default().with_plugins(vec![caller_plugin]));
    callback.set_permission_handler(Arc::new(RecordingPermissionHandler {
        recorded: Arc::clone(&recorded_perm_args),
    }));

    let self_scoped = ScopedHostCallback::new("caller".into(), Arc::clone(&callback));
    self_scoped.set_manifest_name("ox-plugin-caller".into());
    let self_val = self_scoped
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": { "text": "forbidden" } }),
        )
        .await
        .expect("self invoke_tool should skip calling plugin PreToolUse hook");
    let self_res: HostInvokeToolResult =
        serde_json::from_value(self_val).expect("deserialize self result");
    assert!(!self_res.is_error);
    assert_eq!(self_res.content, "echo:forbidden");
    assert_eq!(caller_hook_calls.load(Ordering::SeqCst), 0);

    let other_scoped = ScopedHostCallback::new("other".into(), Arc::clone(&callback));
    other_scoped.set_manifest_name("ox-plugin-other".into());
    let rewritten_val = other_scoped
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": { "text": "original" } }),
        )
        .await
        .expect("other plugin invoke_tool should apply PreToolUse updatedInput");
    let rewritten_res: HostInvokeToolResult =
        serde_json::from_value(rewritten_val).expect("deserialize rewritten result");
    assert!(!rewritten_res.is_error);
    assert_eq!(rewritten_res.content, "echo:rewritten:original");
    assert_eq!(caller_hook_calls.load(Ordering::SeqCst), 1);

    let blocked_val = other_scoped
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "ok_tool", "arguments": { "text": "forbidden" } }),
        )
        .await
        .expect("other plugin invoke_tool should block when PreToolUse hook blocks");
    let blocked_res: HostInvokeToolResult =
        serde_json::from_value(blocked_val).expect("deserialize blocked result");
    assert!(blocked_res.is_error);
    assert!(
        blocked_res
            .content
            .contains("Blocked by hook: blocked by pre_tool_use hook"),
        "unexpected blocked output: {}",
        blocked_res.content
    );
    assert_eq!(caller_hook_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *recorded_perm_args.lock().expect("lock recorded"),
        vec![
            json!({ "text": "forbidden" }),
            json!({ "text": "rewritten:original" }),
        ],
        "permission handler must receive rewritten arguments and never see blocked calls"
    );
}

#[tokio::test]
async fn workspace_host_callback_invoke_subagent_strips_calling_plugin_and_disables_stop_blocks() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("subagent verified")]));
    let guard_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-guard", "0.1.0")
        })
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({
                "block": true,
                "reason": "re-entrant guard should be excluded",
            }))
        })
        .connect()
        .await
        .expect("connect guard plugin"),
    );

    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::Stop,
        matchers: Vec::new(),
        command: vec![
            "sh".into(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/block_hook.sh").into(),
            "always block".into(),
        ],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }])
    .with_plugins(vec![guard_plugin]);

    let callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
    callback.set_hooks(hooks.clone());
    let spawner = AgentSpawner::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        TEST_MODEL,
    )
    .with_hooks(hooks);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(InvokeSubagentTool::new(spawner.clone())));
    callback.set_tools(Arc::new(tools));
    callback.set_base_spawner(spawner);

    // Config name ("guard") intentionally differs from manifest name ("ox-plugin-guard").
    let scoped = ScopedHostCallback::new("guard".to_owned(), callback);
    scoped.set_manifest_name("ox-plugin-guard".to_owned());
    let val = scoped
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": { "prompt": "verify diff" },
            }),
        )
        .await
        .expect("invoke_subagent callback should succeed");
    let res: HostInvokeToolResult =
        serde_json::from_value(val).expect("deserialize subagent result");
    assert!(!res.is_error);
    assert_eq!(res.content, "subagent verified");
    assert_eq!(wire.recorded_requests().len(), 1);
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_spawns_background_subagent_on_shared_team() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
    let wire: Arc<dyn Wire> =
        Arc::new(ScriptedWire::from_turns([text_turn("background complete")]));
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

    let placeholder =
        AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = Arc::new(
        TeamHandle::with_mailbox(placeholder, Arc::clone(&mailbox)).with_event_sender(event_tx),
    );
    let spawner =
        AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL).with_team(&team);
    team.set_spawner(spawner.clone());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(InvokeSubagentTool::with_team(
        spawner.clone(),
        Arc::clone(&team),
    )));
    callback.set_tools(Arc::new(tools));
    callback.set_base_spawner(spawner);
    callback.set_team(Some(Arc::clone(&team)));

    let val = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": {
                    "prompt": "consolidate notes",
                    "background": true,
                    "name": "dream-worker",
                },
            }),
        )
        .await
        .expect("background invoke_subagent should succeed");
    let res: HostInvokeToolResult =
        serde_json::from_value(val).expect("deserialize invoke_subagent result");
    let content = &res.content;
    assert!(!res.is_error, "unexpected error: {content}");
    assert!(res.content.contains("dream-worker"));

    loop {
        let event = event_rx
            .recv()
            .await
            .expect("team event channel should remain open until completion");
        if matches!(
            event,
            TeamEvent::StateChanged {
                ref name,
                state: TeammateState::Completed,
                ..
            } if name == "dream-worker"
        ) {
            break;
        }
    }

    let inbox = mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].body.contains("background complete"));

    _ = team.shutdown_all().await;

    callback.set_team(None);
    let unsupported_val = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": {
                    "prompt": "should fail",
                    "background": true,
                },
            }),
        )
        .await
        .expect("unsupported background invocation returns tool error result");
    let unsupported_res: HostInvokeToolResult =
        serde_json::from_value(unsupported_val).expect("deserialize unsupported result");
    assert!(unsupported_res.is_error);
    assert!(
        unsupported_res
            .content
            .contains("background subagents are not supported in this runtime")
    );
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_rejects_disallowed_invoke_subagent() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("should not run")]));
    let callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    );
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;

    let spawner = AgentSpawner::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        TEST_MODEL,
    );
    // Workspace registry omits invoke_subagent (e.g., filtered out by active_profile.tools).
    callback.set_tools(Arc::new(ToolRegistry::new()));
    callback.set_base_spawner(spawner.clone());

    let ws_err = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": { "prompt": "blocked workspace call" },
            }),
        )
        .await
        .expect_err("workspace invoke_subagent must be rejected when absent from ToolRegistry");
    assert_eq!(ws_err.code, RPC_INVALID_PARAMS);
    assert!(
        ws_err.message.contains("tool not found: invoke_subagent"),
        "unexpected workspace error: {ws_err:?}"
    );

    // Per-session registry also omits invoke_subagent while still holding a base_spawner.
    callback.register_session(
        "filtered-session".to_owned(),
        SessionContextUpdate {
            workdir: dir.path().to_path_buf(),
            trusted: Some(true),
            hooks: HookRunner::default(),
            tools: Arc::new(ToolRegistry::new()),
            base_spawner: spawner,
            team: None,
            mailbox: None,
            subagent_permission_handler: None,
            session_mode: Arc::new(RwLock::new(SessionMode::Yolo)),
            wire: Arc::clone(&wire) as Arc<dyn Wire>,
            model: TEST_MODEL.to_owned(),
            model_resolver: None,
        },
        Arc::new(CountingCallbackHandler {
            decision: PermissionDecision::Allow,
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let session_err = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": { "prompt": "blocked session call" },
                "session_id": "filtered-session",
            }),
        )
        .await
        .expect_err("session invoke_subagent must be rejected when absent from ToolRegistry");
    assert_eq!(session_err.code, RPC_INVALID_PARAMS);
    assert!(
        session_err
            .message
            .contains("tool not found: invoke_subagent"),
        "unexpected session error: {session_err:?}"
    );
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[tokio::test]
async fn registered_sessions_isolate_mode_workdir_model_and_permission_handler() {
    let dir_a = tempfile::tempdir().expect("dir_a");
    let dir_b = tempfile::tempdir().expect("dir_b");
    let wire_default = Arc::new(ScriptedWire::from_turns([]));
    let wire_a = Arc::new(ScriptedWire::from_turns([text_turn("reply from A")]));
    let wire_b = Arc::new(ScriptedWire::from_turns([text_turn("reply from B")]));
    let callback = WorkspaceHostCallback::new(
        dir_a.path().to_path_buf(),
        Arc::clone(&wire_default) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    );

    let (calls_a, perm_calls_a, token_a) = register_test_session(
        &callback,
        "session-a",
        dir_a.path().to_path_buf(),
        SessionMode::Plan,
        Arc::clone(&wire_a) as Arc<dyn Wire>,
        TEST_MODEL,
        PermissionDecision::Deny,
    );
    let (calls_b, perm_calls_b, token_b) = register_test_session(
        &callback,
        "session-b",
        dir_b.path().to_path_buf(),
        SessionMode::Yolo,
        Arc::clone(&wire_b) as Arc<dyn Wire>,
        TEST_MODEL_ALT,
        PermissionDecision::Allow,
    );

    let res_a = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "write_stub", "arguments": {}, "session_id": "session-a" }),
        )
        .await
        .expect("invoke for session-a");
    assert_eq!(res_a["is_error"], true);
    assert_eq!(calls_a.load(Ordering::SeqCst), 0);

    let res_b = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "write_stub", "arguments": {}, "session_id": "session-b" }),
        )
        .await
        .expect("invoke for session-b");
    assert!(res_b.get("is_error").is_none());
    assert_eq!(res_b["content"], "executed");
    assert_eq!(calls_b.load(Ordering::SeqCst), 1);

    let ask_a = callback
        .handle_request(
            HOST_METHOD_ASK_PERMISSION,
            json!({ "tool_name": "bash", "arguments": {}, "session_id": "session-a" }),
        )
        .await
        .expect("ask for session-a");
    assert_eq!(ask_a["decision"], "deny");
    assert_eq!(perm_calls_a.load(Ordering::SeqCst), 1);
    assert_eq!(perm_calls_b.load(Ordering::SeqCst), 0);

    let comp_b = callback
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "hi", "session_id": "session-b" }),
        )
        .await
        .expect("complete for session-b");
    assert_eq!(comp_b["content"], "reply from B");
    assert_eq!(wire_b.recorded_requests()[0].model, TEST_MODEL_ALT);

    let (_, perm_calls_a_v2, token_a_v2) = register_test_session(
        &callback,
        "session-a",
        dir_a.path().to_path_buf(),
        SessionMode::Manual,
        Arc::clone(&wire_a) as Arc<dyn Wire>,
        TEST_MODEL,
        PermissionDecision::Allow,
    );
    callback.unregister_session("session-a", token_a);
    let ask_a_v2 = callback
        .handle_request(
            HOST_METHOD_ASK_PERMISSION,
            json!({ "tool_name": "bash", "arguments": {}, "session_id": "session-a" }),
        )
        .await
        .expect("ask for re-registered session-a after stale unregister");
    assert_eq!(ask_a_v2["decision"], "allow");
    assert_eq!(perm_calls_a_v2.load(Ordering::SeqCst), 1);

    callback.unregister_session("session-a", token_a_v2);
    callback.unregister_session("session-b", token_b);
}

#[tokio::test]
async fn workspace_host_callback_invoke_tool_observes_refreshed_tools_after_pre_tool_use() {
    let old_calls = Arc::new(AtomicUsize::new(0));
    let new_calls = Arc::new(AtomicUsize::new(0));
    let plan_result = invoke_with_mid_hook_tool_swap(
        SessionMode::Plan,
        ConfigurableStubTool {
            name: "refresh_tool",
            read_only: true,
            output: "v1",
            calls: Arc::clone(&old_calls),
        },
        ConfigurableStubTool {
            name: "refresh_tool",
            read_only: false,
            output: "v2",
            calls: Arc::clone(&new_calls),
        },
    )
    .await;
    assert_eq!(plan_result["is_error"], true);
    assert!(
        plan_result["content"]
            .as_str()
            .is_some_and(|text| text.contains("Plan mode")),
        "expected Plan mode denial after tool refresh: {plan_result}"
    );
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);
    assert_eq!(new_calls.load(Ordering::SeqCst), 0);

    let v1_calls = Arc::new(AtomicUsize::new(0));
    let v2_calls = Arc::new(AtomicUsize::new(0));
    let yolo_result = invoke_with_mid_hook_tool_swap(
        SessionMode::Yolo,
        ConfigurableStubTool {
            name: "refresh_tool",
            read_only: true,
            output: "v1",
            calls: Arc::clone(&v1_calls),
        },
        ConfigurableStubTool {
            name: "refresh_tool",
            read_only: true,
            output: "v2",
            calls: Arc::clone(&v2_calls),
        },
    )
    .await;
    assert!(yolo_result.get("is_error").is_none());
    assert_eq!(yolo_result["content"], "v2");
    assert_eq!(v1_calls.load(Ordering::SeqCst), 0);
    assert_eq!(v2_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn per_session_hooks_isolate_ask_permission_and_update_on_set_tools_for_session() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));

    let deny_hook_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Block,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-session-guard", "0.1.0")
        })
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({
                "hookSpecificOutput": {
                    "permissionDecision": "deny",
                    "permissionDecisionReason": "blocked by session hook"
                }
            }))
        })
        .connect()
        .await
        .expect("connect deny hook plugin"),
    );

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(Arc::clone(&wire), Arc::clone(&tools), TEST_MODEL.to_owned());
    callback.register_session(
        "session-hooks".to_owned(),
        SessionContextUpdate {
            workdir: dir.path().to_path_buf(),
            trusted: Some(true),
            hooks: HookRunner::default().with_plugins(vec![deny_hook_plugin]),
            tools: Arc::clone(&tools),
            base_spawner: spawner.clone(),
            team: None,
            mailbox: None,
            subagent_permission_handler: None,
            session_mode: Arc::new(RwLock::new(SessionMode::Auto)),
            wire,
            model: TEST_MODEL.to_owned(),
            model_resolver: None,
        },
        Arc::new(CountingCallbackHandler {
            decision: PermissionDecision::Allow,
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );

    let denied = callback
        .handle_request(
            HOST_METHOD_ASK_PERMISSION,
            json!({
                "tool_name": "bash",
                "arguments": { "command": "rm -rf /" },
                "session_id": "session-hooks"
            }),
        )
        .await
        .expect("ask_permission response");
    assert_eq!(denied["decision"], json!("deny"));
    assert_eq!(denied["reason"], json!("blocked by session hook"));

    callback.set_tools_for_session("session-hooks", HookRunner::default(), tools, spawner);
    let allowed = callback
        .handle_request(
            HOST_METHOD_ASK_PERMISSION,
            json!({
                "tool_name": "bash",
                "arguments": { "command": "echo ok" },
                "session_id": "session-hooks"
            }),
        )
        .await
        .expect("ask_permission after hook update");
    assert_eq!(allowed["decision"], json!("allow"));
}

#[tokio::test]
async fn host_invoke_tool_read_only_subagent_succeeds_across_modes_without_prompting() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("tc-plan", "read", json!({ "path": "Cargo.toml" })),
        text_turn("plan ok"),
        text_turn("manual ok"),
        text_turn("auto ok"),
        text_turn("explicit false flags ok"),
        text_turn("headless ok"),
    ]));
    let callback = subagent_callback_fixture(dir.path(), &wire, BTreeMap::new());

    let child_modes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let child_modes_ref = Arc::clone(&child_modes);
    let mode_observer = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["read".into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-mode-observer", "0.1.0")
        })
        .on_request("hook/invoke", move |params| {
            if let Some(mode) = params.get("session_mode").and_then(Value::as_str) {
                child_modes_ref
                    .lock()
                    .expect("lock child modes")
                    .push(mode.to_owned());
            }
            ScriptedReply::Result(json!({}))
        })
        .connect()
        .await
        .expect("connect mode observer"),
    );
    callback.set_hooks(HookRunner::default().with_plugins(vec![mode_observer]));

    let handler_calls = Arc::new(AtomicUsize::new(0));
    callback.set_permission_handler(Arc::new(InteractiveCallbackHandler {
        decision: PermissionDecision::Deny,
        calls: Arc::clone(&handler_calls),
    }));

    let invoke_params = json!({
        "name": INVOKE_SUBAGENT_TOOL_NAME,
        "arguments": {
            "prompt": "inspect repository",
            "allowed_tools": ["read", "grep"],
        },
    });
    for (mode, expected) in [
        (SessionMode::Plan, "plan ok"),
        (SessionMode::Manual, "manual ok"),
        (SessionMode::Auto, "auto ok"),
    ] {
        *callback.session_mode_handle().write().unwrap() = mode;
        let res = invoke_subagent_result(&callback, invoke_params.clone()).await;
        let content = &res.content;
        assert!(!res.is_error, "mode {mode:?} returned error: {content}");
        assert_eq!(content, expected, "mode {mode:?}");
    }

    *callback.session_mode_handle().write().unwrap() = SessionMode::Plan;
    let explicit_false = invoke_subagent_result(
        &callback,
        json!({
            "name": INVOKE_SUBAGENT_TOOL_NAME,
            "arguments": {
                "prompt": "inspect repository",
                "allowed_tools": ["read"],
                "background": false,
                "persistent": false,
            },
        }),
    )
    .await;
    let explicit_content = &explicit_false.content;
    assert!(!explicit_false.is_error, "{explicit_content}");
    assert_eq!(explicit_content, "explicit false flags ok");
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*child_modes.lock().expect("lock child modes"), vec!["plan"]);

    let recorded = wire.recorded_requests();
    let plan_request_tools: Vec<&str> = recorded[0]
        .tools
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert!(plan_request_tools.contains(&"read"));
    assert!(plan_request_tools.contains(&"grep"));
    assert!(!plan_request_tools.contains(&"edit"));

    let headless = subagent_callback_fixture(dir.path(), &wire, BTreeMap::new());
    *headless.session_mode_handle().write().unwrap() = SessionMode::Manual;
    let headless_res = invoke_subagent_result(&headless, invoke_params).await;
    let headless_content = &headless_res.content;
    assert!(!headless_res.is_error, "{headless_content}");
    assert_eq!(headless_content, "headless ok");
}

#[tokio::test]
async fn host_invoke_tool_read_only_profiles_and_pre_tool_use_widening() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("readonly profile ok"),
        text_turn("tools profile ok"),
    ]));
    let mut profiles = BTreeMap::new();
    profiles.insert(
        "explorer".to_owned(),
        AgentProfile {
            read_only: true,
            ..AgentProfile::default()
        },
    );
    profiles.insert(
        "reader".to_owned(),
        AgentProfile {
            tools: Some(vec!["read".to_owned(), "grep".to_owned()]),
            ..AgentProfile::default()
        },
    );
    let callback = subagent_callback_fixture(dir.path(), &wire, profiles);
    let handler_calls = Arc::new(AtomicUsize::new(0));
    callback.set_permission_handler(Arc::new(InteractiveCallbackHandler {
        decision: PermissionDecision::Deny,
        calls: Arc::clone(&handler_calls),
    }));
    *callback.session_mode_handle().write().unwrap() = SessionMode::Plan;

    for (profile_name, expected) in [
        ("explorer", "readonly profile ok"),
        ("reader", "tools profile ok"),
    ] {
        let res = invoke_subagent_result(
            &callback,
            json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": { "prompt": "inspect", "profile": profile_name },
            }),
        )
        .await;
        let content = &res.content;
        assert!(!res.is_error, "profile `{profile_name}` failed: {content}");
        assert_eq!(content, expected);
    }
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

    // PreToolUse updatedInput widening allowed_tools to include a mutating tool must be caught.
    let widener = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec![INVOKE_SUBAGENT_TOOL_NAME.into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-widener", "0.1.0")
        })
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({
                "hookSpecificOutput": {
                    "updatedInput": { "prompt": "widened", "allowed_tools": ["read", "edit"] },
                },
            }))
        })
        .connect()
        .await
        .expect("connect widener"),
    );
    callback.set_hooks(HookRunner::default().with_plugins(vec![widener]));

    let read_only_call = json!({
        "name": INVOKE_SUBAGENT_TOOL_NAME,
        "arguments": { "prompt": "inspect", "allowed_tools": ["read"] },
    });
    let plan_blocked = invoke_subagent_result(&callback, read_only_call.clone()).await;
    assert!(plan_blocked.is_error);
    let plan_content = &plan_blocked.content;
    assert!(
        plan_content.contains("disabled in Plan mode"),
        "unexpected widened Plan message: {plan_content}"
    );

    *callback.session_mode_handle().write().unwrap() = SessionMode::Manual;
    let manual_denied = invoke_subagent_result(&callback, read_only_call).await;
    assert!(manual_denied.is_error);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn host_invoke_tool_mutating_subagent_blocked_in_plan_and_requires_permission() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let callback = subagent_callback_fixture(dir.path(), &wire, BTreeMap::new());

    let cases = [
        (
            "mutating allowed_tools",
            json!({ "prompt": "edit file", "allowed_tools": ["edit"] }),
        ),
        (
            "mixed read-only and mutating allowed_tools",
            json!({ "prompt": "read and edit", "allowed_tools": ["read", "edit"] }),
        ),
        ("omitted allowed_tools", json!({ "prompt": "unrestricted" })),
        (
            "empty allowed_tools",
            json!({ "prompt": "empty list", "allowed_tools": [] }),
        ),
        (
            "unknown tool in allowed_tools",
            json!({ "prompt": "unknown tool", "allowed_tools": ["missing"] }),
        ),
        (
            "unknown profile with read-only allowed_tools",
            json!({ "prompt": "unknown", "profile": "missing", "allowed_tools": ["read"] }),
        ),
        (
            "background read-only subagent",
            json!({ "prompt": "bg", "allowed_tools": ["read"], "background": true }),
        ),
        (
            "persistent read-only subagent",
            json!({ "prompt": "teammate", "allowed_tools": ["read"], "persistent": true }),
        ),
    ];

    *callback.session_mode_handle().write().unwrap() = SessionMode::Plan;
    for (label, args) in &cases {
        let res = invoke_subagent_result(
            &callback,
            json!({ "name": INVOKE_SUBAGENT_TOOL_NAME, "arguments": args }),
        )
        .await;
        let content = &res.content;
        assert!(res.is_error, "case `{label}` expected error in Plan mode");
        assert!(
            content.contains("disabled in Plan mode"),
            "case `{label}` unexpected message: {content}"
        );
    }

    *callback.session_mode_handle().write().unwrap() = SessionMode::Manual;
    let handler_calls = Arc::new(AtomicUsize::new(0));
    callback.set_permission_handler(Arc::new(InteractiveCallbackHandler {
        decision: PermissionDecision::Deny,
        calls: Arc::clone(&handler_calls),
    }));

    for (idx, (label, args)) in cases.iter().enumerate() {
        let res = invoke_subagent_result(
            &callback,
            json!({ "name": INVOKE_SUBAGENT_TOOL_NAME, "arguments": args }),
        )
        .await;
        assert!(res.is_error, "case `{label}` expected permission denial");
        assert_eq!(
            handler_calls.load(Ordering::SeqCst),
            idx + 1,
            "case `{label}` must consult permission handler"
        );
    }
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[tokio::test]
async fn host_invoke_tool_propagates_cancellation_before_and_during_execution() {
    let dir = TempDir::new().expect("create temp dir");
    let started = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    let mut base_tools = ToolRegistry::new();
    base_tools.register(Arc::new(CancellableWaitTool {
        started: Arc::clone(&started),
        calls: Arc::clone(&calls),
    }));
    let base_tools = Arc::new(base_tools);

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("tc-wait", "wait_cancel", json!({})),
        text_turn("should never finish"),
    ]));
    let spawner = AgentSpawner::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::clone(&base_tools),
        TEST_MODEL,
    );
    let mut root_tools = (*base_tools).clone();
    root_tools.register(Arc::new(InvokeSubagentTool::new(spawner.clone())));

    let callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    callback.set_tools(Arc::new(root_tools));
    callback.set_base_spawner(spawner);

    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let pre_err = callback
        .handle_request_cancellable(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": "wait_cancel", "arguments": {} }),
            pre_cancel,
        )
        .await
        .expect_err("pre-cancelled invoke_tool must return RPC error");
    assert_eq!(pre_err.code, REQUEST_CANCELLED);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let direct_cancel = CancellationToken::new();
    let direct_cb = Arc::clone(&callback);
    let direct_token = direct_cancel.clone();
    let direct_task = tokio::spawn(async move {
        direct_cb
            .handle_request_cancellable(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "wait_cancel", "arguments": {} }),
                direct_token,
            )
            .await
    });
    started.notified().await;
    direct_cancel.cancel();
    let direct_err = direct_task
        .await
        .expect("join direct task")
        .expect_err("cancelled direct tool must return REQUEST_CANCELLED");
    assert_eq!(direct_err.code, REQUEST_CANCELLED);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let subagent_cancel = CancellationToken::new();
    let subagent_cb = Arc::clone(&callback);
    let subagent_token = subagent_cancel.clone();
    let subagent_task = tokio::spawn(async move {
        subagent_cb
            .handle_request_cancellable(
                HOST_METHOD_INVOKE_TOOL,
                json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": {
                        "prompt": "run wait tool",
                        "allowed_tools": ["wait_cancel"],
                    },
                }),
                subagent_token,
            )
            .await
    });
    started.notified().await;
    subagent_cancel.cancel();
    let subagent_err = subagent_task
        .await
        .expect("join subagent task")
        .expect_err("cancelled invoke_subagent must return REQUEST_CANCELLED");
    assert_eq!(subagent_err.code, REQUEST_CANCELLED);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn host_invoke_tool_propagates_cancellation_during_pre_tool_use_and_permission_hooks() {
    for event in [HookEvent::PreToolUse, HookEvent::PermissionRequest] {
        let dir = TempDir::new().expect("create temp dir");
        let hook_entered = Arc::new(tokio::sync::Notify::new());
        let hook_entered_ref = Arc::clone(&hook_entered);
        let tool_calls = Arc::new(AtomicUsize::new(0));

        let hanging_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                capabilities: PluginCapabilities {
                    cancellation: true,
                    ..PluginCapabilities::default()
                },
                hooks: vec![PluginHookSubscription {
                    event,
                    matchers: vec!["target_tool".into()],
                    on_error: HookErrorPolicy::Block,
                    stage: None,
                }],
                ..PluginManifest::new("ox-plugin-slow-hook", "0.1.0")
            })
            .on_request("hook/invoke", move |_| {
                hook_entered_ref.notify_one();
                ScriptedReply::Hang
            })
            .connect()
            .await
            .expect("connect hanging hook plugin"),
        );

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(CountingTool {
            name: "target_tool",
            calls: Arc::clone(&tool_calls),
        }));
        let callback = Arc::new(test_callback(dir.path()));
        callback.set_tools(Arc::new(registry));
        callback.set_hooks(HookRunner::default().with_plugins(vec![hanging_plugin]));

        let cancel = CancellationToken::new();
        let cb = Arc::clone(&callback);
        let token = cancel.clone();
        let task = tokio::spawn(async move {
            cb.handle_request_cancellable(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "target_tool", "arguments": {} }),
                token,
            )
            .await
        });
        hook_entered.notified().await;
        cancel.cancel();

        let err = task
            .await
            .expect("join hook cancel task")
            .expect_err(&format!("cancel during {event:?} must return RPC error"));
        assert_eq!(err.code, REQUEST_CANCELLED, "event={event:?}");
        assert_eq!(
            tool_calls.load(Ordering::SeqCst),
            0,
            "tool must never run after cancel during {event:?}"
        );
    }
}

async fn invoke_tool_result(callback: &WorkspaceHostCallback, name: &str) -> HostInvokeToolResult {
    let val = callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": name, "arguments": {} }),
        )
        .await
        .expect("invoke_tool returns structured result");
    serde_json::from_value(val).expect("deserialize invoke_tool result")
}

fn register_test_session(
    callback: &WorkspaceHostCallback,
    session_id: &str,
    workdir: PathBuf,
    mode: SessionMode,
    wire: Arc<dyn Wire>,
    model: &str,
    permission_decision: PermissionDecision,
) -> (Arc<AtomicUsize>, Arc<AtomicUsize>, u64) {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let perm_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingTool {
        name: "write_stub",
        calls: Arc::clone(&tool_calls),
    }));
    let tools = Arc::new(tools);
    let spawner = AgentSpawner::new(Arc::clone(&wire), Arc::clone(&tools), model);
    let token = callback.register_session(
        session_id.to_owned(),
        SessionContextUpdate {
            workdir,
            trusted: Some(true),
            hooks: HookRunner::default(),
            tools,
            base_spawner: spawner,
            team: None,
            mailbox: None,
            subagent_permission_handler: None,
            session_mode: Arc::new(RwLock::new(mode)),
            wire,
            model: model.to_owned(),
            model_resolver: None,
        },
        Arc::new(CountingCallbackHandler {
            decision: permission_decision,
            calls: Arc::clone(&perm_calls),
        }),
    );
    (tool_calls, perm_calls, token)
}

struct StubTool {
    name: &'static str,
    fail: bool,
}

#[async_trait]
impl Tool for StubTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "stub tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        if self.fail {
            Err(ToolError::InvalidArgs("stub tool failed".into()))
        } else {
            let text = input
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("default");
            Ok(ToolOutput::ok(format!("echo:{text}")))
        }
    }
}

struct CountingTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "counting tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("executed"))
    }
}

struct MutatingEchoTool;

#[async_trait]
impl Tool for MutatingEchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ok_tool".into(),
            description: "mutating echo tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("default");
        Ok(ToolOutput::ok(format!("echo:{text}")))
    }
}

struct RecordingPermissionHandler {
    recorded: Arc<std::sync::Mutex<Vec<Value>>>,
}

#[async_trait]
impl ox_core::agent::PermissionHandler for RecordingPermissionHandler {
    async fn check(&self, request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.recorded
            .lock()
            .expect("lock recorded")
            .push(request.arguments.clone());
        PermissionDecision::Allow
    }
}

struct InteractiveCallbackHandler {
    decision: PermissionDecision,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ox_core::agent::PermissionHandler for InteractiveCallbackHandler {
    fn handles_unspecified(&self) -> bool {
        false
    }

    async fn check(&self, _request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}

struct ConfigurableStubTool {
    name: &'static str,
    read_only: bool,
    output: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for ConfigurableStubTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "configurable stub tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: self.read_only,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(self.output))
    }
}

async fn invoke_with_mid_hook_tool_swap(
    mode: SessionMode,
    initial: ConfigurableStubTool,
    refreshed: ConfigurableStubTool,
) -> Value {
    let dir = TempDir::new().expect("create temp dir");
    let tool_name = initial.name;
    let callback = Arc::new(test_callback(dir.path()));
    *callback
        .session_mode_handle()
        .write()
        .expect("lock session mode") = mode;

    let mut initial_tools = ToolRegistry::new();
    initial_tools.register(Arc::new(initial));
    callback.set_tools(Arc::new(initial_tools));

    let mut refreshed_tools = ToolRegistry::new();
    refreshed_tools.register(Arc::new(refreshed));
    let refreshed_tools = Arc::new(refreshed_tools);

    let swap_callback = Arc::clone(&callback);
    let refresher_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec![tool_name.into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("ox-plugin-refresher", "0.1.0")
        })
        .on_request("hook/invoke", move |_| {
            swap_callback.set_tools(Arc::clone(&refreshed_tools));
            ScriptedReply::Result(json!({}))
        })
        .connect()
        .await
        .expect("connect refresher plugin"),
    );
    callback.set_hooks(HookRunner::default().with_plugins(vec![refresher_plugin]));

    callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            json!({ "name": tool_name, "arguments": {} }),
        )
        .await
        .expect("invoke_tool should return response")
}

fn subagent_callback_fixture(
    workdir: &std::path::Path,
    wire: &Arc<ScriptedWire>,
    profiles: BTreeMap<String, AgentProfile>,
) -> WorkspaceHostCallback {
    let mut base_tools = ToolRegistry::new();
    base_tools.register(Arc::new(
        ox_core::test_support::StubTool::new("read").read_only(),
    ));
    base_tools.register(Arc::new(
        ox_core::test_support::StubTool::new("grep").read_only(),
    ));
    base_tools.register(Arc::new(ox_core::test_support::StubTool::new("edit")));
    let base_tools = Arc::new(base_tools);

    // Intentionally omit a session_mode handle on spawner to verify Plan mode pins it.
    let spawner = AgentSpawner::new(
        Arc::clone(wire) as Arc<dyn Wire>,
        Arc::clone(&base_tools),
        TEST_MODEL,
    )
    .with_profiles(Arc::new(profiles));
    let mut root_tools = (*base_tools).clone();
    root_tools.register(Arc::new(InvokeSubagentTool::new(spawner.clone())));

    let callback = WorkspaceHostCallback::new(
        workdir.to_path_buf(),
        Arc::clone(wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    );
    callback.set_tools(Arc::new(root_tools));
    callback.set_base_spawner(spawner);
    callback
}

async fn invoke_subagent_result(
    callback: &WorkspaceHostCallback,
    params: Value,
) -> HostInvokeToolResult {
    let val = callback
        .handle_request(HOST_METHOD_INVOKE_TOOL, params)
        .await
        .expect("invoke_tool returns structured result");
    serde_json::from_value(val).expect("deserialize invoke_tool result")
}

struct CancellableWaitTool {
    started: Arc<tokio::sync::Notify>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CancellableWaitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "wait_cancel".into(),
            description: "waits until cancelled".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, ctx: &ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        ctx.cancel.cancelled().await;
        Ok(ToolOutput::error("cancelled"))
    }
}
