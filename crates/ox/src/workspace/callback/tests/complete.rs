use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use indoc::{formatdoc, indoc};
use ox_core::agent::CancellationToken;
use ox_core::catalog::ModelCatalog;
use ox_core::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, StopReason, Wire,
};
use ox_core::config::{AgentProfile, ModelConfig};
use ox_core::hooks::{HookInput, HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    CompactionRpcParams, HOST_METHOD_COMPLETE, HostCallback, HostCompleteResult, PluginClient,
    RPC_INVALID_PARAMS, WireContentBlock, WireMessage, WireRole,
};
use ox_core::subagent::{
    AgentSpawner, ConfigModelResolver, InvokeSubagentTool, ModelResolver, ResolvedModelTarget,
    SpawnError,
};
use ox_core::test_support::{
    ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, error_turn, events_turn, stream_events_turn,
    text_turn,
};
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::{INTERNAL_ERROR, REQUEST_CANCELLED};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::{ReloadedRuntimeUpdate, SessionContextUpdate, WorkspaceHostCallback};
use super::CountingCallbackHandler;

#[tokio::test]
async fn workspace_host_callback_complete_forwards_request_and_concatenates_deltas() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        ResponseEvent::ReasoningDelta {
            text: "ignored".into(),
            signature: None,
            wire: None,
        },
        ResponseEvent::TextDelta("Hello, ".into()),
        ResponseEvent::TextDelta("world!".into()),
        ResponseEvent::Done(StopReason::EndTurn),
    ])]));
    let callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    );

    let val = callback
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({
                "prompt": "Summarize this",
                "system": "Be concise",
                "max_tokens": 512,
            }),
        )
        .await
        .expect("host/complete should succeed");
    let result: HostCompleteResult =
        serde_json::from_value(val).expect("deserialize completion result");
    assert_eq!(result.content, "Hello, world!");
    assert_eq!(result.stop_reason.as_deref(), Some("end_turn"));

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].model, TEST_MODEL);
    assert_eq!(recorded[0].system.as_deref(), Some("Be concise"));
    assert_eq!(recorded[0].max_output_tokens, Some(512));
    assert_eq!(recorded[0].messages, vec![Message::user("Summarize this")]);
    assert_eq!(recorded[0].tools, []);
}

#[tokio::test]
async fn workspace_host_callback_complete_accepts_a_raw_model_without_a_resolver() {
    let dir = TempDir::new().expect("create temp dir");
    let default_wire = Arc::new(ScriptedWire::from_turns([text_turn("bare-ok")]));
    let without_resolver = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&default_wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    );

    let both_err = without_resolver
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "hi", "profile": "fast", "model": "other" }),
        )
        .await
        .expect_err("setting both profile and model should fail");
    assert_eq!(both_err.code, RPC_INVALID_PARAMS);

    let no_resolver_profile_err = without_resolver
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "hi", "profile": "fast" }),
        )
        .await
        .expect_err("profile without resolver should fail");
    assert_eq!(no_resolver_profile_err.code, RPC_INVALID_PARAMS);

    let bare_val = without_resolver
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({
                "prompt": "classify",
                "model": "custom-wire-model",
                "reasoning_effort": "low",
                "max_tokens": 128,
            }),
        )
        .await
        .expect("bare model without resolver should succeed");
    let bare_res: HostCompleteResult =
        serde_json::from_value(bare_val).expect("deserialize bare result");
    assert_eq!(bare_res.content, "bare-ok");
    let bare_requests = default_wire.recorded_requests();
    assert_eq!(bare_requests.len(), 1);
    assert_eq!(bare_requests[0].model, "custom-wire-model");
    assert_eq!(
        bare_requests[0].reasoning_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(bare_requests[0].max_output_tokens, Some(128));
}

#[tokio::test]
async fn workspace_host_callback_complete_resolves_profile_and_inherited_effort() {
    let dir = TempDir::new().expect("create temp dir");
    let resolved_wire = Arc::new(ScriptedWire::from_turns([
        text_turn("profile-ok"),
        text_turn("inherited-ok"),
    ]));
    let fast_profile = AgentProfile {
        model: Some("fast-wire-model".to_owned()),
        ..Default::default()
    };
    let catalog = ModelCatalog::from_toml(&formatdoc! {r#"
        [[models]]
        id = "{TEST_MODEL}"
        provider_wire = "openai"
        context_window = 4096
        max_output_tokens = 512
        supports_reasoning = true
        supported_efforts = ["low", "high"]
    "#})
    .unwrap();
    let resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&resolved_wire) as Arc<dyn Wire>,
        None,
        ResolvedModelTarget {
            wire: Arc::clone(&resolved_wire) as Arc<dyn Wire>,
            model: TEST_MODEL.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: Some(4096),
            max_output_tokens: Some(512),
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        },
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::from([("fast".to_owned(), fast_profile)]),
        catalog,
    ));
    let with_resolver = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&resolved_wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        Some(resolver),
        None,
    );

    let profile_val = with_resolver
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({
                "prompt": "judge",
                "profile": "fast",
                "reasoning_effort": "low",
            }),
        )
        .await
        .expect("profile completion should succeed");
    let profile_res: HostCompleteResult =
        serde_json::from_value(profile_val).expect("deserialize profile result");

    let inherited_val = with_resolver
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "classify", "reasoning_effort": "max" }),
        )
        .await
        .expect("inherited completion should succeed");
    let inherited_res: HostCompleteResult =
        serde_json::from_value(inherited_val).expect("deserialize inherited result");

    let resolved_requests = resolved_wire.recorded_requests();
    assert_eq!(resolved_requests.len(), 2);
    assert_eq!(profile_res.content, "profile-ok");
    assert_eq!(resolved_requests[0].model, "fast-wire-model");
    assert_eq!(
        resolved_requests[0].reasoning_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(inherited_res.content, "inherited-ok");
    assert_eq!(resolved_requests[1].model, TEST_MODEL);
    assert_eq!(
        resolved_requests[1].reasoning_effort,
        Some(ReasoningEffort::High)
    );
    assert_eq!(resolved_requests[1].max_output_tokens, None);
}

#[tokio::test]
async fn host_complete_uses_updated_wire_model_and_resolver() {
    let dir = TempDir::new().expect("create temp dir");
    let wire_a = Arc::new(ScriptedWire::from_turns([text_turn("from-wire-a")]));
    let wire_b = Arc::new(ScriptedWire::from_turns([
        text_turn("from-wire-b-default"),
        text_turn("from-wire-b-profile"),
    ]));
    let wire_c = Arc::new(ScriptedWire::from_turns([
        text_turn("from-wire-c-default"),
        text_turn("from-wire-c-profile"),
    ]));
    let callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire_a) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    );

    assert_eq!(
        complete_prompt(&callback, json!({ "prompt": "step 1" })).await,
        "from-wire-a"
    );
    assert_eq!(wire_a.recorded_requests()[0].model, TEST_MODEL);

    let empty_tools = Arc::new(ToolRegistry::new());
    let reloaded_wire = Arc::clone(&wire_b) as Arc<dyn Wire>;
    callback.update_reloaded_runtime(ReloadedRuntimeUpdate {
        hooks: HookRunner::new(Vec::new()),
        tools: Arc::clone(&empty_tools),
        base_spawner: AgentSpawner::new(
            Arc::clone(&reloaded_wire),
            Arc::clone(&empty_tools),
            TEST_MODEL_ALT.to_owned(),
        ),
        team: None,
        trusted: Some(true),
        wire: reloaded_wire,
        model: TEST_MODEL_ALT.to_owned(),
        model_resolver: Some(test_profile_resolver(
            &wire_b,
            TEST_MODEL_ALT,
            "fast",
            "fast-b-model",
        )),
    });
    assert_complete_pair(
        &callback,
        &wire_b,
        json!({ "prompt": "step 2" }),
        json!({ "prompt": "step 3", "profile": "fast" }),
        ("from-wire-b-default", "from-wire-b-profile"),
        (TEST_MODEL_ALT, "fast-b-model"),
    )
    .await;

    let session_wire = Arc::clone(&wire_c) as Arc<dyn Wire>;
    callback.register_session(
        "session-c".to_owned(),
        SessionContextUpdate {
            workdir: dir.path().to_path_buf(),
            trusted: Some(true),
            hooks: ox_core::hooks::HookRunner::default(),
            tools: Arc::clone(&empty_tools),
            base_spawner: AgentSpawner::new(
                Arc::clone(&session_wire),
                empty_tools,
                "switched-c-model".to_owned(),
            ),
            team: None,
            mailbox: None,
            subagent_permission_handler: None,
            session_mode: Arc::new(RwLock::new(SessionMode::Plan)),
            wire: session_wire,
            model: "switched-c-model".to_owned(),
            model_resolver: Some(test_profile_resolver(
                &wire_c,
                "switched-c-model",
                "session-prof",
                "session-c-model",
            )),
        },
        Arc::new(CountingCallbackHandler {
            decision: PermissionDecision::Allow,
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    assert_complete_pair(
        &callback,
        &wire_c,
        json!({ "prompt": "step 4", "session_id": "session-c" }),
        json!({ "prompt": "step 5", "profile": "session-prof", "session_id": "session-c" }),
        ("from-wire-c-default", "from-wire-c-profile"),
        ("switched-c-model", "session-c-model"),
    )
    .await;
    assert_eq!(wire_a.recorded_requests().len(), 1);
}

#[tokio::test]
async fn workspace_host_callback_drives_ox_plugin_compaction_end_to_end() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn(indoc! {"
        <compaction-summary>
        ## Goal
        Ship fixes.
        </compaction-summary>"
    })]));
    let callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    ));

    let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
    let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
    let plugin_task =
        tokio::spawn(async move { ox_plugin_compaction::serve(plugin_rx, plugin_tx).await });

    let host_callback: Arc<dyn HostCallback> = callback;
    let client = PluginClient::from_io(
        host_rx,
        host_tx,
        json!({ "max_tokens": 1024 }),
        Duration::from_secs(5),
        host_callback,
    )
    .await
    .expect("initialize compaction plugin");
    assert!(client.manifest().compaction);

    let compacted = client
        .compact(&CompactionRpcParams {
            messages: vec![
                WireMessage {
                    role: WireRole::User,
                    content: vec![WireContentBlock::Text {
                        text: "Please fix the runtime bug".into(),
                    }],
                },
                WireMessage {
                    role: WireRole::Assistant,
                    content: vec![WireContentBlock::Text {
                        text: "Working on it now.".into(),
                    }],
                },
            ],
            previous_summary: None,
            previous_modified_files: Vec::new(),
            previous_read_files: Vec::new(),
            focus: Some("keep file paths".into()),
            hook_guidance: None,
            trigger: "manual".into(),
            model: TEST_MODEL.into(),
            cwd: Some(dir.path().to_path_buf()),
            trusted: Some(true),
            prompt_file: None,
            prompt_override: None,
            prompt_append: None,
            session_id: None,
        })
        .await
        .expect("compaction/compact should succeed via host/complete");
    assert!(compacted.summary.contains("Ship fixes."));
    assert!(!compacted.summary.contains("<compaction-summary>"));

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].model, TEST_MODEL);
    assert_eq!(recorded[0].max_output_tokens, Some(1024));
    assert!(recorded[0].system.is_some());

    client.shutdown().await.expect("shutdown compaction plugin");
    plugin_task
        .await
        .expect("join compaction plugin")
        .expect("compaction plugin exits cleanly");
}

#[tokio::test]
async fn workspace_host_callback_drives_ox_plugin_guard_end_to_end() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn(r#"{"ok": false, "reason": "Blocked dangerous bash command"}"#),
        text_turn(r#"{"ok": true, "systemMessage": "Agent check passed."}"#),
    ]));
    let callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
    let spawner = AgentSpawner::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        TEST_MODEL,
    );
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(InvokeSubagentTool::new(spawner.clone())));
    callback.set_tools(Arc::new(tools));
    callback.set_base_spawner(spawner);

    let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
    let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
    let plugin_task = tokio::spawn(async move {
        ox_plugin_guard::serve(
            plugin_rx,
            plugin_tx,
            ox_plugin_guard::GuardServerOptions::default(),
        )
        .await
    });

    let host_callback: Arc<dyn HostCallback> = callback;
    let client = PluginClient::from_io(
        host_rx,
        host_tx,
        json!({
            "rules": [
                {
                    "name": "bash-guard",
                    "event": "PreToolUse",
                    "kind": "prompt",
                    "matchers": ["bash"],
                    "prompt": "Check {{tool_name}}: {{tool_input}}"
                },
                {
                    "name": "stop-verifier",
                    "event": "Stop",
                    "kind": "agent",
                    "max_turns": 2,
                    "prompt": "Verify {{last_assistant_message}}"
                }
            ]
        }),
        Duration::from_secs(5),
        host_callback,
    )
    .await
    .expect("initialize guard plugin");
    assert_eq!(client.manifest().name, "ox-plugin-guard");
    assert_eq!(client.manifest().hooks.len(), 2);

    let pre_res = client
        .invoke_hook(&HookInput::pre_tool_use(
            dir.path(),
            "bash",
            json!({ "command": "rm -rf /" }),
        ))
        .await
        .expect("PreToolUse hook/invoke should succeed");
    assert!(pre_res.block);
    assert_eq!(
        pre_res.reason.as_deref(),
        Some("Blocked dangerous bash command")
    );

    let stop_res = client
        .invoke_hook(
            &HookInput::stop(dir.path())
                .with_last_assistant_message(Some("All tests pass.".into())),
        )
        .await
        .expect("Stop hook/invoke should succeed");
    assert!(!stop_res.block);
    assert_eq!(
        stop_res.system_message.as_deref(),
        Some("Agent check passed.")
    );

    client.shutdown().await.expect("shutdown guard plugin");
    plugin_task
        .await
        .expect("join guard plugin")
        .expect("guard plugin exits cleanly");
}

#[tokio::test]
async fn workspace_host_callback_complete_maps_resolver_errors_to_rpc_codes() {
    struct InternalErrorResolver;

    impl ModelResolver for InternalErrorResolver {
        fn resolve(
            &self,
            _profile: Option<&str>,
            _model: Option<&str>,
            _reasoning_effort: Option<ReasoningEffort>,
        ) -> Result<ResolvedModelTarget, SpawnError> {
            Err(SpawnError::WireError("tls init failed".to_owned()))
        }
    }

    let dir = TempDir::new().expect("create temp dir");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let broken_model = ModelConfig {
        provider: "missing-provider".to_owned(),
        model: TEST_MODEL.to_owned(),
        extends: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        pricing: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
    };
    let resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&wire),
        None,
        ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        },
        BTreeMap::new(),
        BTreeMap::from([("broken-alias".to_owned(), broken_model)]),
        BTreeMap::new(),
        ModelCatalog::default(),
    ));
    let callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire),
        TEST_MODEL.to_owned(),
        Some(resolver),
        None,
    );

    let invalid_cases = [
        (
            "unknown profile",
            json!({ "prompt": "hi", "profile": "missing-profile" }),
            "missing-profile",
        ),
        (
            "unknown provider",
            json!({ "prompt": "hi", "model": "broken-alias" }),
            "missing-provider",
        ),
    ];

    for (label, params, expected_substr) in invalid_cases {
        let err = callback
            .handle_request(HOST_METHOD_COMPLETE, params)
            .await
            .expect_err("resolver param error should fail");
        assert_eq!(err.code, RPC_INVALID_PARAMS, "case `{label}`");
        let message = &err.message;
        assert!(
            message.contains(expected_substr),
            "case `{label}`: expected {expected_substr:?} in {message:?}"
        );
    }

    let internal_callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        wire,
        TEST_MODEL.to_owned(),
        Some(Arc::new(InternalErrorResolver)),
        None,
    );
    let internal_err = internal_callback
        .handle_request(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "hi", "profile": "any" }),
        )
        .await
        .expect_err("non-param resolver error should fail");
    assert_eq!(internal_err.code, INTERNAL_ERROR);
    assert!(internal_err.message.contains("tls init failed"));
}

#[tokio::test]
async fn workspace_host_callback_complete_propagates_wire_and_stream_errors() {
    let dir = TempDir::new().expect("create temp dir");
    let wire = Arc::new(ScriptedWire::from_turns([
        error_turn(ClientError::StreamParse("connect boom".into())),
        stream_events_turn([
            Ok(ResponseEvent::TextDelta("partial".into())),
            Err(ClientError::StreamParse("mid-stream boom".into())),
        ]),
    ]));
    let callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        wire,
        TEST_MODEL.to_owned(),
        None,
        None,
    );

    let wire_err = callback
        .handle_request(HOST_METHOD_COMPLETE, json!({ "prompt": "one" }))
        .await
        .expect_err("wire error should return internal error");
    assert_eq!(wire_err.code, INTERNAL_ERROR);
    assert!(wire_err.message.contains("connect boom"));

    let stream_err = callback
        .handle_request(HOST_METHOD_COMPLETE, json!({ "prompt": "two" }))
        .await
        .expect_err("stream error should return internal error");
    assert_eq!(stream_err.code, INTERNAL_ERROR);
    assert!(stream_err.message.contains("mid-stream boom"));
}

async fn assert_complete_pair(
    callback: &WorkspaceHostCallback,
    wire: &ScriptedWire,
    first_params: Value,
    second_params: Value,
    expected_replies: (&str, &str),
    expected_models: (&str, &str),
) {
    assert_eq!(
        complete_prompt(callback, first_params).await,
        expected_replies.0
    );
    assert_eq!(
        complete_prompt(callback, second_params).await,
        expected_replies.1
    );
    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, expected_models.0);
    assert_eq!(requests[1].model, expected_models.1);
}

async fn complete_prompt(callback: &WorkspaceHostCallback, params: Value) -> String {
    let val = callback
        .handle_request(HOST_METHOD_COMPLETE, params)
        .await
        .expect("host/complete should succeed");
    serde_json::from_value::<HostCompleteResult>(val)
        .expect("deserialize HostCompleteResult")
        .content
}

fn test_profile_resolver(
    wire: &Arc<ScriptedWire>,
    default_model: &str,
    profile_name: &str,
    profile_model: &str,
) -> Arc<dyn ModelResolver> {
    let profile = AgentProfile {
        model: Some(profile_model.to_owned()),
        ..Default::default()
    };
    Arc::new(ConfigModelResolver::new(
        Arc::clone(wire) as Arc<dyn Wire>,
        None,
        ResolvedModelTarget {
            wire: Arc::clone(wire) as Arc<dyn Wire>,
            model: default_model.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        },
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::from([(profile_name.to_owned(), profile)]),
        ModelCatalog::default(),
    ))
}

struct PendingWire;

#[async_trait]
impl Wire for PendingWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn workspace_host_callback_complete_cancellable_honors_cancel_and_timeout_ms() {
    let dir = TempDir::new().expect("create temp dir");
    let wire: Arc<dyn Wire> = Arc::new(PendingWire);
    let callback = WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        wire,
        TEST_MODEL.to_owned(),
        None,
        None,
    );

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = callback
        .handle_request_cancellable(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "hi", "timeout_ms": 5000 }),
            cancel,
        )
        .await
        .expect_err("pre-cancelled host/complete should return REQUEST_CANCELLED");
    assert_eq!(cancelled.code, REQUEST_CANCELLED);

    let timed_out = callback
        .handle_request_cancellable(
            HOST_METHOD_COMPLETE,
            json!({ "prompt": "hi", "timeout_ms": 20 }),
            CancellationToken::new(),
        )
        .await
        .expect_err("timed-out host/complete should return INTERNAL_ERROR");
    assert_eq!(timed_out.code, INTERNAL_ERROR);
    let msg = &timed_out.message;
    assert!(
        msg.contains("completion timed out after")
            && msg.contains("budget=20ms")
            && msg.contains("stage=connect"),
        "unexpected timeout error: {msg}"
    );
}
