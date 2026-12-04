//! Plugin lifecycle, tool registry construction, and attachment resolver wiring.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use tokio::sync::mpsc;

use ox_core::agent::Agent;
use ox_core::attachments::AttachmentResolver;
use ox_core::catalog::CatalogModel;
use ox_core::client::Wire;
use ox_core::config::AttachmentsConfig;
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::plugin::{
    HostCallback, PluginClient, PluginConfig, PluginHint, PluginManager, PromptSectionsParams,
    register_plugin_tools,
};
use ox_core::prompt::PromptSection;
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool};
use ox_core::tools::ToolRegistry;

use super::callback::{ScopedHostCallback, WorkspaceHostCallback};

#[derive(Clone, Copy)]
pub(crate) struct ToolRegistryParams<'a> {
    pub(crate) plugins: &'a [Arc<PluginClient>],
    pub(crate) skills: &'a Arc<SkillRegistry>,
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) max_turns: usize,
    pub(crate) hooks: &'a HookRunner,
}

pub(crate) struct ToolsAndPluginsParams<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) plugins: &'a [PluginConfig],
    pub(crate) skills: &'a Arc<SkillRegistry>,
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) max_turns: usize,
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) state_db_path: Option<&'a Path>,
    pub(crate) hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
}

pub(crate) async fn spawn_plugins(
    plugins: &[PluginConfig],
    callback: Arc<WorkspaceHostCallback>,
    state_db_path: Option<&Path>,
) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());

    for plugin_cfg in plugins {
        let scoped: Arc<dyn HostCallback> = Arc::new(ScopedHostCallback {
            plugin_name: plugin_cfg.name.clone(),
            inner: Arc::clone(&callback),
        });
        match PluginClient::spawn_with_state_db(plugin_cfg, scoped, state_db_path).await {
            Ok(client) => clients.push(Arc::new(client)),

            Err(err) => {
                shutdown_plugins(&clients).await;
                return Err(err)
                    .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name));
            }
        }
    }

    Ok(clients)
}

pub(crate) async fn shutdown_plugins(clients: &[Arc<PluginClient>]) {
    for client in clients {
        _ = client.shutdown().await;
    }
}

pub(crate) async fn spawn_plugins_and_hooks(
    workdir: &Path,
    plugins: &[PluginConfig],
    hooks: Vec<HookConfig>,
    state_db_path: Option<&Path>,
) -> Result<(
    Arc<WorkspaceHostCallback>,
    HookRunner,
    Vec<Arc<PluginClient>>,
)> {
    let callback = Arc::new(WorkspaceHostCallback::new(workdir.to_path_buf()));
    let clients = spawn_plugins(plugins, Arc::clone(&callback), state_db_path).await?;
    let hook_runner = HookRunner::new(hooks).with_plugins(clients.clone());
    callback.set_hooks(hook_runner.clone());
    Ok((callback, hook_runner, clients))
}

pub(crate) fn build_tool_registry(params: ToolRegistryParams<'_>) -> Arc<ToolRegistry> {
    let mut base_registry = ToolRegistry::with_defaults();
    for client in params.plugins {
        register_plugin_tools(&mut base_registry, client);
    }

    if !params.skills.is_empty() {
        base_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(params.skills))));
    }

    let base_tools = Arc::new(base_registry);
    let spawner = AgentSpawner::new(
        Arc::clone(params.wire),
        Arc::clone(&base_tools),
        params.wire_model,
    )
    .with_max_turns(params.max_turns)
    .with_hooks(params.hooks.clone());

    let mut root_registry = ToolRegistry::new();
    for spec in base_tools.specs() {
        if let Some(tool) = base_tools.get(&spec.name) {
            root_registry.register(tool);
        }
    }
    root_registry.register(Arc::new(InvokeSubagentTool::new(spawner)));

    Arc::new(root_registry)
}

pub(crate) async fn build_tools_and_plugins(
    params: ToolsAndPluginsParams<'_>,
) -> Result<(Arc<ToolRegistry>, HookRunner, Vec<Arc<PluginClient>>)> {
    let (callback, hook_runner, clients) = spawn_plugins_and_hooks(
        params.workdir,
        params.plugins,
        params.hooks,
        params.state_db_path,
    )
    .await?;
    if let Some(tx) = params.hint_tx {
        callback.set_hint_sender(tx);
    }
    let tools = build_tool_registry(ToolRegistryParams {
        plugins: &clients,
        skills: params.skills,
        wire: params.wire,
        wire_model: params.wire_model,
        max_turns: params.max_turns,
        hooks: &hook_runner,
    });
    callback.set_tools(Arc::clone(&tools));
    Ok((tools, hook_runner, clients))
}

pub(crate) fn build_attachment_resolver(
    attachments_cfg: AttachmentsConfig,
    catalog_model: Option<CatalogModel>,
    plugins: &[Arc<PluginClient>],
) -> Option<Arc<AttachmentResolver>> {
    let model = catalog_model?;
    let mut resolver = AttachmentResolver::new(attachments_cfg, model);
    if !plugins.is_empty() {
        resolver = resolver.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())));
    }
    Some(Arc::new(resolver))
}

pub(crate) fn attach_optional_plugins(agent: Agent, plugins: &[Arc<PluginClient>]) -> Agent {
    if plugins.is_empty() {
        agent
    } else {
        agent.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())))
    }
}

pub(crate) async fn collect_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
) -> Vec<PromptSection> {
    let params = PromptSectionsParams {
        cwd: Some(workdir.to_path_buf()),
    };
    let mut sections = Vec::new();
    for client in plugins {
        match client.prompt_sections(&params).await {
            Ok(plugin_sections) => sections.extend(plugin_sections),

            Err(err) => {
                tracing::warn!(
                    plugin = %client.manifest().name,
                    error = %err,
                    "failed to query plugin prompt sections, falling back to manifest"
                );
                sections.extend(client.manifest().prompt_sections.iter().cloned());
            }
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures_util::stream;
    use indoc::indoc;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use ox_core::agent::DEFAULT_MAX_TURNS;
    use ox_core::client::{ClientError, EventStream, Request, Wire};
    use ox_core::memory::MemoryConfig;
    use ox_core::plugin::{HostCallback, PluginConfig, PluginManifest};
    use ox_core::prompt::PromptSection;
    use ox_core::test_support::{ScriptedPlugin, ScriptedReply};
    use ox_core::trust::TrustDecision;

    use super::{
        ToolsAndPluginsParams, build_tools_and_plugins, collect_plugin_prompt_sections,
        shutdown_plugins, spawn_plugins,
    };
    use crate::workspace::callback::WorkspaceHostCallback;
    use crate::workspace::prompt::{SystemPromptInputs, build_system_prompt, discover_skills};

    struct EmptyWire;

    #[async_trait]
    impl Wire for EmptyWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            Ok(Box::pin(stream::empty()))
        }
    }

    #[tokio::test]
    async fn build_tools_and_plugins_registers_subagent_and_load_skill_tools() {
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

        let skills = discover_skills(dir.path(), TrustDecision::Allowed);
        let wire: Arc<dyn Wire> = Arc::new(EmptyWire);
        let (tools, _hooks, plugins) = build_tools_and_plugins(ToolsAndPluginsParams {
            workdir: dir.path(),
            plugins: &[],
            skills: &skills,
            wire: &wire,
            wire_model: "gemini-4-hydrogen",
            max_turns: DEFAULT_MAX_TURNS,
            hooks: Vec::new(),
            state_db_path: None,
            hint_tx: None,
        })
        .await
        .expect("build tools");

        assert!(plugins.is_empty());
        assert!(tools.get("invoke_subagent").is_some());
        assert!(tools.get("load_skill").is_some());
    }

    #[tokio::test]
    async fn build_tools_and_plugins_omits_load_skill_when_registry_is_empty() {
        let dir = TempDir::new().expect("create temp dir");
        let empty_skills = Arc::new(ox_core::skills::SkillRegistry::default());
        let wire: Arc<dyn Wire> = Arc::new(EmptyWire);

        let (tools, _hooks, plugins) = build_tools_and_plugins(ToolsAndPluginsParams {
            workdir: dir.path(),
            plugins: &[],
            skills: &empty_skills,
            wire: &wire,
            wire_model: "gemini-4-hydrogen",
            max_turns: DEFAULT_MAX_TURNS,
            hooks: Vec::new(),
            state_db_path: None,
            hint_tx: None,
        })
        .await
        .expect("build tools");

        assert!(plugins.is_empty());
        assert!(tools.get("invoke_subagent").is_some());
        assert!(tools.get("load_skill").is_none());
    }

    #[tokio::test]
    async fn collect_plugin_prompt_sections_returns_dynamic_fallback_and_respects_overrides() {
        let dir = TempDir::new().expect("create temp dir");
        let callback: Arc<dyn HostCallback> =
            Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));

        let dyn_client = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "dyn".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
            })
            .with_callback(Arc::clone(&callback))
            .on_request("prompt/sections", |_| {
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "dyn_sec", "content": "Dynamic plugin section" }],
                }))
            })
            .connect()
            .await
            .expect("connect dyn plugin"),
        );

        let static_client = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "static".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: vec![PromptSection::new(
                    "static_sec",
                    "Manifest fallback section",
                )],
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
            })
            .with_callback(callback)
            .connect()
            .await
            .expect("connect static plugin"),
        );

        let clients = vec![dyn_client, static_client];
        let sections = collect_plugin_prompt_sections(&clients, dir.path()).await;
        shutdown_plugins(&clients).await;

        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].name, "dyn_sec");
        assert_eq!(sections[0].content, "Dynamic plugin section");
        assert_eq!(sections[1].name, "static_sec");
        assert_eq!(sections[1].content, "Manifest fallback section");

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("dyn_sec.md"), "Workspace override")
            .expect("write override");

        let skills = discover_skills(dir.path(), TrustDecision::Untrusted);
        let untrusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: None,
            workdir: dir.path().to_path_buf(),
            model: None,
            memory_cfg: MemoryConfig::default(),
            skills: Arc::clone(&skills),
            plugin_sections: sections.clone(),
            trust: TrustDecision::Untrusted,
        })
        .expect("build untrusted prompt")
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Dynamic plugin section"));
        assert!(untrusted_prompt.contains("Manifest fallback section"));
        assert!(!untrusted_prompt.contains("Workspace override"));

        let trusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: None,
            workdir: dir.path().to_path_buf(),
            model: None,
            memory_cfg: MemoryConfig::default(),
            skills,
            plugin_sections: sections,
            trust: TrustDecision::Allowed,
        })
        .expect("build trusted prompt")
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains("Workspace override"));
        assert!(!trusted_prompt.contains("Dynamic plugin section"));
        assert!(trusted_prompt.contains("Manifest fallback section"));
    }

    #[tokio::test]
    async fn spawn_plugins_reports_plugin_name_context_on_failure() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let bad = vec![PluginConfig {
            name: "broken-plugin".into(),
            command: Vec::new(),
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        }];
        let err = spawn_plugins(&bad, callback, None)
            .await
            .expect_err("empty command should fail");
        assert!(
            err.to_string()
                .contains("failed to start plugin `broken-plugin`")
        );
    }
}
