//! Workspace trust gating, skill discovery, system prompt assembly, and plugin / tool wiring.

mod callback;
mod plugins;
mod prompt;

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use ox_core::agent::{Agent, AgentConfig};
use ox_core::attachments::AttachmentResolver;
use ox_core::catalog::CatalogModel;
use ox_core::client::Wire;
use ox_core::config::AttachmentsConfig;
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::memory::MemoryConfig;
use ox_core::plugin::{PluginClient, PluginConfig, PluginHint};
use ox_core::prompt::PromptSection;
use ox_core::skills::SkillRegistry;
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_core::trust::{TrustDecision, TrustStore};
use tokio::sync::mpsc;

pub(crate) use self::callback::WorkspaceHostCallback;
pub(crate) use self::plugins::{
    ToolRegistryParams, ToolsAndPluginsParams, build_attachment_resolver, build_tool_registry,
    build_tools_and_plugins, collect_plugin_prompt_sections, shutdown_plugins,
    spawn_plugins_and_hooks,
};
use self::plugins::{attach_optional_plugins, resolve_effective_plugins};
pub(crate) use self::prompt::{
    SystemPromptInputs, build_system_prompt, discover_skills, make_system_refresher,
};
use crate::WorkspaceArgs;
use crate::runtime::{
    ResolvedRuntime, build_wire, resolve_default_config_path, resolve_provider, resolve_workdir,
};

#[derive(Default)]
pub(crate) enum DefaultConfigResolution {
    #[default]
    Standard,
    WithDefault(Option<PathBuf>),
}

#[derive(Default)]
pub(crate) struct WorkspaceResolveOptions {
    pub(crate) default_config: DefaultConfigResolution,
    pub(crate) interactive: bool,
    pub(crate) clear_reasoning_effort: bool,
}

pub(crate) struct WorkspaceRuntime {
    pub(crate) workdir: PathBuf,
    pub(crate) trust: TrustDecision,
    pub(crate) runtime: ResolvedRuntime,
    pub(crate) wire: Arc<dyn Wire>,
}

impl WorkspaceRuntime {
    pub(crate) async fn resolve(
        workspace: &WorkspaceArgs,
        options: WorkspaceResolveOptions,
    ) -> Result<Self> {
        let workdir = resolve_workdir(workspace.cwd.clone())?;
        let trust = resolve_workspace_trust(&workdir, workspace.trust, options.interactive);
        let project_root = (trust == TrustDecision::Allowed).then_some(workdir.as_path());
        let mut lookup = workspace.provider.to_lookup(project_root);
        if options.clear_reasoning_effort {
            lookup.reasoning_effort_arg = None;
        }
        lookup.default_config_path = match options.default_config {
            DefaultConfigResolution::Standard => resolve_default_config_path(),
            DefaultConfigResolution::WithDefault(default_config_path) => default_config_path,
        };
        let mut runtime = resolve_provider(lookup).await?;
        runtime.extensions.plugins =
            resolve_effective_plugins(&runtime.extensions.plugins, &workdir, trust);
        let wire = build_wire(runtime.model.provider.clone())?;
        Ok(Self {
            workdir,
            trust,
            runtime,
            wire,
        })
    }
}

pub(crate) struct AssembleAgentParams {
    pub(crate) wire: Arc<dyn Wire>,
    pub(crate) workdir: PathBuf,
    pub(crate) agent_cfg: AgentConfig,
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) plugins: Vec<PluginConfig>,
    pub(crate) skills: Arc<SkillRegistry>,
    pub(crate) memory_cfg: MemoryConfig,
    pub(crate) trust: TrustDecision,
    pub(crate) attachments_cfg: AttachmentsConfig,
    pub(crate) catalog_model: Option<CatalogModel>,
    pub(crate) state_db_path: Option<PathBuf>,
    pub(crate) hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
}

pub(crate) struct PreloadedAgentParams<'a> {
    pub(crate) wire: Arc<dyn Wire>,
    pub(crate) workdir: PathBuf,
    pub(crate) agent_cfg: AgentConfig,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) hook_runner: HookRunner,
    pub(crate) plugins: &'a [Arc<PluginClient>],
    pub(crate) plugin_sections: Vec<PromptSection>,
    pub(crate) skills: Arc<SkillRegistry>,
    pub(crate) memory_cfg: MemoryConfig,
    pub(crate) trust: TrustDecision,
    pub(crate) attachment_resolver: Option<Arc<AttachmentResolver>>,
}

pub(crate) async fn assemble_agent(
    params: AssembleAgentParams,
) -> Result<(Agent, Vec<Arc<PluginClient>>)> {
    let AssembleAgentParams {
        wire,
        workdir,
        agent_cfg,
        hooks,
        plugins,
        skills,
        memory_cfg,
        trust,
        attachments_cfg,
        catalog_model,
        state_db_path,
        hint_tx,
    } = params;

    let (tools, hook_runner, plugin_clients) = build_tools_and_plugins(ToolsAndPluginsParams {
        workdir: &workdir,
        plugins: &plugins,
        skills: &skills,
        wire: &wire,
        wire_model: &agent_cfg.model,
        max_turns: agent_cfg.max_turns,
        hooks,
        state_db_path: state_db_path.as_deref(),
        hint_tx,
    })
    .await?;
    let plugin_sections = collect_plugin_prompt_sections(&plugin_clients, &workdir).await;
    let attachment_resolver =
        build_attachment_resolver(attachments_cfg, catalog_model, &plugin_clients);

    let agent = match assemble_agent_with_plugins(PreloadedAgentParams {
        wire,
        workdir,
        agent_cfg,
        tools,
        hook_runner,
        plugins: &plugin_clients,
        plugin_sections,
        skills,
        memory_cfg,
        trust,
        attachment_resolver,
    }) {
        Ok(agent) => agent,

        Err(err) => {
            shutdown_plugins(&plugin_clients).await;
            return Err(err);
        }
    };

    Ok((agent, plugin_clients))
}

pub(crate) fn assemble_agent_with_plugins(params: PreloadedAgentParams<'_>) -> Result<Agent> {
    let PreloadedAgentParams {
        wire,
        workdir,
        mut agent_cfg,
        tools,
        hook_runner,
        plugins,
        plugin_sections,
        skills,
        memory_cfg,
        trust,
        attachment_resolver,
    } = params;

    let prompt_inputs = SystemPromptInputs {
        explicit_system: agent_cfg.system.clone(),
        workdir: workdir.clone(),
        model: Some(agent_cfg.model.clone()),
        memory_cfg,
        skills: Arc::clone(&skills),
        plugin_sections,
        trust,
    };
    agent_cfg.system = build_system_prompt(&prompt_inputs)?;
    let system_refresher = make_system_refresher(prompt_inputs);
    let mut agent = attach_optional_plugins(
        Agent::new(wire, tools, ToolContext::new(workdir), agent_cfg)
            .with_hooks(hook_runner)
            .with_skills(skills)
            .with_system_refresher(system_refresher),
        plugins,
    );
    if let Some(resolver) = attachment_resolver {
        agent = agent.with_attachment_resolver(resolver);
    }
    Ok(agent)
}

pub(crate) fn resolve_workspace_trust(
    workdir: &Path,
    trust_flag: bool,
    interactive: bool,
) -> TrustDecision {
    if trust_flag {
        return TrustDecision::Allowed;
    }

    let Ok(mut store) = TrustStore::load_default() else {
        return TrustDecision::Untrusted;
    };

    let should_prompt =
        interactive && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    resolve_workspace_trust_in_store(
        &mut store,
        workdir,
        should_prompt,
        std::io::stdin().lock(),
        std::io::stderr().lock(),
    )
}

fn resolve_workspace_trust_in_store(
    store: &mut TrustStore,
    workdir: &Path,
    prompt_user: bool,
    mut reader: impl std::io::BufRead,
    mut writer: impl std::io::Write,
) -> TrustDecision {
    if matches!(store.gate_project(workdir), Ok(TrustDecision::Allowed)) {
        return TrustDecision::Allowed;
    }

    if !prompt_user {
        return TrustDecision::Untrusted;
    }

    _ = write!(
        writer,
        "Trust workspace {} to load project-local skills, MCP configs, and prompt overrides? [y/N] ",
        workdir.display()
    );
    _ = writer.flush();
    let mut response = String::new();
    if reader.read_line(&mut response).is_err() {
        return TrustDecision::Untrusted;
    }

    let trimmed = response.trim();
    if !trimmed.eq_ignore_ascii_case("y") && !trimmed.eq_ignore_ascii_case("yes") {
        return TrustDecision::Untrusted;
    }

    if store.trust(workdir).is_ok() {
        _ = store.save();
    }
    TrustDecision::Allowed
}

#[cfg(test)]
mod tests {
    use ox_core::trust::{TrustDecision, TrustStore};
    use tempfile::TempDir;

    use super::resolve_workspace_trust_in_store;

    #[test]
    fn resolve_workspace_trust_in_store_prompts_and_persists_approval() {
        let dir = TempDir::new().expect("create temp workspace");
        let trust_file = dir.path().join("trusted.toml");
        let mut store = TrustStore::load(&trust_file).expect("load empty trust store");

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                false,
                std::io::Cursor::new(b""),
                &mut out,
            ),
            TrustDecision::Untrusted
        );
        assert_eq!(out, b"");

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b"n\n"),
                &mut out,
            ),
            TrustDecision::Untrusted
        );
        assert!(
            String::from_utf8(out)
                .expect("utf8")
                .contains("Trust workspace")
        );

        let mut out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b"y\n"),
                &mut out,
            ),
            TrustDecision::Allowed
        );
        assert!(store.is_trusted(dir.path()).expect("check trust"));

        let mut second_out = Vec::new();
        assert_eq!(
            resolve_workspace_trust_in_store(
                &mut store,
                dir.path(),
                true,
                std::io::Cursor::new(b""),
                &mut second_out,
            ),
            TrustDecision::Allowed
        );
        assert_eq!(second_out, b"");

        let reloaded = TrustStore::load(&trust_file).expect("reload trust store");
        assert!(reloaded.is_trusted(dir.path()).expect("persisted trust"));
    }
}
