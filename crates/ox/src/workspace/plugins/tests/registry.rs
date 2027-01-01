use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use indoc::indoc;
use ox_core::agent::{ASK_USER_TOOL_NAME, DEFAULT_MAX_STOP_BLOCKS};
use ox_core::catalog::ModelCatalog;
use ox_core::client::Wire;
use ox_core::config::AgentProfile;
use ox_core::hooks::HookRunner;
use ox_core::plugin::PluginManifest;
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
use ox_core::test_support::{ScriptedPlugin, TEST_MODEL};
use ox_core::trust::TrustDecision;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::{
    SessionToolOverlay, SubagentWiring, build_tool_registry, build_tool_registry_with_overlay,
};
use super::EmptyWire;
use crate::workspace::prompt::discover_skills;

#[tokio::test]
async fn build_tools_and_plugins_registers_load_skill_only_when_skills_exist() {
    let wire: Arc<dyn Wire> = Arc::new(EmptyWire);

    for has_skills in [false, true] {
        let dir = TempDir::new().expect("create temp dir");
        let skills = if has_skills {
            let skill_dir = dir.path().join(".ox").join("skills").join("helper");
            std::fs::create_dir_all(&skill_dir).expect("create skill dir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                indoc! {"
                    ---
                    name: helper
                    description: Helper skill
                    ---
                    Help body.
                "},
            )
            .expect("write SKILL.md");
            discover_skills(dir.path(), TrustDecision::Allowed, None, &[])
        } else {
            Arc::new(SkillRegistry::default())
        };

        let hooks = HookRunner::new(Vec::new());
        let resolver = stub_model_resolver(&wire);
        let (tools, _spawner) = build_tool_registry(
            &[],
            &skills,
            None,
            SubagentWiring {
                wire: &wire,
                wire_model: TEST_MODEL,
                max_turns: None,
                max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
                max_parallel_tool_calls: None,
                max_parallel_tool_calls_handle: None,
                trusted: None,
                hooks: &hooks,
                model_resolver: resolver,
                profiles: Arc::new(BTreeMap::new()),
                permission_handler: None,
                session_mode: None,
                mailbox: None,
                session_store: None,
                team: None,
            },
        );

        assert!(
            tools.get("invoke_subagent").is_none(),
            "has_skills={has_skills}"
        );
        assert_eq!(
            tools.get("load_skill").is_some(),
            has_skills,
            "has_skills={has_skills}"
        );
    }
}

#[test]
fn build_tool_registry_registers_invoke_subagent_only_when_profiles_exist() {
    let wire: Arc<dyn Wire> = Arc::new(EmptyWire);
    let skills = Arc::new(SkillRegistry::default());
    let hooks = HookRunner::new(Vec::new());

    for has_profiles in [false, true] {
        let profiles = if has_profiles {
            BTreeMap::from([("worker".to_owned(), AgentProfile::default())])
        } else {
            BTreeMap::new()
        };

        let (tools, _spawner) = build_tool_registry(
            &[],
            &skills,
            None,
            SubagentWiring {
                wire: &wire,
                wire_model: TEST_MODEL,
                max_turns: None,
                max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
                max_parallel_tool_calls: None,
                max_parallel_tool_calls_handle: None,
                trusted: None,
                hooks: &hooks,
                model_resolver: stub_model_resolver(&wire),
                profiles: Arc::new(profiles),
                permission_handler: None,
                session_mode: None,
                mailbox: None,
                session_store: None,
                team: None,
            },
        );

        assert_eq!(
            tools.get("invoke_subagent").is_some(),
            has_profiles,
            "has_profiles={has_profiles}"
        );
    }
}

#[test]
fn build_tool_registry_enforces_active_profile_tools_and_read_only() {
    let dir = TempDir::new().expect("create temp dir");
    let skill_dir = dir.path().join(".ox").join("skills").join("helper");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        indoc! {"
            ---
            name: helper
            description: Helper skill
            ---
            Help body.
        "},
    )
    .expect("write SKILL.md");
    let skills = discover_skills(dir.path(), TrustDecision::Allowed, None, &[]);
    let wire: Arc<dyn Wire> = Arc::new(EmptyWire);
    let hooks = HookRunner::new(Vec::new());

    let build_for_profile = |profile: &AgentProfile, mailbox| {
        build_tool_registry(
            &[],
            &skills,
            Some(profile),
            SubagentWiring {
                wire: &wire,
                wire_model: TEST_MODEL,
                max_turns: None,
                max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
                max_parallel_tool_calls: None,
                max_parallel_tool_calls_handle: None,
                trusted: None,
                hooks: &hooks,
                model_resolver: stub_model_resolver(&wire),
                profiles: Arc::new(BTreeMap::from([(
                    "worker".to_owned(),
                    AgentProfile::default(),
                )])),
                permission_handler: None,
                session_mode: None,
                mailbox,
                session_store: None,
                team: None,
            },
        )
    };

    let no_invoke_profile = AgentProfile {
        tools: Some(vec!["load_skill".to_owned()]),
        read_only: true,
        ..AgentProfile::default()
    };
    let (tools, _spawner) = build_for_profile(&no_invoke_profile, None);
    assert!(tools.get("load_skill").is_some());
    assert!(tools.get("invoke_subagent").is_none());

    let read_only_profile = AgentProfile {
        tools: None,
        read_only: true,
        ..AgentProfile::default()
    };
    let (tools, _spawner) = build_for_profile(
        &read_only_profile,
        Some(Arc::new(ox_core::mailbox::AgentMailbox::new())),
    );
    assert!(tools.get("load_skill").is_some());
    assert!(tools.get("list_peers").is_some());
    assert!(tools.get("invoke_subagent").is_none());
    assert!(tools.get("send_message").is_none());

    let with_invoke_profile = AgentProfile {
        tools: Some(vec!["invoke_subagent".to_owned()]),
        ..AgentProfile::default()
    };
    let (tools, _spawner) = build_for_profile(&with_invoke_profile, None);
    assert!(tools.get("load_skill").is_none());
    assert!(tools.get("invoke_subagent").is_some());
}

#[tokio::test]
async fn build_tool_registry_with_overlay_layers_overrides_mcp_and_ask_user_before_profile_filter()
{
    let wire: Arc<dyn Wire> = Arc::new(EmptyWire);
    let skills = Arc::new(SkillRegistry::default());
    let hooks = HookRunner::default();

    let workspace_manifest = PluginManifest {
        tools: vec![
            stub_tool_def("read", "workspace-read"),
            stub_tool_def("srv__tool", "workspace-srv-tool"),
            stub_tool_def("other__tool", "workspace-other-tool"),
        ],
        ..PluginManifest::new("workspace-mcp", "0.1.0")
    };
    let workspace_plugin = Arc::new(
        ScriptedPlugin::new(workspace_manifest)
            .connect()
            .await
            .expect("connect ws"),
    );

    let session_manifest = PluginManifest {
        tools: vec![stub_tool_def("srv__tool", "session-srv-tool")],
        ..PluginManifest::new("acp-session-mcp", "0.1.0")
    };
    let session_plugin = Arc::new(
        ScriptedPlugin::new(session_manifest)
            .connect()
            .await
            .expect("connect session mcp"),
    );

    let overlay = SessionToolOverlay {
        overridden_mcp_servers: vec!["srv".to_owned()],
        session_mcp_client: Some(Arc::clone(&session_plugin)),
        tool_overrides: vec![
            Arc::new(NamedStubTool {
                name: "read",
                read_only: true,
            }),
            Arc::new(NamedStubTool {
                name: "write",
                read_only: false,
            }),
        ],
        elicitation_handler: Some(Arc::new(StubFormHandler)),
        capability_router: None,
        read_only: false,
    };

    let profile = AgentProfile {
        read_only: true,
        tools: Some(vec![
            "read".to_owned(),
            "srv__tool".to_owned(),
            "other__tool".to_owned(),
            ASK_USER_TOOL_NAME.to_owned(),
        ]),
        ..AgentProfile::default()
    };

    let resolver = stub_model_resolver(&wire);

    let (tools, _spawner) = build_tool_registry_with_overlay(
        &[Arc::clone(&workspace_plugin)],
        &skills,
        Some(&profile),
        Some(&overlay),
        SubagentWiring {
            wire: &wire,
            wire_model: TEST_MODEL,
            max_turns: None,
            max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
            max_parallel_tool_calls: None,
            max_parallel_tool_calls_handle: None,
            trusted: Some(true),
            hooks: &hooks,
            model_resolver: resolver,
            profiles: Arc::new(BTreeMap::new()),
            permission_handler: None,
            session_mode: None,
            mailbox: None,
            session_store: None,
            team: None,
        },
    );

    let read_tool = tools.get("read").expect("read present");
    assert_eq!(read_tool.spec().description, "test");
    let srv_tool = tools.get("srv__tool").expect("srv__tool replaced");
    assert_eq!(srv_tool.spec().description, "session-srv-tool");
    let other_tool = tools.get("other__tool").expect("other__tool preserved");
    assert_eq!(other_tool.spec().description, "workspace-other-tool");
    assert!(tools.get(ASK_USER_TOOL_NAME).is_some());
    assert!(tools.get("write").is_none());

    _ = session_plugin.shutdown().await;
    _ = workspace_plugin.shutdown().await;
}

struct NamedStubTool {
    name: &'static str,
    read_only: bool,
}

#[async_trait]
impl ox_core::tools::Tool for NamedStubTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: self.name.to_owned(),
            description: "test".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: self.read_only,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ox_core::tools::ToolContext,
        _args: Value,
    ) -> Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        Ok(ox_core::tools::ToolOutput::ok(self.name))
    }
}

struct StubFormHandler;

#[async_trait]
impl ox_core::agent::ElicitationHandler for StubFormHandler {
    fn supports_form(&self) -> bool {
        true
    }

    async fn elicit(
        &self,
        _request: ox_core::agent::ElicitationRequest,
        _cancel: ox_core::agent::CancellationToken,
    ) -> Result<ox_core::agent::ElicitationOutcome, ox_core::agent::ElicitationError> {
        Ok(ox_core::agent::ElicitationOutcome::Decline)
    }
}

fn stub_tool_def(name: &str, description: &str) -> ox_protocol::plugin::ToolDefinition {
    ox_protocol::plugin::ToolDefinition {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema: json!({ "type": "object" }),
        deferred: false,
        read_only: true,
        parallel_safe: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: None,
    }
}

fn stub_model_resolver(wire: &Arc<dyn Wire>) -> Arc<ConfigModelResolver> {
    Arc::new(ConfigModelResolver::new(
        Arc::clone(wire),
        None,
        ResolvedModelTarget {
            wire: Arc::clone(wire),
            model: TEST_MODEL.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        },
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        ModelCatalog::default(),
    ))
}
