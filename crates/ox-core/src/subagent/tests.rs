use std::collections::BTreeMap;
use std::path::Path;

use indoc::indoc;
use tempfile::tempdir;

use super::*;
use crate::catalog::ModelCatalog;
use crate::client::{ClientError, StopReason};
use crate::config::{ModelConfig, ProviderConfig, ProviderWire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent};
use crate::test_support::{
    ScriptedWire, StubTool, TEST_MODEL, TEST_MODEL_ALT, error_turn, text_turn_with_usage,
    tool_call_turn,
};

#[tokio::test]
async fn spawn_fresh_oneshot_collects_text_and_usage() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "done!", 12, 8,
    )]));
    let tools = Arc::new(stub_registry(&["read", "write"]));
    let spawner = AgentSpawner::new(wire.clone(), tools, TEST_MODEL);

    let spec = SpawnSpec::new("summarize repo", dir.path());
    let result = spawner.spawn(spec).await.unwrap();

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
        .with_max_turns(4)
        .with_hooks(HookRunner::default());

    let mut spec = SpawnSpec::new("next step", dir.path());
    spec.context = SpawnContext::Fork(vec![Message::user("prior turn")]);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.model = Some(TEST_MODEL_ALT.to_owned());
    spec.system_prompt = Some("be concise".to_owned());
    spec.allowed_tools = Some(vec!["read".to_owned()]);
    spec.max_turns = Some(2);

    let result = spawner.spawn(spec).await.unwrap();

    assert_eq!(result.text, "continued");
    assert_eq!(result.messages.len(), 3);

    let requests = wire.recorded_requests();
    assert_eq!(requests[0].model, TEST_MODEL_ALT);
    assert_eq!(requests[0].system.as_deref(), Some("be concise"));
    let tool_names: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["read"]);
}

#[tokio::test]
async fn nested_subagent_cannot_widen_allowed_tools() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_grandchild",
            INVOKE_SUBAGENT_TOOL_NAME,
            json!({
                "prompt": "grandchild task",
                "allowed_tools": ["bash", "read"]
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

    let root_spawner =
        AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL).with_max_depth(3);

    let mut spec = SpawnSpec::new("child task", dir.path());
    spec.allowed_tools = Some(vec![
        INVOKE_SUBAGENT_TOOL_NAME.to_owned(),
        "read".to_owned(),
    ]);

    let result = root_spawner.spawn(spec).await.unwrap();
    assert_eq!(result.text, "child done");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let grandchild_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(grandchild_tools, vec!["read"]);
}

#[tokio::test]
async fn subagent_fires_subagent_stop_hook_on_completion() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("subagent_stopped.txt");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "done", 2, 1,
    )]));
    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::SubagentStop,
        matchers: Vec::new(),
        command: vec![
            "sh".into(),
            "-c".into(),
            format!("cat > '{}'", marker.display()),
        ],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);

    let spawner =
        AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL).with_hooks(hooks);

    let result = spawner
        .spawn(SpawnSpec::new("say hi", dir.path()))
        .await
        .unwrap();
    assert_eq!(result.text, "done");

    let recorded = std::fs::read_to_string(&marker).expect("SubagentStop hook should run");
    assert!(recorded.contains(r#""SubagentStop""#));
    assert!(recorded.contains(r#""last_assistant_message":"done""#));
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
        .spawn(SpawnSpec::new("recurse", dir.path()))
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
        .spawn(SpawnSpec::new("fail", dir.path()))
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

    let model_precedence = resolver
        .resolve(Some("missing-profile"), Some("fast"), None)
        .expect("model takes precedence over profile and falls back to profiles map");
    assert_eq!(model_precedence.model, "alt-fast");

    let raw_model = resolver
        .resolve(Some("fast"), Some("ad-hoc-model"), None)
        .expect("raw wire model");
    assert!(Arc::ptr_eq(&raw_model.wire, &parent_wire));
    assert_eq!(raw_model.model, "ad-hoc-model");

    assert_eq!(
        resolver.resolve(Some("nope"), None, None).err(),
        Some(SpawnError::UnknownProfile("nope".to_owned()))
    );
    assert_eq!(
        resolver
            .resolve(None, Some("missing-provider-model"), None)
            .err(),
        Some(SpawnError::UnknownProvider {
            model: "missing-provider-model".to_owned(),
            provider: "ghost".to_owned(),
        })
    );
    assert!(matches!(
        resolver.resolve(None, Some("broken-wire-model"), None),
        Err(SpawnError::WireError(_))
    ));
}

#[test]
fn subagent_role_parsing_validates_fields() {
    let valid_yaml = indoc! {"
        ---
        name: explorer
        description: Fast codebase explorer
        profile: fast
        reasoning_effort: low
        tools:
          - read
          - grep
        max_turns: 8
        read_only: true
        extra_ignored: 42
        ---

        Inspect files carefully.
    "};
    let parsed = parse_role_content(Path::new("explorer.md"), valid_yaml).expect("parse role");
    assert_eq!(parsed.name, "explorer");
    assert_eq!(parsed.description, "Fast codebase explorer");
    assert_eq!(parsed.profile.as_deref(), Some("fast"));
    assert_eq!(parsed.model, None);
    assert_eq!(parsed.reasoning_effort, Some(ReasoningEffort::Low));
    assert_eq!(
        parsed.tools,
        Some(vec!["read".to_owned(), "grep".to_owned()])
    );
    assert_eq!(parsed.max_turns, Some(8));
    assert!(parsed.read_only);
    assert_eq!(
        parsed.system_prompt.as_deref(),
        Some("Inspect files carefully.")
    );

    let csv_role = parse_role_content(
        Path::new("coder.md"),
        indoc! {"
            ---
            name: coder
            description: Code writer
            model: smart-model
            tools: read, edit, bash
            ---
        "},
    )
    .expect("parse csv role");
    assert_eq!(csv_role.model.as_deref(), Some("smart-model"));
    assert_eq!(
        csv_role.tools,
        Some(vec![
            "read".to_owned(),
            "edit".to_owned(),
            "bash".to_owned()
        ])
    );
    assert!(!csv_role.read_only);
    assert_eq!(csv_role.system_prompt, None);
}

#[test]
fn subagent_role_parsing_rejects_invalid_frontmatter() {
    let invalid_cases = [
        ("missing frontmatter", "just body"),
        (
            "missing name",
            indoc! {"
                ---
                description: hi
                ---
            "},
        ),
        (
            "missing description",
            indoc! {"
                ---
                name: a
                ---
            "},
        ),
        (
            "conflicting model and profile",
            indoc! {"
                ---
                name: a
                description: b
                model: m
                profile: p
                ---
            "},
        ),
        (
            "invalid reasoning_effort",
            indoc! {"
                ---
                name: a
                description: b
                reasoning_effort: turbo
                ---
            "},
        ),
        (
            "zero max_turns",
            indoc! {"
                ---
                name: a
                description: b
                max_turns: 0
                ---
            "},
        ),
        (
            "invalid read_only",
            indoc! {"
                ---
                name: a
                description: b
                read_only: maybe
                ---
            "},
        ),
    ];
    for (label, doc) in invalid_cases {
        assert!(
            parse_role_content(Path::new("bad.md"), doc).is_err(),
            "case `{label}`"
        );
    }
}

#[test]
fn subagent_role_discovery_enforces_precedence_symlinks_and_skips_bad_files() {
    let dir = tempdir().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();

    std::fs::write(
        root_a.join("shared.md"),
        indoc! {"
            ---
            name: shared
            description: from a
            ---
            Body A
        "},
    )
    .unwrap();
    std::fs::write(
        root_a.join(".hidden.md"),
        indoc! {"
            ---
            name: hidden
            description: ignored
            ---
        "},
    )
    .unwrap();
    std::fs::write(root_a.join("malformed.md"), "no frontmatter").unwrap();
    std::fs::write(root_a.join("notes.txt"), "not markdown").unwrap();

    std::fs::write(
        root_b.join("shared.md"),
        indoc! {"
            ---
            name: shared
            description: from b
            ---
            Body B
        "},
    )
    .unwrap();
    let symlink_target = dir.path().join("linked-target.md");
    std::fs::write(
        &symlink_target,
        indoc! {"
            ---
            name: linked
            description: via symlink
            ---
        "},
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&symlink_target, root_b.join("linked.md")).unwrap();

    let registry = SubagentRoleRegistry::discover(&[dir.path().join("missing"), root_a, root_b]);
    assert_eq!(registry.get("shared").unwrap().description, "from a");
    assert!(registry.get("hidden").is_none());
    #[cfg(unix)]
    assert_eq!(registry.get("linked").unwrap().description, "via symlink");
}

#[tokio::test]
async fn invoke_subagent_tool_applies_roles_read_only_and_tool_intersection() {
    let dir = tempdir().unwrap();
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
    let tool = explorer_invoke_tool(Arc::clone(&parent_wire), Arc::clone(&fast_wire));

    let spec = tool.spec();
    assert!(spec.description.contains("Available roles:"));
    assert!(spec.description.contains("- explorer: Read-only searcher"));

    let ctx = ToolContext::new(dir.path());

    let unknown = tool
        .execute(&ctx, json!({ "prompt": "hi", "role": "missing" }))
        .await
        .unwrap();
    assert!(unknown.is_error);
    assert!(unknown.content.contains("unknown subagent role `missing`"));
    assert!(unknown.content.contains("explorer"));

    let blank_role = tool
        .execute(&ctx, json!({ "prompt": "hi", "role": "   " }))
        .await
        .unwrap_err();
    assert!(matches!(blank_role, ToolError::InvalidArgs(_)));

    let explorer_out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "find main",
                "role": "explorer",
                "allowed_tools": ["read", "write", "bash"]
            }),
        )
        .await
        .unwrap();
    assert!(!explorer_out.is_error);
    assert_eq!(explorer_out.content, "explorer reply");

    let fast_requests = fast_wire.recorded_requests();
    assert_eq!(fast_requests.len(), 1);
    assert_eq!(fast_requests[0].model, "fast-wire-model");
    assert_eq!(fast_requests[0].max_output_tokens, Some(2048));
    assert_eq!(
        fast_requests[0].reasoning_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(fast_requests[0].system.as_deref(), Some("Explore only."));
    let fast_tool_names: Vec<&str> = fast_requests[0]
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(fast_tool_names, vec!["read"]);

    let override_out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "override model",
                "role": "explorer",
                "model": TEST_MODEL_ALT,
                "reasoning_effort": "high",
                "system_prompt": "Custom prompt"
            }),
        )
        .await
        .unwrap();
    assert!(!override_out.is_error);
    assert_eq!(override_out.content, "override reply");

    let parent_requests = parent_wire.recorded_requests();
    assert_eq!(parent_requests.len(), 1);
    assert_eq!(parent_requests[0].model, TEST_MODEL_ALT);
    assert_eq!(
        parent_requests[0].reasoning_effort,
        Some(ReasoningEffort::High)
    );
    assert_eq!(parent_requests[0].system.as_deref(), Some("Custom prompt"));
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
        depth_spawner.spawn(spec).await.unwrap_err(),
        SpawnError::MaxDepthExceeded {
            depth: 1,
            max_depth: 1,
        }
    );

    let no_resolver = AgentSpawner::new(wire, tools, TEST_MODEL);
    let mut spec = SpawnSpec::new("go", dir.path());
    spec.profile = Some("fast".to_owned());
    assert_eq!(
        no_resolver.spawn(spec).await.unwrap_err(),
        SpawnError::UnknownProfile("fast".to_owned())
    );
}

#[tokio::test]
async fn nested_grandchild_from_read_only_subagent_cannot_regain_mutating_tools() {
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

    let root_spawner =
        AgentSpawner::new(wire.clone(), Arc::new(base_tools), TEST_MODEL).with_max_depth(3);

    let mut spec = SpawnSpec::new("read-only child", dir.path());
    spec.read_only = true;

    let result = root_spawner.spawn(spec).await.unwrap();
    assert_eq!(result.text, "child done");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let child_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(child_tools, vec![INVOKE_SUBAGENT_TOOL_NAME, "read"]);
    let grandchild_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(grandchild_tools, vec!["read"]);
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
            (Some("fast"), None) => Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.fast_wire),
                model: "fast-wire-model".to_owned(),
                max_output_tokens: Some(2048),
                reasoning_effort,
                context_window: Some(64_000),
            }),
            (_, Some(explicit)) => Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.parent_wire),
                model: explicit.to_owned(),
                max_output_tokens: None,
                reasoning_effort,
                context_window: None,
            }),
            (Some(unknown), None) => Err(SpawnError::UnknownProfile(unknown.to_owned())),
            (None, None) => Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.parent_wire),
                model: TEST_MODEL.to_owned(),
                max_output_tokens: None,
                reasoning_effort,
                context_window: None,
            }),
        }
    }
}

fn explorer_invoke_tool(
    parent_wire: Arc<ScriptedWire>,
    fast_wire: Arc<ScriptedWire>,
) -> InvokeSubagentTool {
    let mut roles = SubagentRoleRegistry::new();
    roles.register(SubagentRole {
        name: "explorer".to_owned(),
        description: "Read-only searcher".to_owned(),
        profile: Some("fast".to_owned()),
        model: None,
        reasoning_effort: Some(ReasoningEffort::Low),
        tools: Some(vec![
            "read".to_owned(),
            "grep".to_owned(),
            "bash".to_owned(),
        ]),
        max_turns: Some(5),
        read_only: true,
        system_prompt: Some("Explore only.".to_owned()),
    });

    let tools = Arc::new(stub_registry(&["read", "grep", "write", "edit", "bash"]));
    let resolver: Arc<dyn ModelResolver> = Arc::new(MapResolver {
        parent_wire: parent_wire.clone(),
        fast_wire,
    });
    let spawner = AgentSpawner::new(parent_wire, tools, TEST_MODEL)
        .with_model_resolver(resolver)
        .with_roles(Arc::new(roles));
    InvokeSubagentTool::new(spawner)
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

    let providers = BTreeMap::from([
        (
            "openai".to_owned(),
            empty_provider_config(ProviderWire::OpenAi),
        ),
        (
            "anthropic".to_owned(),
            empty_provider_config(ProviderWire::Anthropic),
        ),
        (
            "broken".to_owned(),
            ProviderConfig {
                extra_ca_certs: vec![PathBuf::from("/nonexistent/ca.pem")],
                ..empty_provider_config(ProviderWire::Google)
            },
        ),
    ]);
    let models = BTreeMap::from([
        (
            "same-provider".to_owned(),
            ModelConfig {
                provider: "openai".to_owned(),
                model: "parent-model".to_owned(),
                max_output_tokens: Some(1024),
                reasoning_effort: Some(ReasoningEffort::High),
            },
        ),
        (
            "cross-provider".to_owned(),
            ModelConfig {
                provider: "anthropic".to_owned(),
                model: "alt-fast".to_owned(),
                max_output_tokens: None,
                reasoning_effort: Some(ReasoningEffort::Medium),
            },
        ),
        (
            "missing-provider-model".to_owned(),
            ModelConfig {
                provider: "ghost".to_owned(),
                model: "ghost-1".to_owned(),
                max_output_tokens: None,
                reasoning_effort: None,
            },
        ),
        (
            "broken-wire-model".to_owned(),
            ModelConfig {
                provider: "broken".to_owned(),
                model: "broken-1".to_owned(),
                max_output_tokens: None,
                reasoning_effort: None,
            },
        ),
    ]);
    let profiles = BTreeMap::from([
        ("fast".to_owned(), "cross-provider".to_owned()),
        ("local".to_owned(), "same-provider".to_owned()),
        ("raw-prof".to_owned(), "raw-wire-id".to_owned()),
    ]);
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: "parent-model".to_owned(),
        max_output_tokens: Some(8192),
        reasoning_effort: Some(ReasoningEffort::Low),
        context_window: Some(128_000),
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

fn empty_provider_config(wire: ProviderWire) -> ProviderConfig {
    ProviderConfig {
        wire,
        base_url: None,
        api_key: Some("test-key".to_owned()),
        api_key_file: None,
        auth_command: None,
        extra_headers: BTreeMap::new(),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: None,
        max_retries: None,
        retry_base_delay_ms: None,
    }
}

fn stub_registry(names: &[&'static str]) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for name in names {
        registry.register(Arc::new(StubTool::new(*name)));
    }
    registry
}
