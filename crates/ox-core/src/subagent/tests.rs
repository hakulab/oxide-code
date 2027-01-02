use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Barrier, Notify};

use super::*;
use crate::agent::{AgentStopReason, CancellationToken, ROOT_AGENT_ID, steering_channel};
use crate::catalog::ModelCatalog;
use crate::client::{ClientError, ResponseEvent, StopReason};
use crate::config::{AgentProfile, ModelConfig, ProviderConfig, ProviderWire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, PermissionDecision};
use crate::mailbox::{AgentMailbox, ROOT_PEER_ID, SendMessageTool};
use crate::message::ToolSpec;
use crate::permissions::SessionMode;
use crate::plugin::{PluginManager, PluginManifest, ToolDefinition, register_plugin_tools};
use crate::test_support::{
    RoutingWire, ScriptedPlugin, ScriptedReply, ScriptedWire, SessionSeed, StubTool, TEST_MODEL,
    TEST_MODEL_ALT, command_hook, error_turn, events_turn, find_tool_result, hook_response,
    mock_hook_command, test_manifest, test_provider_config, text_turn, text_turn_with_usage,
    tool_call_turn,
};
use crate::tools::{EXIT_PLAN_MODE_TOOL_NAME, LOAD_TOOL_SCHEMAS_NAME, Tool, ToolError, ToolOutput};

#[tokio::test]
async fn spawn_fresh_oneshot_collects_text_and_usage() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "done!", 12, 8,
    )]));
    let tools = Arc::new(stub_registry(&["read", "write"]));
    let spawner = AgentSpawner::new(wire.clone(), tools, TEST_MODEL);

    let spec = SpawnSpec::new("summarize repo", dir.path());
    let result = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();

    assert_eq!(result.text, "done!");
    assert_eq!(result.turns, 1);
    assert_eq!(
        result.stop_reason,
        AgentStopReason::Completed(StopReason::EndTurn)
    );
    assert_eq!(result.usage.input_tokens, 12);
    assert_eq!(result.usage.output_tokens, 8);
    assert_eq!(result.messages, Vec::<Message>::new());

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, TEST_MODEL);
    assert_eq!(requests[0].messages.len(), 1);
}

#[tokio::test]
async fn spawn_fork_persistent_preserves_history_and_overrides() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "continued",
        20,
        10,
    )]));
    let tools = Arc::new(stub_registry(&["read", "write", "edit", "bash"]));
    let spawner = AgentSpawner::new(wire.clone(), tools, TEST_MODEL)
        .with_max_turns(Some(4))
        .with_hooks(HookRunner::default());

    let mut spec = SpawnSpec::new("next step", dir.path());
    spec.context = SpawnContext::Fork(vec![Message::user("prior turn")]);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.model = Some(TEST_MODEL_ALT.to_owned());
    spec.system_prompt = Some("be concise".to_owned());
    spec.allowed_tools = Some(vec!["read".to_owned()]);
    spec.max_turns = Some(2);

    let result = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();

    assert_eq!(result.text, "continued");
    assert_eq!(result.messages.len(), 3);

    let requests = wire.recorded_requests();
    assert_eq!(requests[0].model, TEST_MODEL_ALT);
    let system = requests[0]
        .system
        .as_deref()
        .expect("forked system prompt should be present");
    assert!(system.starts_with("be concise\n\n## Tool Restrictions\n"));
    assert!(system.contains("This forked session has a restricted tool set."));
    assert!(system.contains("`bash`"));
    assert!(system.contains("`edit`"));
    assert!(system.contains("`write`"));
    assert!(!system.contains("`read`"));
    let tool_names: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["read"]);
}

#[tokio::test]
async fn ephemeral_subagent_isolates_turn_telemetry_but_preserves_parent_tool_and_stop_hooks() {
    let dir = tempdir().unwrap();
    let pre = dir.path().join("pre");
    let post = dir.path().join("post");
    let stop = dir.path().join("stop");
    let turn = dir.path().join("turn");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({})),
        text_turn_with_usage("done", 2, 1),
    ]));
    let hooks = HookRunner::new(vec![
        capture_hook(HookEvent::PreToolUse, &pre),
        capture_hook(HookEvent::PostToolUse, &post),
        capture_hook(HookEvent::SubagentStop, &stop),
        capture_hook(HookEvent::TurnEnd, &turn),
    ]);

    let mut spawner =
        AgentSpawner::new(wire.clone(), Arc::new(stub_registry(&["read"])), TEST_MODEL)
            .with_session_mode_handle(Arc::new(RwLock::new(SessionMode::Yolo)))
            .with_hooks(hooks);
    spawner.session_id = Some("parent-session-42".to_owned());

    let result = spawner
        .spawn(
            SpawnSpec::new("say hi", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(result.text, "done");

    for path in [&pre, &post, &stop] {
        assert_eq!(recorded_hook(path)["session_id"], "parent-session-42");
    }
    assert_eq!(recorded_hook(&stop)["last_assistant_message"], "done");
    let telemetry = recorded_hook(&turn);
    let key = telemetry["session_id"].as_str().unwrap();
    assert!(key.starts_with("subagent-"));
    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    for req in requests {
        assert_eq!(req.prompt_cache_key.as_deref(), Some(key));
    }
}

#[tokio::test]
async fn spawn_enforces_max_depth() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::empty());
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, TEST_MODEL)
        .with_max_depth(2)
        .with_depth(2);

    let err = spawner
        .spawn(
            SpawnSpec::new("recurse", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        SpawnError::MaxDepthExceeded {
            depth: 2,
            max_depth: 2,
        }
    );
}

#[tokio::test]
async fn spawn_propagates_wire_error() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([error_turn(
        ClientError::StreamParse("boom".to_owned()),
    )]));
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, TEST_MODEL);

    let err = spawner
        .spawn(
            SpawnSpec::new("fail", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SpawnError::AgentError(msg) if msg.contains("boom")));
}

#[tokio::test]
async fn invoke_subagent_tool_runs_and_enforces_nested_depth() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_nested",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "go deeper" }),
        ),
        text_turn_with_usage("handled depth limit", 5, 3),
    ]));

    let mut base_tools = stub_registry(&["read", "write", "edit", "bash"]);
    let spawner = AgentSpawner::new(
        wire.clone(),
        Arc::new(stub_registry(&["read", "write", "edit", "bash"])),
        TEST_MODEL,
    )
    .with_max_depth(1);
    base_tools.register(Arc::new(InvokeSubagentTool::new(spawner)));

    let root_spawner = AgentSpawner::new(wire, Arc::new(base_tools), TEST_MODEL).with_max_depth(1);
    let tool = InvokeSubagentTool::new(root_spawner);

    assert_eq!(tool.spec().name, INVOKE_SUBAGENT_TOOL_NAME);

    let ctx = ToolContext::new(dir.path());
    let output = tool
        .execute(
            &ctx,
            json!({
                "prompt": "outer task",
                "model": TEST_MODEL,
                "system_prompt": "delegate if needed",
                "allowed_tools": ["invoke_subagent", "read"],
                "max_turns": 3
            }),
        )
        .await
        .unwrap();

    assert!(!output.is_error);
    assert_eq!(output.content, "handled depth limit");
}

#[tokio::test]
async fn invoke_subagent_tool_rejects_invalid_args_and_returns_depth_error() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::empty());
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, TEST_MODEL)
        .with_max_depth(1)
        .with_depth(1);
    let tool = InvokeSubagentTool::new(spawner);
    let ctx = ToolContext::new(dir.path());

    let invalid_cases = [
        ("blank prompt", json!({ "prompt": "   " })),
        ("zero max_turns", json!({ "prompt": "hi", "max_turns": 0 })),
        ("unknown field", json!({ "prompt": "hi", "extra": true })),
    ];
    for (label, args) in invalid_cases {
        let err = tool.execute(&ctx, args).await.expect_err(label);
        assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
    }

    let depth_out = tool
        .execute(&ctx, json!({ "prompt": "blocked" }))
        .await
        .unwrap();
    assert!(depth_out.is_error);
    assert!(depth_out.content.contains("depth limit reached"));
}

#[test]
fn config_model_resolver_resolves_profiles_cross_provider_wires_and_clamping() {
    let parent_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::empty());
    let resolver = test_config_resolver(Arc::clone(&parent_wire));

    let inherited = resolver
        .resolve(None, None, Some(ReasoningEffort::Xhigh))
        .expect("default target");
    assert!(Arc::ptr_eq(&inherited.wire, &parent_wire));
    assert_eq!(inherited.model, "parent-model");
    assert_eq!(inherited.reasoning_effort, Some(ReasoningEffort::Medium));

    let same = resolver
        .resolve(Some("local"), None, None)
        .expect("same-provider profile");
    assert!(Arc::ptr_eq(&same.wire, &parent_wire));
    assert_eq!(same.max_output_tokens, Some(1024));
    assert_eq!(same.reasoning_effort, Some(ReasoningEffort::Medium));

    let cross_first = resolver
        .resolve(Some("fast"), None, None)
        .expect("cross-provider profile");
    assert!(!Arc::ptr_eq(&cross_first.wire, &parent_wire));
    assert_eq!(cross_first.model, "alt-fast");
    assert_eq!(cross_first.max_output_tokens, Some(4096));
    assert_eq!(cross_first.context_window, Some(200_000));
    assert_eq!(cross_first.reasoning_effort, Some(ReasoningEffort::Low));

    let cross_second = resolver
        .resolve(Some("fast"), None, Some(ReasoningEffort::Max))
        .expect("cached cross-provider wire");
    assert!(Arc::ptr_eq(&cross_first.wire, &cross_second.wire));
    assert_eq!(cross_second.reasoning_effort, Some(ReasoningEffort::High));
}

#[test]
fn config_model_resolver_handles_model_precedence_raw_ids_and_errors() {
    let parent_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::empty());
    let resolver = test_config_resolver(Arc::clone(&parent_wire));

    let raw_profile = resolver
        .resolve(Some("raw-prof"), None, None)
        .expect("profile mapping to raw wire id");
    assert!(Arc::ptr_eq(&raw_profile.wire, &parent_wire));
    assert_eq!(raw_profile.model, "raw-wire-id");

    let prompt_only = resolver
        .resolve(Some("prompt-only"), None, None)
        .expect("prompt-only profile inherits parent wire and clamps effort");
    assert!(Arc::ptr_eq(&prompt_only.wire, &parent_wire));
    assert_eq!(prompt_only.model, "parent-model");
    assert_eq!(prompt_only.reasoning_effort, Some(ReasoningEffort::Medium));

    let model_precedence = resolver
        .resolve(Some("missing-profile"), Some("cross-provider"), None)
        .expect("explicit model takes precedence over profile");
    assert_eq!(model_precedence.model, "alt-fast");

    // Passing a profile name in `model` does not fall back to the profiles map.
    let raw_not_profile = resolver
        .resolve(None, Some("fast"), None)
        .expect("model name not in [models] resolves as raw wire model");
    assert!(Arc::ptr_eq(&raw_not_profile.wire, &parent_wire));
    assert_eq!(raw_not_profile.model, "fast");

    let raw_model = resolver
        .resolve(Some("fast"), Some("ad-hoc-model"), None)
        .expect("raw wire model");
    assert!(Arc::ptr_eq(&raw_model.wire, &parent_wire));
    assert_eq!(raw_model.model, "ad-hoc-model");

    assert_eq!(
        resolver.resolve(Some("nope"), None, None).err(),
        Some(SpawnError::UnknownProfile("nope".to_owned()))
    );
    let unknown_provider_err = resolver
        .resolve(None, Some("missing-provider-model"), None)
        .err()
        .expect("unknown provider should fail");
    assert_eq!(
        unknown_provider_err,
        SpawnError::UnknownProvider {
            model: "missing-provider-model".to_owned(),
            provider: "ghost".to_owned(),
            available_providers: vec![
                "anthropic".to_owned(),
                "broken".to_owned(),
                "openai".to_owned(),
            ],
        }
    );
    assert!(
        unknown_provider_err
            .to_string()
            .contains("configured providers: anthropic, broken, openai"),
        "expected configured provider list in error, got: {unknown_provider_err}"
    );
    assert!(matches!(
        resolver.resolve(None, Some("broken-wire-model"), None),
        Err(SpawnError::WireError(_))
    ));
}

#[tokio::test]
async fn invoke_subagent_tool_applies_profiles_read_only_tool_intersection_and_pinned_context() {
    let dir = tempdir().unwrap();
    let plugins = test_rust_skills_plugin().await;

    let parent_wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "override reply",
        4,
        2,
    )]));
    let fast_wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "explorer reply",
        6,
        3,
    )]));
    let tool = explorer_invoke_tool(Arc::clone(&parent_wire), Arc::clone(&fast_wire), plugins);

    let spec = tool.spec();
    assert!(spec.description.contains("Available profiles:"));
    assert!(spec.description.contains("- explorer: Read-only searcher"));
    assert!(
        !spec.description.contains("- silent:"),
        "profiles without a description should not be advertised"
    );

    let ctx = ToolContext::new(dir.path());
    let unknown = tool
        .execute(&ctx, json!({ "prompt": "hi", "profile": "missing" }))
        .await
        .unwrap();
    assert!(unknown.is_error);
    assert!(unknown.content.contains("unknown profile `missing`"));
    assert!(unknown.content.contains("explorer"));

    let blank_profile = tool
        .execute(&ctx, json!({ "prompt": "hi", "profile": "   " }))
        .await
        .unwrap_err();
    assert!(matches!(blank_profile, ToolError::InvalidArgs(_)));

    let explorer_out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "find main",
                "profile": "explorer",
                "allowed_tools": ["read", "write", "bash"]
            }),
        )
        .await
        .unwrap();
    assert!(!explorer_out.is_error);
    assert_eq!(explorer_out.content, "explorer reply");

    let fast_req = &fast_wire.recorded_requests()[0];
    assert_eq!(fast_req.model, "fast-wire-model");
    assert_eq!(fast_req.max_output_tokens, Some(2048));
    assert_eq!(fast_req.reasoning_effort, Some(ReasoningEffort::Low));
    let fast_system = fast_req.system.as_deref().expect("explorer system prompt");
    assert!(fast_system.contains("Explore only."));
    assert!(fast_system.contains("Always run clippy."));
    let fast_tools: Vec<&str> = fast_req.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(fast_tools, vec!["read"]);

    let override_out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "override model",
                "profile": "explorer",
                "model": TEST_MODEL_ALT,
                "reasoning_effort": "high",
                "system_prompt": "Custom prompt"
            }),
        )
        .await
        .unwrap();
    assert!(!override_out.is_error);
    assert_eq!(override_out.content, "override reply");

    let parent_req = &parent_wire.recorded_requests()[0];
    assert_eq!(parent_req.model, TEST_MODEL_ALT);
    assert_eq!(parent_req.reasoning_effort, Some(ReasoningEffort::High));
    let override_system = parent_req.system.as_deref().expect("override system");
    assert!(override_system.contains("Custom prompt"));
    assert!(override_system.contains("Always run clippy."));
}

#[tokio::test]
async fn invoke_subagent_tool_preserves_profile_when_model_override_is_supplied() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "override background reply",
        4,
        2,
    )]));
    let profiles = BTreeMap::from([(
        "explorer".to_owned(),
        AgentProfile {
            description: Some("Read-only explorer".to_owned()),
            model: Some("fast-model".to_owned()),
            read_only: true,
            ..AgentProfile::default()
        },
    )]);
    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_profiles(Arc::new(profiles));
    let team = Arc::new(TeamHandle::new(spawner.clone()));
    let tool = InvokeSubagentTool::with_team(spawner, Arc::clone(&team));
    let ctx = ToolContext::new(dir.path());

    let out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "inspect with explicit model",
                "profile": "explorer",
                "model": TEST_MODEL_ALT,
                "background": true,
                "notify_on_complete": false
            }),
        )
        .await
        .unwrap();
    let content = &out.content;
    assert!(!out.is_error, "unexpected error: {content}");
    assert!(out.content.contains("`explorer-1`"));

    let done = team::tests::wait_for_snapshot(&team, "explorer-1", |s| {
        s.state == TeammateState::Completed
    })
    .await;
    assert_eq!(done.name, "explorer-1");
    assert_eq!(done.profile.as_deref(), Some("explorer"));
    assert_eq!(wire.recorded_requests()[0].model, TEST_MODEL_ALT);
}

#[tokio::test]
async fn spawn_checks_depth_before_profile_resolution_and_rejects_profile_without_resolver() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::empty());
    let tools = Arc::new(ToolRegistry::new());

    let depth_spawner = AgentSpawner::new(wire.clone(), tools.clone(), TEST_MODEL)
        .with_max_depth(1)
        .with_depth(1);
    let mut spec = SpawnSpec::new("go", dir.path());
    spec.profile = Some("unknown".to_owned());
    assert_eq!(
        depth_spawner
            .spawn(spec, RunOptions::default(), None)
            .await
            .unwrap_err(),
        SpawnError::MaxDepthExceeded {
            depth: 1,
            max_depth: 1,
        }
    );

    let no_resolver = AgentSpawner::new(wire, tools, TEST_MODEL);
    let mut spec = SpawnSpec::new("go", dir.path());
    spec.profile = Some("fast".to_owned());
    assert_eq!(
        no_resolver
            .spawn(spec, RunOptions::default(), None)
            .await
            .unwrap_err(),
        SpawnError::UnknownProfile("fast".to_owned())
    );
}

#[tokio::test]
async fn read_only_subagent_keeps_only_read_only_tools_and_fails_closed() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "read-only done",
        4,
        2,
    )]));

    let mut base_tools = stub_registry(&["write", "edit", "bash", "custom_unannotated"]);
    base_tools.register(Arc::new(StubTool::new("read").read_only()));
    base_tools.register(Arc::new(StubTool::new("custom_inspect").read_only()));
    let mailbox = Arc::new(crate::mailbox::AgentMailbox::new());
    base_tools.register(Arc::new(crate::mailbox::SendMessageTool::new(
        Arc::clone(&mailbox),
        "root",
    )));
    base_tools.register(Arc::new(crate::mailbox::ListPeersTool::new(mailbox)));
    let placeholder = AgentSpawner::new(
        wire.clone(),
        Arc::new(stub_registry(&["read", "write", "edit", "bash"])),
        TEST_MODEL,
    );
    base_tools.register(Arc::new(InvokeSubagentTool::new(placeholder)));

    let root_spawner = AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL)
        .with_max_depth(3)
        .with_session_mode_handle(Arc::new(RwLock::new(SessionMode::Yolo)));

    let mut spec = SpawnSpec::new("read-only child", dir.path());
    spec.read_only = true;

    let result = root_spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(result.text, "read-only done");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    let child_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        child_tools,
        vec![
            "custom_inspect",
            crate::mailbox::LIST_PEERS_TOOL_NAME,
            "read",
        ]
    );
}

#[tokio::test]
async fn nested_grandchild_from_restricted_subagent_cannot_regain_mutating_tools() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_grandchild",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({
                "prompt": "grandchild task",
                "allowed_tools": ["read", "write", "edit", "bash"]
            }),
        ),
        text_turn_with_usage("grandchild done", 4, 2),
        text_turn_with_usage("child done", 6, 3),
    ]));

    let mut base_tools = stub_registry(&["read", "write", "edit", "bash"]);
    let placeholder = AgentSpawner::new(
        wire.clone(),
        Arc::new(stub_registry(&["read", "write", "edit", "bash"])),
        TEST_MODEL,
    );
    base_tools.register(Arc::new(InvokeSubagentTool::new(placeholder)));

    let root_spawner = AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL)
        .with_max_depth(3)
        .with_session_mode_handle(Arc::new(RwLock::new(SessionMode::Yolo)));

    let mut spec = SpawnSpec::new("restricted child", dir.path());
    spec.allowed_tools = Some(vec!["read".into(), INVOKE_SUBAGENT_TOOL_NAME.into()]);

    let result = root_spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(result.text, "child done");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let child_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(child_tools, vec![INVOKE_SUBAGENT_TOOL_NAME, "read"]);
    let grandchild_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(grandchild_tools, vec!["read"]);
}

#[test]
fn persistent_spawn_preserves_parent_compaction_while_oneshot_disables_it() {
    let dir = tempdir().unwrap();
    let mut parent_cfg = AgentConfig::new(TEST_MODEL);
    parent_cfg.context_window = Some(64_000);
    parent_cfg.compaction.enabled = true;
    parent_cfg.compaction.auto_compact_pct = 75;
    parent_cfg.compaction.reserve_tokens = 2_048;
    parent_cfg.compaction.keep_recent_tokens = 4_096;

    let wire = Arc::new(ScriptedWire::from_turns([]));
    let parent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        parent_cfg.clone(),
    );
    let spawner = AgentSpawner::from_agent(&parent);
    let mut persistent_spec = SpawnSpec::new("continue", dir.path());
    let target = spawner
        .resolve_model_target(&persistent_spec)
        .expect("resolve model target");

    persistent_spec.lifecycle = SpawnLifecycle::Persistent;
    let persistent_cfg = spawner.build_agent_config(&persistent_spec, &target);
    assert_eq!(persistent_cfg.compaction, parent_cfg.compaction);
    assert!(persistent_cfg.compaction.enabled);

    let mut oneshot_spec = SpawnSpec::new("once", dir.path());
    oneshot_spec.lifecycle = SpawnLifecycle::OneShot;
    let oneshot_cfg = spawner.build_agent_config(&oneshot_spec, &target);
    assert!(!oneshot_cfg.compaction.enabled);
    assert_eq!(
        oneshot_cfg.compaction.auto_compact_pct,
        parent_cfg.compaction.auto_compact_pct
    );
}

#[tokio::test]
async fn persistent_spawn_auto_compaction_persists_boundary_and_post_compaction_messages() {
    let dir = tempdir().unwrap();
    let prior_history = vec![
        Message::user("prior u0"),
        Message::assistant("prior a0"),
        Message::user("prior u1"),
        Message::assistant("prior a1"),
    ];
    let store = SessionSeed::new("side-1")
        .title("Side")
        .messages(prior_history.clone())
        .into_shared_store();

    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", |_| {
            ScriptedReply::Result(json!({ "summary": "## Goal\nPersisted summary" }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "call_read".into(),
                name: "read".into(),
                arguments: json!({}),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Usage(Usage {
                input_tokens: 9_000,
                output_tokens: 20,
                ..Usage::default()
            }),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn_with_usage("post-compaction reply", 100, 10),
    ]));

    let mut parent_cfg = AgentConfig::new(TEST_MODEL);
    parent_cfg.context_window = Some(10_000);
    parent_cfg.compaction.enabled = true;
    parent_cfg.compaction.auto_compact_pct = 80;
    parent_cfg.compaction.reserve_tokens = 1_000;
    parent_cfg.compaction.keep_recent_tokens = 0;

    let parent = Agent::new(
        wire,
        Arc::new(stub_registry(&["read"])),
        ToolContext::new(dir.path()),
        parent_cfg,
    )
    .with_plugins(plugins)
    .with_session(Arc::clone(&store), "side-1");

    let mut spec = SpawnSpec::new("follow-up prompt", dir.path());
    spec.context = SpawnContext::Fork(prior_history);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.persistence = SpawnPersistence::AttachSession("side-1".to_owned());

    let result = AgentSpawner::from_agent(&parent)
        .spawn(spec, RunOptions::default(), None)
        .await
        .expect("persistent spawn with auto-compaction should succeed");
    assert_eq!(result.text, "post-compaction reply");

    let guard = store.lock().expect("lock store");
    let compaction = guard
        .latest_compaction("side-1")
        .expect("load latest compaction")
        .expect("auto-compaction boundary must be recorded");
    assert!(compaction.summary.contains("Persisted summary"));

    let reloaded = guard
        .load_hydrated_active_messages("side-1")
        .expect("reload active messages");
    assert_eq!(
        reloaded, result.messages,
        "reloaded active messages after compaction must match returned history without loss or duplication"
    );
    assert_eq!(
        reloaded.last(),
        Some(&Message::assistant("post-compaction reply"))
    );
}

#[tokio::test]
async fn ephemeral_fork_inherits_system_prompt_without_tools_hooks_or_session_writes() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("hook_fired.txt");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "side answer",
        10,
        5,
    )]));

    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .unwrap()
        .create_session("parent-1", "Parent", TEST_MODEL, "/work")
        .expect("create parent");

    let mut base_tools = stub_registry(&["read", "write", "bash"]);
    let placeholder = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);
    base_tools.register(Arc::new(InvokeSubagentTool::new(placeholder)));

    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::SubagentStop,
        matchers: Vec::new(),
        command: vec!["touch".into(), marker.display().to_string()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);

    let mut config = AgentConfig::new(TEST_MODEL);
    config.system = Some("parent system prompt".to_owned());
    config.context_window = Some(128_000);
    config.max_output_tokens = Some(4096);
    config.reasoning_effort = Some(ReasoningEffort::Medium);

    let parent_agent = Agent::new(
        wire.clone(),
        Arc::new(base_tools),
        ToolContext::new(dir.path()),
        config,
    )
    .with_hooks(hooks)
    .with_session(Arc::clone(&store), "parent-1");

    let parent_history = vec![
        Message::user("initial question"),
        Message::assistant("initial answer"),
    ];
    let spawner = AgentSpawner::from_agent(&parent_agent);
    let spec = SpawnSpec::ephemeral_fork("quick side question", dir.path(), parent_history.clone());

    let result = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(result.text, "side answer");
    assert_eq!(result.session_id, None);
    assert_eq!(result.messages, Vec::<Message>::new());
    assert!(!marker.exists(), "ephemeral fork must not fire hooks");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tools, Vec::<ToolSpec>::new());
    let system = requests[0]
        .system
        .as_deref()
        .expect("ephemeral fork system prompt should be present");
    assert!(
        system.starts_with("parent system prompt\n\n## Tool Restrictions\n"),
        "expected fork restriction notice appended to inherited prompt, got:\n{system}"
    );
    assert!(system.contains("No tools are enabled in this forked session."));
    assert_eq!(requests[0].max_output_tokens, Some(4096));
    assert_eq!(requests[0].reasoning_effort, Some(ReasoningEffort::Medium));
    assert_eq!(requests[0].messages.len(), 3);
    assert_eq!(&requests[0].messages[..2], parent_history.as_slice());

    let store_guard = store.lock().unwrap();
    assert_eq!(
        store_guard
            .list_sessions(crate::session::SessionArchiveFilter::Active)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store_guard.load_messages("parent-1").unwrap(), Vec::new());
}

#[tokio::test]
async fn fresh_subagent_receives_filtered_deferred_catalog_and_can_load_schemas() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_load",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["docs__private_read"] }),
        ),
        tool_call_turn("call_private", "docs__private_read", json!({})),
        text_turn_with_usage("loaded and ran", 8, 4),
    ]));

    let mut base_tools = ToolRegistry::new();
    base_tools.register(Arc::new(StubTool::new("read").read_only()));
    base_tools.register(Arc::new(
        StubTool::new("docs__public_read")
            .with_description("Search public docs")
            .deferred()
            .read_only(),
    ));
    base_tools.register(Arc::new(
        StubTool::new("docs__private_read")
            .with_description("Read internal docs")
            .deferred()
            .read_only()
            .subagent_only(),
    ));
    base_tools.register(Arc::new(
        StubTool::new("docs__mutate")
            .with_description("Mutate docs")
            .deferred(),
    ));
    base_tools.register(Arc::new(
        StubTool::new("other__excluded")
            .with_description("Excluded by allowlist")
            .deferred()
            .read_only(),
    ));

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL);
    let mut spec = SpawnSpec::new("lookup docs", dir.path());
    spec.system_prompt = Some("Base subagent instructions.".to_owned());
    spec.read_only = true;
    spec.allowed_tools = Some(vec![
        "read".to_owned(),
        "docs__public_read".to_owned(),
        "docs__private_read".to_owned(),
        "docs__mutate".to_owned(),
    ]);

    spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let system = requests[0]
        .system
        .as_deref()
        .expect("fresh subagent system prompt");
    assert!(system.starts_with("Base subagent instructions.\n\n## Deferred Tools\n"));
    assert!(system.contains("- `docs__public_read`: Search public docs"));
    assert!(system.contains("- `docs__private_read`: Read internal docs"));
    assert!(!system.contains("docs__mutate"));
    assert!(!system.contains("other__excluded"));

    let turn0_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(turn0_tools.contains(&LOAD_TOOL_SCHEMAS_NAME));
    assert!(!turn0_tools.contains(&"docs__private_read"));

    let turn1_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(turn1_tools.contains(&"docs__private_read"));
    assert_eq!(
        find_tool_result(&requests[2], "call_private"),
        Some(("ok", false))
    );
}

#[tokio::test]
async fn fresh_subagent_without_deferred_tools_and_forked_subagent_omit_deferred_catalog() {
    let dir = tempdir().unwrap();

    let wire_fresh = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "eager only",
        4,
        2,
    )]));
    let eager_tools = Arc::new(stub_registry(&["read", "write"]));
    let fresh_spawner = AgentSpawner::new(wire_fresh.clone(), eager_tools, TEST_MODEL);
    let mut fresh_spec = SpawnSpec::new("simple task", dir.path());
    fresh_spec.system_prompt = Some("Only eager tools.".to_owned());
    fresh_spawner
        .spawn(fresh_spec, RunOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(
        wire_fresh.recorded_requests()[0].system.as_deref(),
        Some("Only eager tools.")
    );

    let wire_fork = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "fork reply",
        4,
        2,
    )]));
    let mut fork_tools = ToolRegistry::new();
    fork_tools.register(Arc::new(StubTool::new("read").read_only()));
    fork_tools.register(Arc::new(
        StubTool::new("mcp__query")
            .with_description("Query MCP")
            .deferred()
            .read_only(),
    ));
    let fork_spawner = AgentSpawner::new(wire_fork.clone(), Arc::new(fork_tools), TEST_MODEL)
        .with_default_system(Some("Parent prompt with existing catalog.".to_owned()));
    let mut fork_spec = SpawnSpec::new("follow up", dir.path());
    fork_spec.context = SpawnContext::Fork(vec![Message::user("prior")]);
    fork_spec.lifecycle = SpawnLifecycle::Persistent;
    fork_spawner
        .spawn(fork_spec, RunOptions::default(), None)
        .await
        .unwrap();

    let fork_requests = wire_fork.recorded_requests();
    let fork_system = fork_requests[0]
        .system
        .as_deref()
        .expect("forked system prompt");
    assert_eq!(fork_system, "Parent prompt with existing catalog.");
}

#[tokio::test]
async fn read_only_fork_notice_lists_only_removed_parent_visible_tools() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "side chat reply",
        6,
        3,
    )]));

    let mut base_tools = ToolRegistry::new();
    base_tools.register(Arc::new(StubTool::new("read").read_only()));
    base_tools.register(Arc::new(StubTool::new("grep").read_only()));
    base_tools.register(Arc::new(StubTool::new("write")));
    base_tools.register(Arc::new(StubTool::new("bash")));
    base_tools.register(Arc::new(
        StubTool::new("mcp__secret_mutate")
            .deferred()
            .subagent_only(),
    ));

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL)
        .with_default_system(Some("Parent prompt.".to_owned()));
    let mut spec = SpawnSpec::new("side question", dir.path());
    spec.context = SpawnContext::Fork(vec![Message::user("prior")]);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.read_only = true;

    spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();

    let requests = wire.recorded_requests();
    let system = requests[0]
        .system
        .as_deref()
        .expect("side chat system prompt");
    assert!(system.starts_with("Parent prompt.\n\n## Tool Restrictions\n"));
    assert!(system.contains("read-only forked session"));
    assert!(system.contains("`bash`"));
    assert!(system.contains("`write`"));
    assert!(!system.contains("`read`"));
    assert!(!system.contains("`grep`"));
    assert!(!system.contains("mcp__secret_mutate"));
}

#[test]
fn fork_tool_restriction_notice_prioritizes_eager_tools_before_deferred_when_truncated() {
    let mut parent = ToolRegistry::new();
    parent.register(Arc::new(StubTool::new("read").read_only()));
    for idx in 0..5 {
        parent.register(Arc::new(StubTool::new(format!("z_eager_{idx:02}"))));
    }
    for idx in 0..20 {
        parent.register(Arc::new(
            StubTool::new(format!("a_deferred_{idx:02}")).deferred(),
        ));
    }

    let child = filter_tool_registry(&parent, None, true);
    let notice = format_fork_tool_restriction_notice(&parent, &child, true)
        .expect("restricted fork should produce notice");

    for idx in 0..5 {
        assert!(
            notice.contains(&format!("`z_eager_{idx:02}`")),
            "eager tool z_eager_{idx:02} must not be crowded out by deferred tools:\n{notice}"
        );
    }
    for idx in 0..15 {
        assert!(notice.contains(&format!("`a_deferred_{idx:02}`")));
    }
    assert!(!notice.contains("`a_deferred_15`"));
    assert!(notice.contains(", ... (5 more)"));
}

#[tokio::test]
async fn spawn_stream_honors_external_cancellation() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "should not run",
        5,
        2,
    )]));
    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);

    let cancel = crate::agent::CancellationToken::new();
    cancel.cancel();

    let SpawnRun {
        mut stream,
        session_id,
        ..
    } = spawner
        .spawn_stream(
            SpawnSpec::new("cancelled task", dir.path()),
            RunOptions::default().with_cancel(cancel),
        )
        .expect("spawn_stream succeeds");
    assert_eq!(session_id, None);
    assert!(stream.next().await.is_none());
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[test]
fn spawn_stream_rejects_persisted_specs() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(store);

    let mut persist_new_spec = SpawnSpec::new("persist new", dir.path());
    persist_new_spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: Some("Child".to_owned()),
    };
    let Err(persist_new_err) = spawner.spawn_stream(persist_new_spec, RunOptions::default()) else {
        panic!("PersistNew must fail on synchronous spawn_stream");
    };
    assert!(
        matches!(persist_new_err, SpawnError::SessionError(_)),
        "expected SessionError for PersistNew, got: {persist_new_err:?}"
    );

    let mut attach_spec = SpawnSpec::new("attach existing", dir.path());
    attach_spec.persistence = SpawnPersistence::AttachSession("existing-session".to_owned());
    let Err(attach_err) = spawner.spawn_stream(attach_spec, RunOptions::default()) else {
        panic!("AttachSession must fail on synchronous spawn_stream");
    };
    assert!(
        matches!(attach_err, SpawnError::SessionError(_)),
        "expected SessionError for AttachSession, got: {attach_err:?}"
    );
}

#[tokio::test]
async fn invoke_subagent_tool_propagates_parent_cancellation() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "should not run",
        5,
        2,
    )]));
    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);
    let tool = InvokeSubagentTool::new(spawner);

    let cancel = crate::agent::CancellationToken::new();
    cancel.cancel();
    let ctx = ToolContext::new(dir.path()).with_cancel(cancel);

    let output = tool
        .execute(&ctx, json!({ "prompt": "cancelled foreground task" }))
        .await
        .expect("invoke_subagent returns ToolOutput");
    assert!(
        output.is_error,
        "cancelled subagent should return error output"
    );
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[tokio::test]
async fn spawn_persist_new_creates_linked_child_session_and_persists_messages() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "child response",
        8,
        4,
    )]));
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .unwrap()
        .create_session("parent-1", "Parent", TEST_MODEL, "/work")
        .expect("create parent");

    let turn = dir.path().join("turn");
    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_hooks(HookRunner::new(vec![capture_hook(
            HookEvent::TurnEnd,
            &turn,
        )]))
        .with_session_store(Arc::clone(&store));

    let mut spec = SpawnSpec::new("investigate lineage", dir.path());
    spec.context = SpawnContext::Fork(vec![Message::user("parent prefix")]);
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: Some("parent-1".to_owned()),
        title: Some("Child Worker".to_owned()),
    };

    let result = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();
    let child_id = result.session_id.expect("persisted child session id");
    assert_eq!(result.text, "child response");
    assert_eq!(recorded_hook(&turn)["session_id"], child_id);
    assert_eq!(
        wire.recorded_requests()[0].prompt_cache_key.as_deref(),
        Some(child_id.as_str())
    );

    let store_guard = store.lock().unwrap();
    let children = store_guard.list_child_sessions("parent-1").unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, child_id);
    assert_eq!(children[0].title, "Child Worker");
    assert_eq!(children[0].message_count, 2);

    let persisted: Vec<Message> = store_guard
        .load_messages(&child_id)
        .unwrap()
        .into_iter()
        .map(|stored| stored.message)
        .collect();
    assert_eq!(
        persisted,
        vec![
            Message::user("investigate lineage"),
            Message::assistant("child response"),
        ]
    );
}

#[tokio::test]
async fn spawn_attach_session_errors_when_session_is_missing() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::empty());
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(store);

    let mut spec = SpawnSpec::new("resume work", dir.path());
    spec.persistence = SpawnPersistence::AttachSession("missing-session".to_owned());

    let err = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .expect_err("missing session must fail");
    assert!(matches!(err, SpawnError::SessionError(msg) if msg.contains("missing-session")));
}

#[tokio::test]
async fn spawn_attach_session_appends_only_new_messages_after_fork_prefix() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "follow-up reply",
        6,
        3,
    )]));
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let prior_history = vec![
        Message::user("prior prompt"),
        Message::assistant("prior reply"),
    ];
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("existing-1", "Existing", TEST_MODEL, "/work")
            .expect("create existing session");
        for msg in &prior_history {
            guard
                .append_message("existing-1", msg)
                .expect("append prior message");
        }
    }

    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));

    let mut spec = SpawnSpec::new("follow-up prompt", dir.path());
    spec.context = SpawnContext::Fork(prior_history);
    spec.persistence = SpawnPersistence::AttachSession("existing-1".to_owned());

    let result = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(result.session_id.as_deref(), Some("existing-1"));
    assert_eq!(result.text, "follow-up reply");

    let persisted: Vec<Message> = store
        .lock()
        .unwrap()
        .load_messages("existing-1")
        .unwrap()
        .into_iter()
        .map(|stored| stored.message)
        .collect();
    assert_eq!(
        persisted,
        vec![
            Message::user("prior prompt"),
            Message::assistant("prior reply"),
            Message::user("follow-up prompt"),
            Message::assistant("follow-up reply"),
        ]
    );
}

#[tokio::test]
async fn spawn_persist_new_creates_root_session_with_derived_title() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "root reply",
        4,
        2,
    )]));
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));

    let mut spec = SpawnSpec::new("  summarize\n\t workspace   changes  ", dir.path());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: None,
    };

    let result = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .unwrap();
    let session_id = result.session_id.expect("persisted root session id");

    let record = store
        .lock()
        .unwrap()
        .get_session(&session_id)
        .unwrap()
        .expect("root session exists");
    assert_eq!(record.parent_session_id, None);
    assert_eq!(record.title, "summarize workspace changes");
}

#[tokio::test]
async fn spawn_persistence_errors_when_no_session_store_attached() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::empty());
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);

    let mut persist_spec = SpawnSpec::new("new session", dir.path());
    persist_spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: None,
    };
    let persist_err = spawner
        .spawn(persist_spec, RunOptions::default(), None)
        .await
        .expect_err("PersistNew without store must fail");
    assert!(matches!(persist_err, SpawnError::SessionError(msg) if msg.contains("session store")));

    let mut attach_spec = SpawnSpec::new("attach session", dir.path());
    attach_spec.persistence = SpawnPersistence::AttachSession("session-1".to_owned());
    let attach_err = spawner
        .spawn(attach_spec, RunOptions::default(), None)
        .await
        .expect_err("AttachSession without store must fail");
    assert!(matches!(attach_err, SpawnError::SessionError(msg) if msg.contains("session store")));
}

#[tokio::test]
async fn spawn_persists_steering_in_chronological_order() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({"path": "a.rs"})),
        text_turn_with_usage("steered reply", 8, 4),
    ]));
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let spawner = AgentSpawner::new(wire, Arc::new(stub_registry(&["read"])), TEST_MODEL)
        .with_session_store(Arc::clone(&store));

    let (steering_tx, steering_rx) = crate::agent::steering_channel();
    steering_tx
        .send("also check b.rs", crate::agent::SteeringMode::Queue)
        .expect("queue steering");

    let mut spec = SpawnSpec::new("check a.rs", dir.path());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: Some("Steered Run".to_owned()),
    };

    let result = spawner
        .spawn(spec, RunOptions::default().with_steering(steering_rx), None)
        .await
        .unwrap();
    let session_id = result.session_id.expect("persisted session id");
    assert_eq!(result.text, "steered reply");

    let stored = store.lock().unwrap().load_messages(&session_id).unwrap();
    let sequences: Vec<i64> = stored.iter().map(|m| m.seq).collect();
    assert_eq!(sequences, vec![0, 1, 2, 3, 4]);
    assert_eq!(stored[0].message, Message::user("check a.rs"));
    assert_eq!(stored[1].message.role, Role::Assistant);
    assert_eq!(stored[2].message.role, Role::User);
    assert_eq!(stored[3].message, Message::user("also check b.rs"));
    assert_eq!(stored[4].message, Message::assistant("steered reply"));
}

#[tokio::test]
async fn fork_session_supports_head_turn_compaction_and_custom_title() {
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let tools = Arc::new(ToolRegistry::new());
    let store = SessionSeed::new("s-src")
        .title("Source")
        .messages([
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
            Message::assistant("a1"),
        ])
        .into_shared_store();
    let compaction = store
        .lock()
        .expect("lock store")
        .record_compaction("s-src", 1, "S1", "manual")
        .expect("record compaction");

    let spawner = AgentSpawner::new(wire, tools, TEST_MODEL).with_session_store(Arc::clone(&store));

    let head = spawner
        .fork_session("s-src", ForkPoint::Head, None)
        .await
        .expect("fork at head");
    assert_eq!(head.record.parent_session_id.as_deref(), Some("s-src"));
    assert_eq!(
        head.messages,
        vec![
            compaction.to_summary_message(),
            Message::user("u1"),
            Message::assistant("a1"),
        ]
    );

    let turn = spawner
        .fork_session("s-src", ForkPoint::UserTurn(0), Some("Branch 0"))
        .await
        .expect("fork at user turn");
    assert_eq!(turn.record.title, "Branch 0");
    assert_eq!(turn.record.parent_session_id.as_deref(), Some("s-src"));
    assert_eq!(turn.messages, vec![Message::user("u0")]);

    let pre_compact = spawner
        .fork_session("s-src", ForkPoint::BeforeCompaction(1), Some("Pre-compact"))
        .await
        .expect("fork before compaction");
    assert_eq!(pre_compact.record.title, "Pre-compact");
    assert_eq!(pre_compact.record.forked_from_seq, Some(1));
    assert_eq!(
        pre_compact.messages,
        vec![Message::user("u0"), Message::assistant("a0")]
    );
}

#[tokio::test]
async fn fork_session_errors_without_session_store() {
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let tools = Arc::new(ToolRegistry::new());
    let spawner = AgentSpawner::new(wire, tools, TEST_MODEL);

    let err = spawner
        .fork_session("s-src", ForkPoint::Head, None)
        .await
        .expect_err("fork without store should fail");
    assert_eq!(
        err,
        SpawnError::SessionError("no session store attached to spawner".to_owned())
    );
}

#[tokio::test]
async fn persist_spawn_messages_appends_suffix_and_ignores_detached_spawner() {
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let tools = Arc::new(ToolRegistry::new());
    let messages = vec![
        Message::user("prefix"),
        Message::user("new prompt"),
        Message::assistant("new reply"),
    ];

    let detached = AgentSpawner::new(wire.clone(), tools.clone(), TEST_MODEL);
    detached
        .persist_spawn_messages_with_compaction(Some("s-1"), &messages, 1, false)
        .await
        .expect("detached spawner is a no-op");

    let store = SessionSeed::new("s-1")
        .message(Message::user("prefix"))
        .into_shared_store();
    let attached =
        AgentSpawner::new(wire, tools, TEST_MODEL).with_session_store(Arc::clone(&store));

    attached
        .persist_spawn_messages_with_compaction(None, &messages, 1, false)
        .await
        .expect("None session id is a no-op");
    attached
        .persist_spawn_messages_with_compaction(Some("s-1"), &messages, 1, false)
        .await
        .expect("persist suffix");

    let stored = store
        .lock()
        .expect("lock store")
        .load_active_messages("s-1")
        .expect("load active messages");
    assert_eq!(stored, messages);
}

#[tokio::test]
async fn nested_subagents_share_session_id_and_send_distinct_agent_ids() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .unwrap()
        .create_session("session-shared", "Shared", TEST_MODEL, "/workspace")
        .expect("create session");

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_root_probe", "probe", json!({ "who": "root" })),
        tool_call_turn(
            "call_child",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "child task" }),
        ),
        tool_call_turn("call_child_probe", "probe", json!({ "who": "child" })),
        tool_call_turn(
            "call_grandchild",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "grandchild task" }),
        ),
        tool_call_turn(
            "call_grandchild_probe",
            "probe",
            json!({ "who": "grandchild" }),
        ),
        text_turn_with_usage("grandchild done", 2, 1),
        text_turn_with_usage("child done", 3, 2),
        text_turn_with_usage("root done", 4, 2),
    ]));

    let (agent, recorded) = setup_plugin_agent(wire, dir.path()).await;
    let agent = agent.with_session(store, "session-shared");

    run_agent_to_completion(&agent, "start").await;

    let calls = recorded.lock().unwrap();
    assert_eq!(calls.len(), 3);

    let callers: Vec<_> = calls
        .iter()
        .map(|call| call["arguments"]["who"].as_str())
        .collect();
    assert_eq!(
        callers,
        vec![Some("root"), Some("child"), Some("grandchild")]
    );

    let sessions: Vec<_> = calls
        .iter()
        .map(|call| call.get("session_id").and_then(Value::as_str))
        .collect();
    assert_eq!(sessions, vec![Some("session-shared"); 3]);

    let agent_ids: Vec<_> = calls
        .iter()
        .map(|call| {
            call.get("agent_id")
                .and_then(Value::as_str)
                .expect("agent_id should be present")
        })
        .collect();
    assert_eq!(agent_ids[0], ROOT_AGENT_ID);
    assert!(agent_ids[1].starts_with("subagent-"));
    assert!(agent_ids[2].starts_with("subagent-"));
    assert_eq!(agent_ids.iter().copied().collect::<HashSet<_>>().len(), 3);
}

#[tokio::test]
async fn ephemeral_run_omits_session_id_but_sends_distinct_agent_ids() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_root_probe", "probe", json!({ "who": "root" })),
        tool_call_turn(
            "call_child",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "child task" }),
        ),
        tool_call_turn("call_child_probe", "probe", json!({ "who": "child" })),
        text_turn_with_usage("child done", 2, 1),
        text_turn_with_usage("root done", 3, 2),
    ]));

    let (agent, recorded) = setup_plugin_agent(wire, dir.path()).await;

    run_agent_to_completion(&agent, "ephemeral").await;

    let calls = recorded.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.get("session_id").is_none()));

    let root_id = calls[0].get("agent_id").and_then(Value::as_str);
    let child_id = calls[1]
        .get("agent_id")
        .and_then(Value::as_str)
        .expect("child agent_id should be present");
    assert_eq!(root_id, Some(ROOT_AGENT_ID));
    assert!(child_id.starts_with("subagent-"));
    assert_ne!(child_id, ROOT_AGENT_ID);
}

#[tokio::test]
async fn set_session_id_propagates_to_subsequent_root_and_subagent_plugin_calls() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("session-initial", "Initial", TEST_MODEL, "/workspace")
            .expect("create initial session");
        guard
            .create_session("session-updated", "Updated", TEST_MODEL, "/workspace")
            .expect("create updated session");
    }

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_root_1", "probe", json!({ "who": "root-1" })),
        tool_call_turn(
            "call_child_1",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "child 1" }),
        ),
        tool_call_turn("call_child_probe_1", "probe", json!({ "who": "child-1" })),
        text_turn_with_usage("child 1 done", 2, 1),
        text_turn_with_usage("root 1 done", 3, 2),
        tool_call_turn("call_root_2", "probe", json!({ "who": "root-2" })),
        tool_call_turn(
            "call_child_2",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "child 2" }),
        ),
        tool_call_turn("call_child_probe_2", "probe", json!({ "who": "child-2" })),
        text_turn_with_usage("child 2 done", 2, 1),
        text_turn_with_usage("root 2 done", 3, 2),
    ]));

    let (agent, recorded) = setup_plugin_agent(wire, dir.path()).await;
    let mut agent = agent.with_session(store, "session-initial");

    run_agent_to_completion(&agent, "first").await;
    agent.set_session_id("session-updated");
    run_agent_to_completion(&agent, "second").await;

    let calls = recorded.lock().unwrap();
    assert_eq!(calls.len(), 4);

    let sessions: Vec<_> = calls
        .iter()
        .map(|call| call.get("session_id").and_then(Value::as_str))
        .collect();
    assert_eq!(
        sessions,
        vec![
            Some("session-initial"),
            Some("session-initial"),
            Some("session-updated"),
            Some("session-updated"),
        ]
    );
    assert_eq!(
        calls[0].get("agent_id").and_then(Value::as_str),
        Some(ROOT_AGENT_ID)
    );
    assert_eq!(
        calls[2].get("agent_id").and_then(Value::as_str),
        Some(ROOT_AGENT_ID)
    );
    let child_1 = calls[1]
        .get("agent_id")
        .and_then(Value::as_str)
        .expect("first child agent_id");
    let child_2 = calls[3]
        .get("agent_id")
        .and_then(Value::as_str)
        .expect("second child agent_id");
    assert!(child_1.starts_with("subagent-"));
    assert!(child_2.starts_with("subagent-"));
    assert_ne!(child_1, child_2);
}

#[tokio::test]
async fn subagent_spawner_inherits_permission_handler_and_gates_tool_calls() {
    let dir = tempdir().expect("create tempdir");
    let ask_hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::PermissionRequest,
        matchers: vec!["probe".into()],
        command: hook_response(
            r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm probe"}}"#,
        ),
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }]);

    let deny_probe = Arc::new(StubTool::new("probe").with_output("probe-ok"));
    let deny_handler_calls = Arc::new(AtomicUsize::new(0));
    let mut deny_tools = ToolRegistry::new();
    deny_tools.register(Arc::clone(&deny_probe) as Arc<dyn Tool>);
    let deny_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("sub_deny", "probe", json!({ "k": 1 })),
        text_turn_with_usage("denied", 1, 1),
    ]));
    let parent_agent = Agent::new(
        deny_wire,
        Arc::new(deny_tools),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(ask_hooks.clone())
    .with_permission_handler(Arc::new(CountingSubagentPermissionHandler {
        decision: PermissionDecision::Deny,
        calls: Arc::clone(&deny_handler_calls),
    }));

    let spawner = AgentSpawner::from_agent(&parent_agent);
    let deny_res = spawner
        .spawn(
            SpawnSpec::new("run probe", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .expect("subagent deny run");
    assert_eq!(deny_res.text, "denied");
    assert_eq!(deny_handler_calls.load(Ordering::SeqCst), 1);
    assert_eq!(deny_probe.call_count(), 0);

    let allow_probe = Arc::new(StubTool::new("probe").with_output("probe-ok"));
    let allow_handler_calls = Arc::new(AtomicUsize::new(0));
    let mut allow_tools = ToolRegistry::new();
    allow_tools.register(Arc::clone(&allow_probe) as Arc<dyn Tool>);
    let allow_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("sub_allow", "probe", json!({ "k": 2 })),
        text_turn_with_usage("allowed", 1, 1),
    ]));
    let allow_spawner = AgentSpawner::new(allow_wire, Arc::new(allow_tools), TEST_MODEL)
        .with_hooks(ask_hooks)
        .with_permission_handler(Arc::new(CountingSubagentPermissionHandler {
            decision: PermissionDecision::Allow,
            calls: Arc::clone(&allow_handler_calls),
        }));

    let allow_res = allow_spawner
        .spawn(
            SpawnSpec::new("run probe", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .expect("subagent allow run");
    assert_eq!(allow_res.text, "allowed");
    assert_eq!(allow_handler_calls.load(Ordering::SeqCst), 1);
    assert_eq!(allow_probe.call_count(), 1);
}

#[tokio::test]
async fn denied_invoke_subagent_in_batch_allows_sibling() {
    let dir = tempdir().expect("create tempdir");
    let probe = Arc::new(StubTool::new("probe").with_output("probe-ok"));
    let mut child_tools = ToolRegistry::new();
    child_tools.register(Arc::clone(&probe) as Arc<dyn Tool>);
    let child_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("child_probe", "probe", json!({})),
        text_turn_with_usage("sibling succeeded", 2, 1),
    ]));
    let routing_handler: Arc<dyn PermissionHandler> = Arc::new(RoutingPermissionHandler);
    let child_spawner = AgentSpawner::new(
        Arc::clone(&child_wire) as Arc<dyn Wire>,
        Arc::new(child_tools),
        TEST_MODEL,
    )
    .with_permission_handler(Arc::clone(&routing_handler));

    let mut root_tools = ToolRegistry::new();
    root_tools.register(Arc::new(InvokeSubagentTool::new(child_spawner)));
    let root_wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "c_deny".to_owned(),
                name: INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
                arguments: json!({ "prompt": "deny-me" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::ToolCall {
                id: "c_allow".to_owned(),
                name: INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
                arguments: json!({ "prompt": "allow-me" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn_with_usage("batch complete", 4, 2),
    ]));
    let root_agent = Agent::new(
        Arc::clone(&root_wire) as Arc<dyn Wire>,
        Arc::new(root_tools),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_permission_handler(routing_handler);

    let mut tool_results = BTreeMap::new();
    let mut final_text = String::new();
    let mut done_reason = None;
    let mut stream = root_agent.run(vec![Message::user("run batch")], RunOptions::default());
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::TextDelta(delta) => final_text.push_str(&delta),
            AgentEvent::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } => {
                tool_results.insert(call_id, (content, is_error));
            }
            AgentEvent::Done { reason, .. } => done_reason = Some(reason),
            AgentEvent::Error(err) => panic!("root agent failed: {err}"),
            _ => {}
        }
    }

    assert_eq!(
        done_reason,
        Some(AgentStopReason::Completed(StopReason::EndTurn))
    );
    assert_eq!(final_text, "batch complete");

    let (deny_content, deny_is_error) = tool_results.get("c_deny").expect("c_deny result event");
    assert!(*deny_is_error);
    assert!(
        deny_content.contains("Permission denied"),
        "unexpected c_deny output: {deny_content}"
    );
    let (allow_content, allow_is_error) =
        tool_results.get("c_allow").expect("c_allow result event");
    assert!(!*allow_is_error);
    assert!(
        allow_content.contains("sibling succeeded"),
        "unexpected c_allow output: {allow_content}"
    );

    let root_requests = root_wire.recorded_requests();
    assert_eq!(root_requests.len(), 2);
    let (wire_deny_content, wire_deny_error) =
        find_tool_result(&root_requests[1], "c_deny").expect("c_deny wire tool result");
    assert!(wire_deny_error);
    assert!(wire_deny_content.contains("Permission denied"));
    let (wire_allow_content, wire_allow_error) =
        find_tool_result(&root_requests[1], "c_allow").expect("c_allow wire tool result");
    assert!(!wire_allow_error);
    assert!(wire_allow_content.contains("sibling succeeded"));

    assert_eq!(child_wire.recorded_requests().len(), 2);
    assert_eq!(probe.call_count(), 1);
}

#[tokio::test]
async fn concurrent_team_siblings_survive_single_permission_denial() {
    let dir = tempdir().expect("create tempdir");
    let tool_deny = Arc::new(StubTool::new("tool_deny").with_output("tool_deny-ok"));
    let tool_allow = Arc::new(StubTool::new("tool_allow").with_output("tool_allow-ok"));
    let mut team_tools = ToolRegistry::new();
    team_tools.register(Arc::clone(&tool_deny) as Arc<dyn Tool>);
    team_tools.register(Arc::clone(&tool_allow) as Arc<dyn Tool>);

    let team_wire = Arc::new(RoutingWire::new(BTreeMap::from([
        (
            "denied-sibling".to_owned(),
            vec![
                tool_call_turn("deny_call", "tool_deny", json!({})),
                text_turn_with_usage("denied sibling done", 2, 1),
            ],
        ),
        (
            "allowed-sibling".to_owned(),
            vec![
                tool_call_turn("allow_call", "tool_allow", json!({})),
                text_turn_with_usage("allowed sibling done", 2, 1),
            ],
        ),
    ])));
    let barrier_handler: Arc<dyn PermissionHandler> = Arc::new(BarrierPermissionHandler {
        barrier: Barrier::new(2),
    });
    let team_spawner = AgentSpawner::new(
        Arc::clone(&team_wire) as Arc<dyn Wire>,
        Arc::new(team_tools),
        TEST_MODEL,
    )
    .with_permission_handler(barrier_handler);
    let team = TeamHandle::new(team_spawner);

    let mut denied_spec = SpawnSpec::new("run denied tool", dir.path());
    denied_spec.system_prompt = Some("denied-sibling".to_owned());
    _ = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("denied-sibling".to_owned()),
                ..TeamSpawnOptions::default()
            },
            denied_spec,
        )
        .await
        .expect("spawn denied-sibling");

    let mut allowed_spec = SpawnSpec::new("run allowed tool", dir.path());
    allowed_spec.system_prompt = Some("allowed-sibling".to_owned());
    _ = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("allowed-sibling".to_owned()),
                ..TeamSpawnOptions::default()
            },
            allowed_spec,
        )
        .await
        .expect("spawn allowed-sibling");

    let denied_snap = team::tests::wait_for_snapshot(&team, "denied-sibling", |s| {
        !matches!(s.state, TeammateState::Running | TeammateState::Waiting)
    })
    .await;
    let allowed_snap = team::tests::wait_for_snapshot(&team, "allowed-sibling", |s| {
        !matches!(s.state, TeammateState::Running | TeammateState::Waiting)
    })
    .await;

    assert_eq!(denied_snap.state, TeammateState::Completed);
    assert_eq!(allowed_snap.state, TeammateState::Completed);
    assert_eq!(tool_deny.call_count(), 0);
    assert_eq!(tool_allow.call_count(), 1);

    let denied_requests = team_wire.recorded_for("denied-sibling");
    assert_eq!(denied_requests.len(), 2);
    let (denied_wire_content, denied_wire_error) =
        find_tool_result(&denied_requests[1], "deny_call").expect("denied-sibling wire result");
    assert!(denied_wire_error);
    assert!(
        denied_wire_content.contains("Permission denied"),
        "unexpected denied-sibling output: {denied_wire_content}"
    );

    let allowed_requests = team_wire.recorded_for("allowed-sibling");
    assert_eq!(allowed_requests.len(), 2);
    let (allowed_wire_content, allowed_wire_error) =
        find_tool_result(&allowed_requests[1], "allow_call").expect("allowed-sibling wire result");
    assert!(!allowed_wire_error);
    assert_eq!(allowed_wire_content, "tool_allow-ok");

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn invoke_subagent_tool_validates_background_and_persistent_args() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::empty());
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let tool = InvokeSubagentTool::new(spawner);
    let ctx = ToolContext::new(dir.path());

    let invalid_cases = [
        (
            "persistent with background false",
            json!({ "prompt": "hi", "persistent": true, "background": false }),
        ),
        (
            "name on foreground call",
            json!({ "prompt": "hi", "name": "worker" }),
        ),
    ];
    for (label, args) in invalid_cases {
        let err = tool.execute(&ctx, args).await.expect_err(label);
        assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
    }

    let unsupported = tool
        .execute(&ctx, json!({ "prompt": "hi", "background": true }))
        .await
        .unwrap();
    assert!(unsupported.is_error);
    assert!(unsupported.content.contains("not supported"));
}

#[tokio::test]
async fn invoke_subagent_tool_background_notifies_caller_and_respects_notify_on_complete_false() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("done for alice", 4, 2),
        text_turn_with_usage("silent done", 4, 2),
    ]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);
    let (alice_tx, _alice_rx) = steering_channel();
    _ = mailbox.register("alice", alice_tx);

    let team = Arc::new(TeamHandle::with_mailbox(
        spawner.clone(),
        Arc::clone(&mailbox),
    ));
    let tool = InvokeSubagentTool::with_team(spawner, Arc::clone(&team));

    let alice_ctx = ToolContext::new(dir.path()).with_agent_id("teammate:alice");
    let first = tool
        .execute(
            &alice_ctx,
            json!({
                "prompt": "check status",
                "description": "status check",
                "background": true,
                "name": "checker"
            }),
        )
        .await
        .unwrap();
    assert!(!first.is_error);
    assert!(first.content.contains("checker"));

    _ = team::tests::wait_for_snapshot(&team, "checker", |s| s.state == TeammateState::Completed)
        .await;
    let alice_mail = mailbox.drain_inbox("alice");
    assert_eq!(alice_mail.len(), 1);
    assert_eq!(alice_mail[0].from, "checker");
    assert!(alice_mail[0].body.contains("done for alice"));

    let root_ctx = ToolContext::new(dir.path());
    let second = tool
        .execute(
            &root_ctx,
            json!({
                "prompt": "quiet job",
                "background": true,
                "name": "quiet",
                "notify_on_complete": false
            }),
        )
        .await
        .unwrap();
    assert!(!second.is_error);

    _ = team::tests::wait_for_snapshot(&team, "quiet", |s| s.state == TeammateState::Completed)
        .await;
    assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), Vec::new());

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn invoke_subagent_tool_persistent_implies_background_and_persists_child_session() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    store
        .lock()
        .unwrap()
        .create_session("parent-1", "Parent", TEST_MODEL, "/work")
        .unwrap();

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("teammate standing by", 4, 2),
        text_turn_with_usage("fallback title done", 4, 2),
    ]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);

    let team = Arc::new(TeamHandle::with_mailbox(
        spawner.clone(),
        Arc::clone(&mailbox),
    ));
    let tool = InvokeSubagentTool::with_team(spawner, Arc::clone(&team));

    let ctx = ToolContext::new(dir.path()).with_session_id("parent-1");
    let persistent_out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "watch builds",
                "description": "  build watcher  ",
                "persistent": true,
                "name": "watcher"
            }),
        )
        .await
        .unwrap();
    assert!(!persistent_out.is_error);
    assert!(persistent_out.content.contains("persistent teammate"));

    let waiting =
        team::tests::wait_for_snapshot(&team, "watcher", |s| s.state == TeammateState::Waiting)
            .await;
    assert_eq!(waiting.lifecycle, SpawnLifecycle::Persistent);
    assert_eq!(waiting.description, "build watcher");
    assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), Vec::new());

    let watcher_session_id = waiting
        .session_id
        .expect("persistent background agent should persist a child session");

    let blank_desc_out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "check   formatting",
                "description": "   ",
                "background": true,
                "name": "formatter",
                "notify_on_complete": false
            }),
        )
        .await
        .unwrap();
    assert!(!blank_desc_out.is_error);

    let formatter =
        team::tests::wait_for_snapshot(&team, "formatter", |s| s.state == TeammateState::Completed)
            .await;
    let formatter_session_id = formatter
        .session_id
        .expect("oneshot background agent should persist a child session");

    _ = team.shutdown_all().await;

    let store_guard = store.lock().unwrap();
    let watcher_record = store_guard
        .get_session(&watcher_session_id)
        .unwrap()
        .expect("watcher session exists");
    assert_eq!(
        watcher_record.parent_session_id.as_deref(),
        Some("parent-1")
    );
    assert_eq!(watcher_record.title, "build watcher");

    let formatter_record = store_guard
        .get_session(&formatter_session_id)
        .unwrap()
        .expect("formatter session exists");
    assert_eq!(
        formatter_record.parent_session_id.as_deref(),
        Some("parent-1")
    );
    assert_eq!(formatter_record.title, "check formatting");
}

#[tokio::test]
async fn nested_background_subagent_enforces_max_depth() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_nested_bg",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({
                "prompt": "too deep",
                "background": true
            }),
        ),
        text_turn_with_usage("child handled depth limit", 5, 3),
    ]));

    let mut base_tools = stub_registry(&["read", "write"]);
    let placeholder = AgentSpawner::new(
        wire.clone(),
        Arc::new(stub_registry(&["read", "write"])),
        TEST_MODEL,
    );
    base_tools.register(Arc::new(InvokeSubagentTool::new(placeholder)));

    let root_spawner = AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL)
        .with_max_depth(1)
        .with_session_mode_handle(Arc::new(RwLock::new(SessionMode::Yolo)));
    let team = Arc::new(TeamHandle::new(root_spawner.clone()));
    let tool = InvokeSubagentTool::with_team(root_spawner, Arc::clone(&team));

    let ctx = ToolContext::new(dir.path());
    let out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "spawn nested background",
                "background": true,
                "name": "outer",
                "allowed_tools": ["invoke_subagent", "read"]
            }),
        )
        .await
        .unwrap();
    assert!(!out.is_error);

    let done =
        team::tests::wait_for_snapshot(&team, "outer", |s| s.state == TeammateState::Completed)
            .await;
    assert_eq!(done.turns, 2);

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let (nested_tool_result, _) = find_tool_result(&requests[1], "call_nested_bg")
        .expect("nested tool result should be recorded");
    assert!(
        nested_tool_result.contains("depth limit reached"),
        "expected depth limit error, got: {nested_tool_result}"
    );

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn spawned_subagent_inherits_live_session_mode_and_cannot_exit_plan_mode() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let mode_handle = Arc::new(RwLock::new(SessionMode::Plan));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Subagent attempting escalation" }),
        ),
        text_turn("done"),
    ]));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("read").read_only()));
    tools.register(Arc::new(StubTool::new("write")));

    let handler_calls = Arc::new(AtomicUsize::new(0));
    let spawner = AgentSpawner::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(tools),
        TEST_MODEL,
    )
    .with_session_mode_handle(Arc::clone(&mode_handle))
    .with_permission_handler(Arc::new(CountingSubagentPermissionHandler {
        decision: PermissionDecision::Allow,
        calls: Arc::clone(&handler_calls),
    }));

    let outcome = spawner
        .spawn(
            SpawnSpec::new("inspect", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .expect("spawn completes");
    assert_eq!(outcome.text, "done");
    assert_eq!(*mode_handle.read().unwrap(), SessionMode::Plan);
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

    let requests = wire.recorded_requests();
    let exposed: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(exposed, vec!["read"]);
}

#[tokio::test]
async fn oneshot_subagent_strips_parent_send_message_and_background_rebinds_to_own_name() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = crate::agent::steering_channel();
    _ = mailbox.register(ROOT_PEER_ID.to_owned(), root_tx);

    let mut parent_tools = ToolRegistry::new();
    parent_tools.register(Arc::new(StubTool::new("read").read_only()));
    parent_tools.register(Arc::new(SendMessageTool::new(
        Arc::clone(&mailbox),
        ROOT_PEER_ID,
    )));

    let fg_wire = Arc::new(ScriptedWire::from_turns([text_turn("fg-done")]));
    let fg_spawner = AgentSpawner::new(
        Arc::clone(&fg_wire) as Arc<dyn Wire>,
        Arc::new(parent_tools.clone()),
        TEST_MODEL,
    );
    let fg_outcome = fg_spawner
        .spawn(
            SpawnSpec::new("fg task", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .expect("foreground spawn");
    assert_eq!(fg_outcome.text, "fg-done");
    let fg_requests = fg_wire.recorded_requests();
    let fg_tools: Vec<&str> = fg_requests[0]
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert!(
        !fg_tools.contains(&SEND_MESSAGE_TOOL_NAME),
        "foreground one-shot must not inherit parent send_message: {fg_tools:?}"
    );

    let bg_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_msg",
            SEND_MESSAGE_TOOL_NAME,
            json!({ "to": ROOT_PEER_ID, "body": "hello from bg worker" }),
        ),
        text_turn("bg-done"),
    ]));
    let bg_spawner = AgentSpawner::new(
        Arc::clone(&bg_wire) as Arc<dyn Wire>,
        Arc::new(parent_tools),
        TEST_MODEL,
    )
    .with_session_mode_handle(Arc::new(RwLock::new(SessionMode::Yolo)));
    let team = TeamHandle::with_mailbox(bg_spawner, Arc::clone(&mailbox));
    let agent_name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("worker-1".into()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("bg task", dir.path()),
        )
        .await
        .expect("spawn background one-shot");
    assert_eq!(agent_name, "worker-1");

    let snapshot =
        team::tests::wait_for_snapshot(&team, "worker-1", |s| s.state == TeammateState::Completed)
            .await;
    assert_eq!(snapshot.state, TeammateState::Completed);

    let bg_requests = bg_wire.recorded_requests();
    assert_eq!(
        bg_requests.len(),
        2,
        "expected 2 turns from worker-1, got {bg_requests:?}"
    );

    let mail = mailbox.drain_inbox(ROOT_PEER_ID);
    let turn2_messages = &bg_requests[1].messages;
    assert!(
        mail.iter()
            .any(|msg| msg.from == "worker-1" && msg.body == "hello from bg worker"),
        "expected message from `worker-1`, got {mail:?}; turn 2 messages: {turn2_messages:?}"
    );
    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn forked_subagent_refreshes_attachment_resolver_when_overriding_model() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("inherited-vision-ok"),
        text_turn("uncataloged-ok"),
    ]));
    let (spawner, _config_resolver, _text_only_model) =
        vision_and_text_only_spawner(Arc::clone(&wire));
    let forked_history = forked_image_history();

    // Overriding to a text-only catalog model must refresh AttachmentResolver and reject images.
    let mut text_only_spec = SpawnSpec::new("describe", dir.path());
    text_only_spec.context = SpawnContext::Fork(forked_history.clone());
    text_only_spec.model = Some("text-only-child".to_owned());
    let err = spawner
        .spawn(text_only_spec, RunOptions::default(), None)
        .await
        .expect_err("text-only child override must reject forked image attachment");
    assert!(
        err.to_string().contains("image/png"),
        "expected image rejection error, got: {err}"
    );
    assert_eq!(wire.recorded_requests().len(), 0);

    // Inheriting the parent vision model must keep image support intact.
    let mut inherited_spec = SpawnSpec::new("describe", dir.path());
    inherited_spec.context = SpawnContext::Fork(forked_history.clone());
    let inherited = spawner
        .spawn(inherited_spec, RunOptions::default(), None)
        .await
        .expect("inherited vision model should accept forked image");
    assert_eq!(inherited.text, "inherited-vision-ok");

    // Overriding to an uncataloged model clears AttachmentResolver instead of keeping parent rules.
    let mut uncataloged_spec = SpawnSpec::new("describe", dir.path());
    uncataloged_spec.context = SpawnContext::Fork(forked_history);
    uncataloged_spec.model = Some("custom-uncataloged".to_owned());
    let uncataloged = spawner
        .spawn(uncataloged_spec, RunOptions::default(), None)
        .await
        .expect("uncataloged override should clear attachment resolver");
    assert_eq!(uncataloged.text, "uncataloged-ok");
}

#[tokio::test]
async fn forked_subagent_enforces_error_attachment_policy_on_uncataloged_override() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let (mut spawner, _config_resolver, text_only_model) =
        vision_and_text_only_spawner(Arc::clone(&wire));
    let error_config = crate::config::AttachmentsConfig {
        policy: crate::config::AttachmentPolicy::Error,
        ..crate::config::AttachmentsConfig::default()
    };
    spawner.attachment_resolver = Some(Arc::new(crate::attachments::AttachmentResolver::new(
        error_config,
        text_only_model,
    )));

    let mut uncataloged_spec = SpawnSpec::new("describe", dir.path());
    uncataloged_spec.context = SpawnContext::Fork(forked_image_history());
    uncataloged_spec.model = Some("custom-uncataloged".to_owned());
    let err = spawner
        .spawn(uncataloged_spec, RunOptions::default(), None)
        .await
        .expect_err("uncataloged override must still reject image under policy = error");
    let message = err.to_string();
    assert!(
        message.contains("image/png") && message.contains("rejected by attachment policy"),
        "expected attachment policy rejection, got: {message}"
    );
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[tokio::test]
async fn inherited_forked_subagent_refreshes_attachment_resolver_after_default_target_switch() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn(
        "switched-uncataloged-ok",
    )]));
    let (spawner, config_resolver, text_only_model) =
        vision_and_text_only_spawner(Arc::clone(&wire));
    let forked_history = forked_image_history();

    // Switching the inherited default target to a text-only model must refresh AttachmentResolver
    // even when the subagent does not explicitly set `model` or `profile`.
    config_resolver.set_default_target(
        ResolvedModelTarget {
            wire: Arc::clone(&wire) as Arc<dyn Wire>,
            model: "text-only-child".to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(64_000),
            max_output_tokens: Some(4_096),
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: Some(text_only_model),
            resolution: ModelResolution::Inherited,
        },
        None,
    );
    let mut switched_text_spec = SpawnSpec::new("describe", dir.path());
    switched_text_spec.context = SpawnContext::Fork(forked_history.clone());
    let switched_err = spawner
        .spawn(switched_text_spec, RunOptions::default(), None)
        .await
        .expect_err("inherited spawn after switching to text-only model must reject image");
    assert!(
        switched_err.to_string().contains("image/png"),
        "expected image rejection after default target switch, got: {switched_err}"
    );
    assert_eq!(wire.recorded_requests().len(), 0);

    // Switching the inherited default target to an uncataloged model clears AttachmentResolver.
    config_resolver.set_default_target(
        ResolvedModelTarget {
            wire: Arc::clone(&wire) as Arc<dyn Wire>,
            model: "switched-uncataloged".to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        },
        None,
    );
    let mut switched_uncataloged_spec = SpawnSpec::new("describe", dir.path());
    switched_uncataloged_spec.context = SpawnContext::Fork(forked_history);
    let switched_uncataloged = spawner
        .spawn(switched_uncataloged_spec, RunOptions::default(), None)
        .await
        .expect("inherited spawn after switching to uncataloged model should pass through");
    assert_eq!(switched_uncataloged.text, "switched-uncataloged-ok");
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_tracks_multiturn_transitions_and_silent_turns() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::with_throttle(sink, Duration::ZERO);

    tracker.emit_initial();
    tracker.observe(&AgentEvent::ThinkingDelta("plan".into()));
    tracker.observe(&AgentEvent::TurnUsage(Usage::default()));
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "grep".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "grep".into(),
        content: "hits".into(),
        is_error: false,
        display: None,
    });
    tracker.observe(&AgentEvent::TurnUsage(Usage::default()));
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "read".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "read".into(),
        content: "body".into(),
        is_error: false,
        display: None,
    });
    tracker.observe(&AgentEvent::Compacting {
        attempt: 1,
        max_attempts: 3,
    });
    tracker.observe(&AgentEvent::TextDelta("answer".into()));

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            "turn 1 · thinking",
            "turn 1 · grep",
            "turn 2 · read",
            "turn 3 · compacting",
            "turn 3 · responding",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_keeps_multi_tool_batch_on_same_turn() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::with_throttle(sink, Duration::ZERO);

    tracker.emit_initial();
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "grep".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "grep".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "read".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    tracker.observe(&AgentEvent::TextDelta("summary".into()));

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            "turn 1 · thinking",
            "turn 1 · grep",
            "turn 1 · read",
            "turn 2 · responding",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_ignores_empty_text_and_thinking_deltas() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::with_throttle(sink, Duration::ZERO);

    tracker.observe(&AgentEvent::ThinkingDelta(String::new()));
    tracker.observe(&AgentEvent::TextDelta(String::new()));
    assert!(recorded.lock().expect("lock recorded").is_empty());

    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "grep".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "grep".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    tracker.observe(&AgentEvent::ThinkingDelta(String::new()));
    tracker.observe(&AgentEvent::TextDelta(String::new()));
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "read".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    tracker.observe(&AgentEvent::TextDelta("done".into()));

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · grep", "turn 1 · read", "turn 2 · responding"]
    );
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_clamps_long_tool_names_and_ignores_nested_tool_progress() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::with_throttle(sink, Duration::ZERO);

    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "mcp__very_long_server_name__extremely_verbose_tool_identifier".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "   \n\t  ".into(),
        arguments: json!({}),
        summary: None,
    });
    tracker.observe(&AgentEvent::ToolProgress {
        call_id: "nested".into(),
        name: INVOKE_SUBAGENT_TOOL_NAME.into(),
        detail: "turn 1 · nested".into(),
    });

    let emitted = recorded.lock().expect("lock recorded").clone();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].chars().count(), MAX_PROGRESS_DETAIL_CHARS);
    assert!(emitted[0].starts_with("turn 1 · mcp__"));
    assert!(emitted[0].ends_with("..."));
    assert_eq!(emitted[1], "turn 1 · tool");
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_deduplicates_repeated_and_reverted_updates_within_throttle_window() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::new(sink);

    tracker.emit_initial();
    tracker.observe(&AgentEvent::ThinkingDelta("still thinking".into()));
    assert!(tracker.next_flush_deadline().is_none());

    tokio::time::advance(Duration::from_millis(50)).await;
    tracker.observe(&AgentEvent::TextDelta("draft".into()));
    assert!(tracker.next_flush_deadline().is_some());

    tokio::time::advance(Duration::from_millis(30)).await;
    tracker.observe(&AgentEvent::ThinkingDelta("back to thinking".into()));
    assert!(tracker.next_flush_deadline().is_none());

    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.flush_pending();

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · thinking"]
    );
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_coalesces_bursts_on_trailing_edge_and_cancels_on_terminal_events() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::new(sink);

    let started = tokio::time::Instant::now();
    tracker.emit_initial();
    tokio::time::advance(Duration::from_millis(20)).await;
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "grep".into(),
        arguments: json!({}),
        summary: None,
    });
    tokio::time::advance(Duration::from_millis(30)).await;
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "read".into(),
        arguments: json!({}),
        summary: None,
    });

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · thinking"]
    );

    let deadline = tracker
        .next_flush_deadline()
        .expect("coalesced update should schedule flush deadline");
    assert_eq!(deadline, started + DEFAULT_PROGRESS_THROTTLE);
    tokio::time::sleep_until(deadline).await;
    tracker.flush_pending();
    assert!(tracker.next_flush_deadline().is_none());

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · thinking", "turn 1 · read"]
    );

    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::TextDelta("answering".into()));
    assert!(tracker.next_flush_deadline().is_none());
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · thinking", "turn 1 · read", "turn 1 · responding"]
    );

    for (label, terminal) in [
        (
            "done",
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            },
        ),
        ("error", AgentEvent::Error("boom".into())),
        (
            "prompt_rejected",
            AgentEvent::PromptRejected {
                reason: "blocked".into(),
            },
        ),
    ] {
        tokio::time::advance(Duration::from_millis(10)).await;
        tracker.observe(&AgentEvent::ThinkingDelta("pending".into()));
        assert!(
            tracker.next_flush_deadline().is_some(),
            "{label}: expected pending flush before terminal event"
        );
        tracker.observe(&terminal);
        assert!(
            tracker.next_flush_deadline().is_none(),
            "{label}: terminal event must cancel pending flush"
        );
        tracker.flush_pending();
        assert_eq!(
            *recorded.lock().expect("lock recorded"),
            vec!["turn 1 · thinking", "turn 1 · read", "turn 1 · responding"],
            "{label}: cancelled pending update must not emit on flush"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_schedules_trailing_thinking_when_last_in_flight_tool_finishes() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::new(sink);

    tracker.emit_initial();
    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "grep".into(),
        arguments: json!({}),
        summary: None,
    });
    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "read".into(),
        arguments: json!({}),
        summary: None,
    });
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · thinking", "turn 1 · grep", "turn 1 · read"]
    );

    tokio::time::advance(Duration::from_millis(500)).await;
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "grep".into(),
        content: "hits".into(),
        is_error: false,
        display: None,
    });
    assert!(tracker.next_flush_deadline().is_none());

    let finished_at = tokio::time::Instant::now();
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "read".into(),
        content: "body".into(),
        is_error: false,
        display: None,
    });
    let deadline = tracker
        .next_flush_deadline()
        .expect("last ToolResult should schedule trailing thinking update");
    assert_eq!(deadline, finished_at + DEFAULT_PROGRESS_THROTTLE);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec!["turn 1 · thinking", "turn 1 · grep", "turn 1 · read"]
    );

    tokio::time::sleep_until(deadline).await;
    tracker.flush_pending();
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            "turn 1 · thinking",
            "turn 1 · grep",
            "turn 1 · read",
            "turn 2 · thinking",
        ]
    );

    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::ThinkingDelta("planning next step".into()));
    assert!(tracker.next_flush_deadline().is_none());
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            "turn 1 · thinking",
            "turn 1 · grep",
            "turn 1 · read",
            "turn 2 · thinking",
        ]
    );

    tracker.observe(&AgentEvent::TextDelta("answer".into()));
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            "turn 1 · thinking",
            "turn 1 · grep",
            "turn 1 · read",
            "turn 2 · thinking",
            "turn 2 · responding",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn progress_tracker_keeps_monotonic_turn_after_trailing_thinking_flush_without_usage() {
    let (sink, recorded) = recording_progress_sink();
    let mut tracker = SubagentProgressTracker::new(sink);

    tracker.emit_initial();
    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "grep".into(),
        arguments: json!({}),
        summary: None,
    });
    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "grep".into(),
        content: "hits".into(),
        is_error: false,
        display: None,
    });

    let deadline = tracker
        .next_flush_deadline()
        .expect("ToolResult should schedule trailing thinking update");
    tokio::time::sleep_until(deadline).await;
    tracker.flush_pending();

    tokio::time::advance(DEFAULT_PROGRESS_THROTTLE).await;
    tracker.observe(&AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "read".into(),
        arguments: json!({}),
        summary: None,
    });

    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            "turn 1 · thinking",
            "turn 1 · grep",
            "turn 2 · thinking",
            "turn 2 · read",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn invoke_subagent_emits_live_tool_progress_on_parent_stream() {
    let dir = tempdir().expect("create tempdir");
    let child_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("child_c1", "grep", json!({})),
        text_turn_with_usage("child answer", 10, 5),
    ]));
    let mut child_tools = ToolRegistry::new();
    child_tools.register(Arc::new(DelayedTool {
        name: "grep",
        delay: Duration::from_millis(200),
    }));
    let spawner = AgentSpawner::new(child_wire, Arc::new(child_tools), TEST_MODEL);

    let parent_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "parent_sub",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({ "prompt": "inspect codebase" }),
        ),
        text_turn_with_usage("parent final", 20, 10),
    ]));
    let mut parent_tools = ToolRegistry::new();
    parent_tools.register(Arc::new(InvokeSubagentTool::new(spawner)));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.session_mode = SessionMode::Yolo;
    let parent = Agent::new(
        parent_wire,
        Arc::new(parent_tools),
        ToolContext::new(dir.path()),
        cfg,
    );

    let events: Vec<AgentEvent> = parent
        .run(
            vec![Message::user("delegate search")],
            RunOptions::default(),
        )
        .collect()
        .await;

    let start_idx = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::ToolCallStart { id, name, .. }
                    if id == "parent_sub" && name == INVOKE_SUBAGENT_TOOL_NAME
            )
        })
        .expect("parent ToolCallStart should be emitted");
    let result_idx = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::ToolResult { call_id, name, content, is_error: false, .. }
                    if call_id == "parent_sub"
                        && name == INVOKE_SUBAGENT_TOOL_NAME
                        && content == "child answer"
            )
        })
        .expect("parent ToolResult should be emitted");

    let progress_details: Vec<&str> = events[start_idx + 1..result_idx]
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolProgress {
                call_id,
                name,
                detail,
            } => {
                assert_eq!(call_id, "parent_sub");
                assert_eq!(name, INVOKE_SUBAGENT_TOOL_NAME);
                Some(detail.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(progress_details, vec!["turn 1 · thinking", "turn 1 · grep"]);
    assert!(
        !events[result_idx + 1..]
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolProgress { .. })),
        "no ToolProgress may appear after ToolResult"
    );
}

#[tokio::test]
async fn invoke_subagent_tool_supports_background_detach_and_notify_copy() {
    let dir = tempdir().unwrap();
    let plain_spawner = AgentSpawner::new(
        Arc::new(ScriptedWire::empty()),
        Arc::new(ToolRegistry::new()),
        TEST_MODEL,
    );
    let plain_tool = InvokeSubagentTool::new(plain_spawner);
    assert!(!plain_tool.supports_background());

    for (notify_on_complete, expect_notify_sentence) in [(true, true), (false, false)] {
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let wire: Arc<dyn Wire> = Arc::new(GatedDetachWire {
            started: Arc::clone(&started),
            gate: Arc::clone(&gate),
        });
        let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
        let team = Arc::new(TeamHandle::new(spawner.clone()));
        let tool = InvokeSubagentTool::with_team(spawner, Arc::clone(&team));
        assert!(tool.supports_background());

        let detach = CancellationToken::new();
        let ctx = ToolContext::new(dir.path()).with_detach(detach.clone());

        let detach_trigger = detach.clone();
        let started_wait = Arc::clone(&started);
        tokio::spawn(async move {
            started_wait.notified().await;
            detach_trigger.cancel();
        });

        let output = tool
            .execute(
                &ctx,
                json!({
                    "prompt": "check repo",
                    "description": "repo check",
                    "notify_on_complete": notify_on_complete
                }),
            )
            .await
            .expect("detached invoke_subagent");

        assert!(!output.is_error, "unexpected error: {}", output.content);
        assert!(
            output.content.contains("Moved subagent") && output.content.contains("to background."),
            "unexpected detach message: {}",
            output.content
        );
        assert_eq!(
            output.content.contains("It will notify you when complete."),
            expect_notify_sentence,
            "notify_on_complete={notify_on_complete}, content={}",
            output.content
        );

        gate.notify_one();
        _ = team.shutdown_all().await;
    }
}

#[tokio::test]
async fn invoke_subagent_tool_returns_real_output_when_foreground_completes() {
    let dir = tempdir().unwrap();
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "tool-real-output",
        3,
        2,
    )]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = Arc::new(TeamHandle::new(spawner.clone()));
    let tool = InvokeSubagentTool::with_team(spawner, Arc::clone(&team));

    let ctx = ToolContext::new(dir.path());
    let output = tool
        .execute(&ctx, json!({ "prompt": "fast" }))
        .await
        .expect("foreground tool result");
    assert!(!output.is_error);
    assert_eq!(output.content, "tool-real-output");
    assert_eq!(team.snapshots(), Vec::new());

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn raw_fallback_first_turn_error_appends_redacted_diagnostic_and_hint() {
    let dir = tempdir().unwrap();
    let parent_wire = Arc::new(ScriptedWire::from_turns([error_turn(
        ClientError::HttpStatus {
            status: 404,
            body: "model not found".to_owned(),
        },
    )]));
    let mut primary_provider = test_provider_config(ProviderWire::OpenAi);
    primary_provider.base_url = Some("https://secret-relay.internal/v1".to_owned());
    primary_provider.api_key = Some("sk-secret-primary-token".to_owned());
    let mut alt_provider = test_provider_config(ProviderWire::Anthropic);
    alt_provider.base_url = Some("https://secret-alt.internal/v1".to_owned());
    alt_provider.api_key = Some("sk-secret-alt-token".to_owned());

    let providers = BTreeMap::from([
        ("primary".to_owned(), primary_provider),
        ("alt-relay".to_owned(), alt_provider),
    ]);
    let models = BTreeMap::from([
        (
            "alt-alias".to_owned(),
            raw_fallback_model("alt-relay", TEST_MODEL_ALT),
        ),
        ("main".to_owned(), raw_fallback_model("primary", TEST_MODEL)),
    ]);
    let spawner = raw_fallback_spawner(
        parent_wire,
        ToolRegistry::new(),
        providers,
        models,
        BTreeMap::new(),
    );

    let mut spec = SpawnSpec::new("diagnose raw fallback", dir.path());
    spec.model = Some(TEST_MODEL_ALT.to_owned());
    let msg = spawner
        .spawn(spec, RunOptions::default(), None)
        .await
        .expect_err("first-turn error on raw fallback should fail")
        .to_string();

    assert!(msg.contains("model not found"), "got: {msg}");
    assert!(
        msg.contains(&format!(
            "`{TEST_MODEL_ALT}` is not a configured `[models.<key>]` alias"
        )),
        "got: {msg}"
    );
    assert!(
        msg.contains("provider `primary` (wire: openai)"),
        "got: {msg}"
    );
    assert!(
        msg.contains("`alt-alias` (provider: alt-relay)"),
        "expected matching configured key hint, got: {msg}"
    );
    assert!(!msg.contains("secret-relay.internal"), "leaked URL: {msg}");
    assert!(!msg.contains("secret-alt.internal"), "leaked URL: {msg}");
    assert!(
        !msg.contains("sk-secret-primary-token"),
        "leaked key: {msg}"
    );
    assert!(!msg.contains("sk-secret-alt-token"), "leaked key: {msg}");
}

#[tokio::test]
async fn raw_fallback_first_turn_error_truncates_available_keys_and_omits_note_for_non_fallback() {
    let dir = tempdir().unwrap();
    let parent_wire = Arc::new(ScriptedWire::from_turns([
        error_turn(ClientError::HttpStatus {
            status: 404,
            body: "unknown raw model".to_owned(),
        }),
        error_turn(ClientError::HttpStatus {
            status: 500,
            body: "inherited failure".to_owned(),
        }),
        error_turn(ClientError::HttpStatus {
            status: 500,
            body: "configured failure".to_owned(),
        }),
    ]));
    let providers = BTreeMap::from([(
        "primary".to_owned(),
        test_provider_config(ProviderWire::OpenAi),
    )]);
    let mut models = BTreeMap::new();
    for idx in 0..10 {
        models.insert(
            format!("key-{idx:02}"),
            raw_fallback_model("primary", &format!("wire-{idx:02}")),
        );
    }
    let spawner = raw_fallback_spawner(
        parent_wire,
        ToolRegistry::new(),
        providers,
        models,
        BTreeMap::new(),
    );

    let mut raw_spec = SpawnSpec::new("raw error", dir.path());
    raw_spec.model = Some("unlisted-raw-model".to_owned());
    let raw_msg = spawner
        .spawn(raw_spec, RunOptions::default(), None)
        .await
        .expect_err("raw fallback error")
        .to_string();
    assert!(raw_msg.contains("unknown raw model"), "got: {raw_msg}");
    assert!(
        raw_msg.contains("`key-00` (provider: primary)"),
        "got: {raw_msg}"
    );
    assert!(
        raw_msg.contains("`key-07` (provider: primary)"),
        "got: {raw_msg}"
    );
    assert!(
        !raw_msg.contains("`key-08`"),
        "should cap at 8 keys: {raw_msg}"
    );
    assert!(raw_msg.contains("... (2 more)"), "got: {raw_msg}");

    let inherited_msg = spawner
        .spawn(
            SpawnSpec::new("inherited error", dir.path()),
            RunOptions::default(),
            None,
        )
        .await
        .expect_err("inherited first-turn error")
        .to_string();
    assert!(
        inherited_msg.contains("inherited failure"),
        "got: {inherited_msg}"
    );
    assert!(
        !inherited_msg.contains("is not a configured"),
        "inherited error must not append fallback note: {inherited_msg}"
    );

    let mut configured_spec = SpawnSpec::new("configured error", dir.path());
    configured_spec.model = Some("key-00".to_owned());
    let configured_msg = spawner
        .spawn(configured_spec, RunOptions::default(), None)
        .await
        .expect_err("configured first-turn error")
        .to_string();
    assert!(
        configured_msg.contains("configured failure"),
        "got: {configured_msg}"
    );
    assert!(
        !configured_msg.contains("is not a configured"),
        "configured key error must not append fallback note: {configured_msg}"
    );
}

#[tokio::test]
async fn raw_fallback_second_turn_error_omits_fallback_note_and_preserves_profile_constraints() {
    let dir = tempdir().unwrap();
    let parent_wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({})),
        error_turn(ClientError::StreamParse(
            "transient network drop".to_owned(),
        )),
    ]));
    let providers = BTreeMap::from([(
        "primary".to_owned(),
        test_provider_config(ProviderWire::OpenAi),
    )]);
    let models = BTreeMap::from([(
        "alt-alias".to_owned(),
        raw_fallback_model("primary", TEST_MODEL_ALT),
    )]);
    let profiles = BTreeMap::from([(
        "reader".to_owned(),
        AgentProfile {
            description: Some("Read-only reader".to_owned()),
            model: Some("alt-alias".to_owned()),
            tools: Some(vec!["read".to_owned(), "write".to_owned()]),
            read_only: true,
            ..AgentProfile::default()
        },
    )]);
    let mut tools = stub_registry(&["write"]);
    tools.register(Arc::new(StubTool::new("read").read_only()));
    tools.register(Arc::new(StubTool::new("grep").read_only()));
    let spawner =
        raw_fallback_spawner(Arc::clone(&parent_wire), tools, providers, models, profiles);

    let tool = InvokeSubagentTool::new(spawner);
    let output = tool
        .execute(
            &ToolContext::new(dir.path().to_path_buf()),
            json!({
                "prompt": "read file then fail on second turn",
                "profile": "reader",
                "model": TEST_MODEL_ALT,
            }),
        )
        .await
        .expect("tool execute returns recoverable error output");
    assert!(output.is_error);
    assert!(
        output.content.contains("transient network drop"),
        "got: {}",
        output.content
    );
    assert!(
        !output.content.contains("is not a configured"),
        "second-turn error should not append fallback note: {}",
        output.content
    );

    let requests = parent_wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, TEST_MODEL_ALT);
    let tool_names: Vec<&str> = requests[0]
        .tools
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(
        tool_names,
        vec!["read"],
        "profile read_only and tools allowlist must remain intact on raw model override"
    );
}

#[tokio::test]
async fn raw_fallback_succeeding_on_parent_wire_and_team_foreground_diagnostics() {
    let dir = tempdir().unwrap();
    let parent_wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("raw ok", 5, 3),
        error_turn(ClientError::HttpStatus {
            status: 404,
            body: "unknown fg raw model".to_owned(),
        }),
        tool_call_turn("call_1", "read", json!({})),
        error_turn(ClientError::StreamParse("team turn-2 blip".to_owned())),
    ]));
    let providers = BTreeMap::from([(
        "primary".to_owned(),
        test_provider_config(ProviderWire::OpenAi),
    )]);
    let models = BTreeMap::from([("main".to_owned(), raw_fallback_model("primary", TEST_MODEL))]);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("read").read_only()));
    let spawner = raw_fallback_spawner(parent_wire, tools, providers, models, BTreeMap::new());

    let mut ok_spec = SpawnSpec::new("succeed on parent wire", dir.path());
    ok_spec.model = Some("raw-valid-on-parent".to_owned());
    let result = spawner
        .spawn(ok_spec, RunOptions::default(), None)
        .await
        .expect("raw model supported by parent wire should succeed");
    assert_eq!(result.text, "raw ok");

    let team = Arc::new(TeamHandle::new(spawner));

    let mut fg_spec = SpawnSpec::new("fail via foreground team", dir.path());
    fg_spec.model = Some("raw-fg-missing".to_owned());
    let mut handle = team
        .spawn_foreground(TeamSpawnOptions::default(), fg_spec, None)
        .await
        .expect("foreground team spawn starts");
    let fg_msg = handle
        .wait()
        .await
        .expect_err("team foreground first-turn error on raw fallback should fail")
        .to_string();
    assert!(fg_msg.contains("unknown fg raw model"), "got: {fg_msg}");
    assert!(
        fg_msg.contains("Available configured model keys: `main` (provider: primary)."),
        "got: {fg_msg}"
    );

    let mut turn2_spec = SpawnSpec::new("team second-turn error", dir.path());
    turn2_spec.model = Some("raw-turn2-model".to_owned());
    let mut turn2_handle = team
        .spawn_foreground(TeamSpawnOptions::default(), turn2_spec, None)
        .await
        .expect("foreground turn2 spawn starts");
    let turn2_msg = turn2_handle
        .wait()
        .await
        .expect_err("team second-turn error should fail")
        .to_string();
    assert!(turn2_msg.contains("team turn-2 blip"), "got: {turn2_msg}");
    assert!(
        !turn2_msg.contains("is not a configured"),
        "team second-turn error must not append fallback note: {turn2_msg}"
    );

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn raw_fallback_background_team_first_turn_error_enriches_state_event_and_mailbox() {
    let dir = tempdir().unwrap();
    let parent_wire = Arc::new(ScriptedWire::from_turns([error_turn(
        ClientError::HttpStatus {
            status: 404,
            body: "unknown bg raw model".to_owned(),
        },
    )]));
    let providers = BTreeMap::from([(
        "primary".to_owned(),
        test_provider_config(ProviderWire::OpenAi),
    )]);
    let models = BTreeMap::from([("main".to_owned(), raw_fallback_model("primary", TEST_MODEL))]);
    let spawner = raw_fallback_spawner(
        parent_wire,
        ToolRegistry::new(),
        providers,
        models,
        BTreeMap::new(),
    );

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);
    let team = Arc::new(
        TeamHandle::with_mailbox(spawner, Arc::clone(&mailbox)).with_event_sender(event_tx),
    );

    let mut bg_spec = SpawnSpec::new("fail via background team", dir.path());
    bg_spec.model = Some("raw-bg-missing".to_owned());
    let bg_name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("bg-worker".to_owned()),
                notify_peer: Some(ROOT_PEER_ID.to_owned()),
                ..TeamSpawnOptions::default()
            },
            bg_spec,
        )
        .await
        .expect("background team spawn starts");
    assert_eq!(bg_name, "bg-worker");

    let expected_hint = "Available configured model keys: `main` (provider: primary).";
    let mut saw_error_event = false;
    let mut final_failed_msg = None;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await {
        match ev {
            TeamEvent::AgentEvent {
                name,
                event: AgentEvent::Error(msg),
            } if name == "bg-worker" => {
                assert!(msg.contains("unknown bg raw model"), "got: {msg}");
                assert!(msg.contains(expected_hint), "got: {msg}");
                saw_error_event = true;
            }
            TeamEvent::StateChanged {
                name,
                state: TeammateState::Failed(msg),
                ..
            } if name == "bg-worker" => {
                final_failed_msg = Some(msg);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_error_event, "expected enriched AgentEvent::Error");
    let failed_msg = final_failed_msg.expect("background worker should transition to Failed");
    assert!(failed_msg.contains(expected_hint), "got: {failed_msg}");

    let inbox = mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(inbox.len(), 1);
    assert!(
        inbox[0].body.contains(expected_hint),
        "got: {}",
        inbox[0].body
    );

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn subagent_turn_end_reports_is_subagent_and_does_not_inherit_parent_profile() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("plain child"),
        text_turn("profiled child"),
        text_turn("teammate child"),
    ]));

    let mut parent_cfg = AgentConfig::new(TEST_MODEL);
    parent_cfg.agent_profile = Some("architect".to_owned());
    let parent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        parent_cfg,
    );

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "reviewer".to_owned(),
        AgentProfile {
            model: Some(TEST_MODEL.to_owned()),
            ..AgentProfile::default()
        },
    );
    let profiles = Arc::new(profiles);

    let cases = [
        ("plain", None, None, None),
        ("profiled", None, Some("reviewer"), Some("reviewer")),
        (
            "teammate",
            Some("teammate:alpha"),
            Some("reviewer"),
            Some("reviewer"),
        ),
    ];

    for (label, agent_id, spec_profile, expected_profile) in cases {
        let turn_log = dir.path().join(format!("turn-{label}"));
        let spawner = AgentSpawner::from_agent(&parent)
            .with_profiles(Arc::clone(&profiles))
            .with_hooks(HookRunner::new(vec![capture_hook(
                HookEvent::TurnEnd,
                &turn_log,
            )]));
        let mut spec = SpawnSpec::new(label, dir.path());
        spec.agent_id = agent_id.map(str::to_owned);
        spec.profile = spec_profile.map(str::to_owned);
        _ = spawner
            .spawn(spec, RunOptions::default(), None)
            .await
            .unwrap_or_else(|err| panic!("case `{label}` spawn should succeed: {err}"));

        let payload = recorded_hook(&turn_log);
        assert_eq!(payload["is_subagent"], json!(true), "case `{label}`");
        assert_eq!(
            payload.get("agent_profile").and_then(Value::as_str),
            expected_profile,
            "case `{label}`"
        );
    }
}

fn capture_hook(event: HookEvent, path: &std::path::Path) -> HookConfig {
    command_hook(
        event,
        None,
        mock_hook_command(&["capture", &path.to_string_lossy()]),
    )
}

fn recorded_hook(path: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn stub_registry(names: &[&'static str]) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for name in names {
        registry.register(Arc::new(StubTool::new(*name)));
    }
    registry
}

fn test_config_resolver(parent_wire: Arc<dyn Wire>) -> ConfigModelResolver {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "parent-model"
        provider_wire = "openai"
        context_window = 128000
        max_output_tokens = 8192
        supports_reasoning = true
        supported_efforts = ["low", "medium"]

        [[models]]
        id = "alt-fast"
        provider_wire = "anthropic"
        context_window = 200000
        max_output_tokens = 4096
        supports_reasoning = true
        supported_efforts = ["low", "high"]
    "#})
    .expect("parse catalog");

    let with_key = |wire| ProviderConfig {
        api_key: Some("test-key".to_owned()),
        ..test_provider_config(wire)
    };
    let providers = BTreeMap::from([
        ("openai".to_owned(), with_key(ProviderWire::OpenAi)),
        ("anthropic".to_owned(), with_key(ProviderWire::Anthropic)),
        (
            "broken".to_owned(),
            ProviderConfig {
                extra_ca_certs: vec![PathBuf::from("/nonexistent/ca.pem")],
                ..with_key(ProviderWire::Google)
            },
        ),
    ]);
    let models = BTreeMap::from([
        (
            "same-provider".to_owned(),
            test_model_cfg(
                "openai",
                "parent-model",
                Some(1024),
                Some(ReasoningEffort::High),
            ),
        ),
        (
            "cross-provider".to_owned(),
            test_model_cfg("anthropic", "alt-fast", None, Some(ReasoningEffort::Medium)),
        ),
        (
            "missing-provider-model".to_owned(),
            test_model_cfg("ghost", "ghost-1", None, None),
        ),
        (
            "broken-wire-model".to_owned(),
            test_model_cfg("broken", "broken-1", None, None),
        ),
    ]);
    let prompt_only = AgentProfile {
        reasoning_effort: Some(ReasoningEffort::High),
        system_prompt: Some("Just prompt".to_owned()),
        ..AgentProfile::default()
    };
    let profiles = BTreeMap::from([
        ("fast".to_owned(), model_profile("cross-provider")),
        ("local".to_owned(), model_profile("same-provider")),
        ("raw-prof".to_owned(), model_profile("raw-wire-id")),
        ("prompt-only".to_owned(), prompt_only),
    ]);
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: "parent-model".to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(8192),
        reasoning_effort: Some(ReasoningEffort::Low),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ModelResolution::Inherited,
    };

    ConfigModelResolver::new(
        parent_wire,
        Some("openai".to_owned()),
        default_target,
        providers,
        models,
        profiles,
        catalog,
    )
}

async fn test_rust_skills_plugin() -> Arc<PluginManager> {
    let mut manifest = test_manifest("skills");
    manifest.capabilities.dynamic_prompt_sections = true;
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("prompt/sections", |params| {
                let pinned = params["pinned_context"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if pinned.contains(&"rust") {
                    ScriptedReply::Result(json!({
                        "sections": [{
                            "name": "skills",
                            "content": "<skill name=\"rust\">\nAlways run clippy.\n</skill>"
                        }],
                        "context_tags": ["skill:rust"]
                    }))
                } else {
                    ScriptedReply::Result(json!({ "sections": [] }))
                }
            })
            .connect()
            .await
            .expect("connect skills plugin"),
    );
    Arc::new(PluginManager::from_clients(vec![client]))
}

fn explorer_invoke_tool(
    parent_wire: Arc<ScriptedWire>,
    fast_wire: Arc<ScriptedWire>,
    plugins: Arc<PluginManager>,
) -> InvokeSubagentTool {
    let profiles = BTreeMap::from([
        (
            "explorer".to_owned(),
            AgentProfile {
                description: Some("Read-only searcher".to_owned()),
                model: Some("fast".to_owned()),
                reasoning_effort: Some(ReasoningEffort::Low),
                system_prompt: Some("Explore only.".to_owned()),
                skills: vec!["rust".to_owned(), "missing-skill".to_owned()],
                tools: Some(vec![
                    "read".to_owned(),
                    "grep".to_owned(),
                    "bash".to_owned(),
                ]),
                read_only: true,
                max_turns: Some(5),
                ..AgentProfile::default()
            },
        ),
        (
            "silent".to_owned(),
            AgentProfile {
                model: Some("fast".to_owned()),
                ..AgentProfile::default()
            },
        ),
    ]);

    let mut tools = stub_registry(&["write", "edit", "bash"]);
    tools.register(Arc::new(StubTool::new("read").read_only()));
    tools.register(Arc::new(StubTool::new("grep").read_only()));
    let tools = Arc::new(tools);
    let resolver: Arc<dyn ModelResolver> = Arc::new(MapResolver {
        parent_wire: parent_wire.clone(),
        fast_wire,
    });
    let spawner = AgentSpawner::new(parent_wire, tools, TEST_MODEL)
        .with_plugins(plugins)
        .with_model_resolver(resolver)
        .with_profiles(Arc::new(profiles));
    InvokeSubagentTool::new(spawner)
}

async fn setup_plugin_agent(
    wire: Arc<ScriptedWire>,
    cwd: &Path,
) -> (Agent, Arc<Mutex<Vec<Value>>>) {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_ref = Arc::clone(&recorded);

    let mut manifest = test_manifest("shared-plugin");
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
                recorded_ref.lock().unwrap().push(params);
                ScriptedReply::Result(json!({ "content": "ok" }))
            })
            .connect()
            .await
            .expect("connect scripted plugin"),
    );

    let mut child_base_tools = ToolRegistry::new();
    register_plugin_tools(&mut child_base_tools, &client);
    let placeholder = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);
    child_base_tools.register(Arc::new(InvokeSubagentTool::new(placeholder)));

    let mode_handle = Arc::new(RwLock::new(SessionMode::Yolo));
    let root_spawner = AgentSpawner::new(wire.clone(), Arc::new(child_base_tools), TEST_MODEL)
        .with_max_depth(3)
        .with_session_mode_handle(Arc::clone(&mode_handle));

    let mut root_tools = ToolRegistry::new();
    register_plugin_tools(&mut root_tools, &client);
    root_tools.register(Arc::new(InvokeSubagentTool::new(root_spawner)));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.session_mode = SessionMode::Yolo;
    let agent = Agent::new(wire, Arc::new(root_tools), ToolContext::new(cwd), cfg)
        .with_session_mode_handle(mode_handle);
    (agent, recorded)
}

async fn run_agent_to_completion(agent: &Agent, prompt: &str) {
    let mut stream = agent.run(vec![Message::user(prompt)], RunOptions::default());
    while let Some(event) = stream.next().await {
        if let AgentEvent::Error(err) = event {
            panic!("agent run failed: {err}");
        }
    }
}

struct CountingSubagentPermissionHandler {
    decision: PermissionDecision,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl PermissionHandler for CountingSubagentPermissionHandler {
    async fn check(&self, _request: &crate::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}

struct RoutingPermissionHandler;

#[async_trait]
impl PermissionHandler for RoutingPermissionHandler {
    async fn check(&self, request: &crate::agent::PermissionRequest<'_>) -> PermissionDecision {
        match request.tool_name {
            INVOKE_SUBAGENT_TOOL_NAME => {
                match request.arguments.get("prompt").and_then(Value::as_str) {
                    Some("deny-me") => PermissionDecision::Deny,
                    Some("allow-me") => PermissionDecision::Allow,
                    other => panic!("unexpected invoke_subagent prompt: {other:?}"),
                }
            }
            "probe" => PermissionDecision::Allow,
            other => panic!("unexpected tool in RoutingPermissionHandler: {other}"),
        }
    }
}

struct BarrierPermissionHandler {
    barrier: Barrier,
}

#[async_trait]
impl PermissionHandler for BarrierPermissionHandler {
    async fn check(&self, request: &crate::agent::PermissionRequest<'_>) -> PermissionDecision {
        _ = tokio::time::timeout(Duration::from_secs(4), self.barrier.wait())
            .await
            .expect("both concurrent siblings should reach permission gate");
        match request.tool_name {
            "tool_deny" => PermissionDecision::Deny,
            "tool_allow" => PermissionDecision::Allow,
            other => panic!("unexpected tool in BarrierPermissionHandler: {other}"),
        }
    }
}

fn vision_and_text_only_spawner(
    wire: Arc<ScriptedWire>,
) -> (
    AgentSpawner,
    Arc<ConfigModelResolver>,
    crate::catalog::CatalogModel,
) {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "vision-parent"
        provider_wire = "openai"
        context_window = 128000
        max_output_tokens = 8192
        input_modalities = ["text", "image"]

        [[models]]
        id = "text-only-child"
        provider_wire = "openai"
        context_window = 64000
        max_output_tokens = 4096
        input_modalities = ["text"]
    "#})
    .unwrap();
    let vision_model = catalog.get("vision-parent").unwrap().clone();
    let text_only_model = catalog.get("text-only-child").unwrap().clone();
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire) as Arc<dyn Wire>,
        model: "vision-parent".to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(8_192),
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: Some(vision_model.clone()),
        resolution: ModelResolution::Inherited,
    };
    let config_resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Some("openai".to_owned()),
        default_target,
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        catalog,
    ));
    let resolver: Arc<dyn ModelResolver> = Arc::clone(&config_resolver) as Arc<dyn ModelResolver>;
    let attachments = Arc::new(crate::attachments::AttachmentResolver::new(
        crate::config::AttachmentsConfig::default(),
        vision_model,
    ));
    let mut spawner = AgentSpawner::new(
        wire as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        "vision-parent",
    )
    .with_model_resolver(resolver);
    spawner.attachment_resolver = Some(attachments);
    (spawner, config_resolver, text_only_model)
}

fn forked_image_history() -> Vec<Message> {
    vec![Message::new(
        crate::message::Role::User,
        vec![crate::message::ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: Some("diagram.png".to_owned()),
            source: crate::message::AttachmentSource::Base64 {
                data: "iVBORw0KGgo=".to_owned(),
            },
        }],
    )]
}

pub(super) fn test_model(provider: &str, model: &str) -> ModelConfig {
    test_model_cfg(provider, model, None, None)
}

fn test_model_cfg(
    provider: &str,
    model: &str,
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<ReasoningEffort>,
) -> ModelConfig {
    ModelConfig {
        provider: provider.to_owned(),
        model: model.to_owned(),
        extends: None,
        context_window: None,
        max_output_tokens,
        reasoning_effort,
        pricing: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
    }
}

pub(super) fn test_target(
    wire: &Arc<dyn Wire>,
    model: &str,
    provider: &str,
    resolution: ModelResolution,
) -> ResolvedModelTarget {
    ResolvedModelTarget {
        wire: Arc::clone(wire),
        model: model.to_owned(),
        provider: Some(provider.to_owned()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution,
    }
}

fn model_profile(model: &str) -> AgentProfile {
    AgentProfile {
        model: Some(model.to_owned()),
        ..AgentProfile::default()
    }
}

struct MapResolver {
    parent_wire: Arc<dyn Wire>,
    fast_wire: Arc<dyn Wire>,
}

impl ModelResolver for MapResolver {
    fn resolve(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        match (profile, model) {
            (Some("explorer"), None) => Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.fast_wire),
                model: "fast-wire-model".to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: Some(64_000),
                max_output_tokens: Some(2048),
                reasoning_effort,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                catalog_model: None,
                resolution: ModelResolution::ConfiguredKey {
                    key: "fast".to_owned(),
                    provider_alias: "fast-provider".to_owned(),
                },
            }),
            (_, Some(explicit)) => Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.parent_wire),
                model: explicit.to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                catalog_model: None,
                resolution: ModelResolution::RawFallback {
                    requested: explicit.to_owned(),
                    session_provider_alias: None,
                    matching_configured_keys: Vec::new(),
                },
            }),
            (Some(unknown), None) => Err(SpawnError::UnknownProfile(unknown.to_owned())),
            (None, None) => Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.parent_wire),
                model: TEST_MODEL.to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                catalog_model: None,
                resolution: ModelResolution::Inherited,
            }),
        }
    }
}

fn recording_progress_sink() -> (ToolProgressSink, Arc<Mutex<Vec<String>>>) {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_ref = Arc::clone(&recorded);
    let sink = ToolProgressSink::new(move |detail| {
        recorded_ref
            .lock()
            .expect("lock recorded")
            .push(detail.to_owned());
    });
    (sink, recorded)
}

struct DelayedTool {
    name: &'static str,
    delay: Duration,
}

#[async_trait]
impl Tool for DelayedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: "delayed test tool".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(self.delay).await;
        Ok(ToolOutput::ok("found match"))
    }
}

struct GatedDetachWire {
    started: Arc<Notify>,
    gate: Arc<Notify>,
}

#[async_trait]
impl Wire for GatedDetachWire {
    async fn stream(
        &self,
        _req: crate::client::Request,
    ) -> Result<crate::client::EventStream, ClientError> {
        let started = Arc::clone(&self.started);
        let gate = Arc::clone(&self.gate);
        let s = futures_util::stream::unfold(0u8, move |step| {
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            async move {
                match step {
                    0 => {
                        started.notify_one();
                        Some((Ok(ResponseEvent::TextDelta("working".into())), 1))
                    }
                    1 => {
                        gate.notified().await;
                        Some((Ok(ResponseEvent::Done(StopReason::EndTurn)), 2))
                    }
                    _ => None,
                }
            }
        });
        Ok(Box::pin(s))
    }
}

fn raw_fallback_model(provider: &str, wire_model: &str) -> ModelConfig {
    ModelConfig {
        provider: provider.to_owned(),
        model: wire_model.to_owned(),
        extends: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        pricing: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
    }
}

fn raw_fallback_spawner(
    parent_wire: Arc<ScriptedWire>,
    tools: ToolRegistry,
    providers: BTreeMap<String, ProviderConfig>,
    models: BTreeMap<String, ModelConfig>,
    profiles: BTreeMap<String, AgentProfile>,
) -> AgentSpawner {
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire) as Arc<dyn Wire>,
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ModelResolution::Inherited,
    };
    let resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&parent_wire) as Arc<dyn Wire>,
        Some("primary".to_owned()),
        default_target,
        providers,
        models,
        profiles.clone(),
        ModelCatalog::default(),
    ));
    AgentSpawner::new(parent_wire, Arc::new(tools), TEST_MODEL)
        .with_model_resolver(resolver)
        .with_profiles(Arc::new(profiles))
}

#[tokio::test]
async fn root_and_cross_model_subagent_persist_cost_without_double_counting() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(std::sync::Mutex::new(
        crate::session::SessionStore::open(&db_path).expect("open session store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("s-root", "Root", TEST_MODEL, dir.path().to_str().unwrap())
        .expect("create root session");

    let root_pricing = crate::catalog::ModelPricing {
        input: 1.0,
        output: 2.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    let subagent_pricing = crate::catalog::ModelPricing {
        input: 10.0,
        output: 20.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };

    // Root turn: 1_000 input ($1/M = 1_000) + 500 output ($2/M = 1_000) = 2_000 micros.
    let root_wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "root ok", 1_000, 500,
    )]));
    let mut root_config = crate::agent::AgentConfig::new(TEST_MODEL);
    root_config.pricing = Some(root_pricing);
    let root_agent = crate::agent::Agent::new(
        root_wire,
        Arc::new(ToolRegistry::new()),
        crate::tools::ToolContext::new(dir.path()),
        root_config,
    )
    .with_session(Arc::clone(&store), "s-root");
    _ = root_agent
        .run(
            vec![Message::user("hi")],
            crate::agent::RunOptions::default(),
        )
        .collect::<Vec<_>>()
        .await;
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .get_session("s-root")
            .expect("get root")
            .expect("root exists")
            .cost_micros,
        Some(2_000)
    );

    // Subagent turn on TEST_MODEL_ALT: 1_000 input ($10/M = 10_000) + 500 output ($20/M = 10_000).
    let spawner =
        build_cross_model_cost_spawner(root_pricing, subagent_pricing, Arc::clone(&store));
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let team = TeamHandle::new(spawner).with_event_sender(tx);
    let mut spec = SpawnSpec::new("work", dir.path());
    spec.model = Some(TEST_MODEL_ALT.to_owned());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: Some("s-root".to_owned()),
        title: Some("Worker".to_owned()),
    };
    let name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("worker".to_owned()),
                ..TeamSpawnOptions::default()
            },
            spec,
        )
        .await
        .expect("spawn");
    assert_eq!(name, "worker");

    let (seen_turn_cost, sub_session_id) = collect_worker_turn_costs(&mut events, "worker").await;

    assert_eq!(seen_turn_cost, vec![("worker".to_owned(), 20_000)]);
    let guard = store.lock().expect("lock store");
    assert_eq!(
        guard
            .get_session("s-root")
            .expect("get root")
            .expect("root exists")
            .cost_micros,
        Some(22_000),
        "root session must include root + cross-model subagent spend without double-counting"
    );
    assert_eq!(
        guard
            .get_session(&sub_session_id)
            .expect("get sub")
            .expect("sub exists")
            .cost_micros,
        Some(20_000),
        "subagent's own persisted session must record its own turn cost"
    );
}

async fn collect_worker_turn_costs(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<TeamEvent>,
    worker: &str,
) -> (Vec<(String, i64)>, String) {
    let mut seen_turn_cost = Vec::new();
    let mut sub_session_id = None;
    while let Some(ev) = events.recv().await {
        match ev {
            TeamEvent::Spawned(snap) if snap.name == worker => {
                sub_session_id = snap.session_id;
            }
            TeamEvent::TurnCost { name, cost_micros } => {
                seen_turn_cost.push((name, cost_micros));
            }
            TeamEvent::StateChanged {
                name,
                state: TeammateState::Completed,
                session_id,
                ..
            } if name == worker => {
                if sub_session_id.is_none() {
                    sub_session_id = session_id;
                }
                break;
            }
            TeamEvent::StateChanged {
                name,
                state: TeammateState::Failed(err),
                ..
            } if name == worker => {
                panic!("{worker} failed unexpectedly: {err}");
            }
            _ => {}
        }
    }
    (seen_turn_cost, sub_session_id.expect("subagent session id"))
}

fn build_cross_model_cost_spawner(
    root_pricing: crate::catalog::ModelPricing,
    subagent_pricing: crate::catalog::ModelPricing,
    store: Arc<std::sync::Mutex<crate::session::SessionStore>>,
) -> AgentSpawner {
    let sub_wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "sub ok", 1_000, 500,
    )]));
    let mut providers = BTreeMap::new();
    providers.insert("primary".into(), test_provider_config(ProviderWire::OpenAi));
    let mut alt_model = raw_fallback_model("primary", TEST_MODEL_ALT);
    alt_model.pricing = Some(subagent_pricing);
    let mut models = BTreeMap::new();
    models.insert(TEST_MODEL_ALT.into(), alt_model);

    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&sub_wire) as Arc<dyn Wire>,
        model: TEST_MODEL.to_owned(),
        provider: Some("primary".to_owned()),
        pricing: Some(root_pricing),
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ModelResolution::Inherited,
    };
    let resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&sub_wire) as Arc<dyn Wire>,
        Some("primary".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        ModelCatalog::default(),
    ));
    AgentSpawner::new(sub_wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_model_resolver(resolver)
        .with_session_store(store)
}
