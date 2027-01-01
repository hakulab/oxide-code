//! Tool registry construction, subagent wiring, and attachment resolver setup.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, RwLock};

use ox_core::agent::{Agent, PermissionHandler};
use ox_core::attachments::AttachmentResolver;
use ox_core::catalog::CatalogModel;
use ox_core::client::Wire;
use ox_core::config::{AgentProfile, AttachmentsConfig};
use ox_core::elicitation::{AskUserTool, ElicitationHandler};
use ox_core::hooks::HookRunner;
use ox_core::mailbox::{AgentMailbox, ListPeersTool, ROOT_PEER_ID, SendMessageTool};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginClient, PluginManager, register_plugin_tools};
use ox_core::session::SessionStore;
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{
    AgentSpawner, InvokeSubagentTool, ModelResolver, TeamHandle, filter_tool_registry,
};
use ox_core::tools::{Tool, ToolRegistry};

pub(crate) struct SubagentWiring<'a> {
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) max_turns: Option<usize>,
    pub(crate) max_stop_blocks: usize,
    pub(crate) max_parallel_tool_calls: Option<usize>,
    pub(crate) max_parallel_tool_calls_handle: Option<Arc<AtomicUsize>>,
    pub(crate) trusted: Option<bool>,
    pub(crate) hooks: &'a HookRunner,
    pub(crate) model_resolver: Arc<dyn ModelResolver>,
    pub(crate) profiles: Arc<BTreeMap<String, AgentProfile>>,
    pub(crate) permission_handler: Option<Arc<dyn PermissionHandler>>,
    pub(crate) session_mode: Option<Arc<RwLock<SessionMode>>>,
    pub(crate) mailbox: Option<Arc<AgentMailbox>>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) team: Option<Arc<TeamHandle>>,
}

/// Session-scoped tool overrides, MCP servers, and elicitation layered ahead of workspace plugins
/// before profile allowlist and read-only filtering.
#[derive(Default, Clone)]
pub(crate) struct SessionToolOverlay {
    pub(crate) overridden_mcp_servers: Vec<String>,
    pub(crate) session_mcp_client: Option<Arc<PluginClient>>,
    pub(crate) tool_overrides: Vec<Arc<dyn Tool>>,
    pub(crate) elicitation_handler: Option<Arc<dyn ElicitationHandler>>,
    pub(crate) capability_router: Option<Arc<ox_acp::CapabilityRouter>>,
    pub(crate) read_only: bool,
}

pub(in crate::workspace) fn build_tool_registry(
    plugins: &[Arc<PluginClient>],
    skills: &Arc<SkillRegistry>,
    active_profile: Option<&AgentProfile>,
    subagent: SubagentWiring<'_>,
) -> (Arc<ToolRegistry>, AgentSpawner) {
    build_tool_registry_with_overlay(plugins, skills, active_profile, None, subagent)
}

pub(crate) fn build_tool_registry_with_overlay(
    plugins: &[Arc<PluginClient>],
    skills: &Arc<SkillRegistry>,
    active_profile: Option<&AgentProfile>,
    overlay: Option<&SessionToolOverlay>,
    subagent: SubagentWiring<'_>,
) -> (Arc<ToolRegistry>, AgentSpawner) {
    let mut raw_registry = ToolRegistry::new().with_subagent_only(true);
    for client in plugins {
        register_plugin_tools(&mut raw_registry, client);
    }

    if let Some(overlay) = overlay {
        apply_session_tool_overlay(&mut raw_registry, overlay);
    }

    if !skills.is_empty() {
        raw_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(skills))));
    }

    let read_only = active_profile.is_some_and(|profile| profile.read_only)
        || overlay.is_some_and(|overlay| overlay.read_only);
    let base_registry = match active_profile {
        Some(profile) => filter_tool_registry(&raw_registry, profile.tools.as_deref(), read_only),
        None if read_only => raw_registry.filtered_read_only(),
        None => raw_registry,
    };

    let base_tools = Arc::new(base_registry);
    let has_profiles = !subagent.profiles.is_empty();
    let mut spawner = AgentSpawner::new(
        Arc::clone(subagent.wire),
        Arc::clone(&base_tools),
        subagent.wire_model,
    )
    .with_max_turns(subagent.max_turns)
    .with_max_stop_blocks(subagent.max_stop_blocks)
    .with_max_parallel_tool_calls(subagent.max_parallel_tool_calls)
    .with_hooks(subagent.hooks.clone())
    .with_skills(Arc::clone(skills))
    .with_model_resolver(subagent.model_resolver)
    .with_profiles(subagent.profiles);
    if let Some(trusted) = subagent.trusted {
        spawner = spawner.with_workspace_trust(trusted);
    }
    if let Some(handler) = subagent.permission_handler {
        spawner = spawner.with_permission_handler(handler);
    }
    if let Some(session_mode) = subagent.session_mode {
        spawner = spawner.with_session_mode_handle(session_mode);
    }
    if let Some(handle) = subagent.max_parallel_tool_calls_handle {
        spawner = spawner.with_max_parallel_tool_calls_handle(handle);
    }
    if let Some(store) = subagent.session_store {
        spawner = spawner.with_session_store(store);
    }
    if let Some(team) = &subagent.team {
        spawner = spawner.with_team(team);
        team.set_spawner(spawner.clone());
    }

    let mut root_registry = (*base_tools).clone();
    root_registry.set_include_subagent_only(false);
    let allowed_tools = active_profile.and_then(|profile| profile.tools.as_deref());
    let mut register_if_allowed = |tool: Arc<dyn Tool>| {
        let spec = tool.spec();
        if (!read_only || spec.read_only)
            && allowed_tools.is_none_or(|allowed| allowed.iter().any(|name| name == &spec.name))
        {
            root_registry.register(tool);
        }
    };
    if has_profiles {
        let invoke_tool = match subagent.team {
            Some(team) => InvokeSubagentTool::with_team(spawner.clone(), team),
            None => InvokeSubagentTool::new(spawner.clone()),
        };
        register_if_allowed(Arc::new(invoke_tool));
    }
    if let Some(mailbox) = subagent.mailbox {
        register_if_allowed(Arc::new(SendMessageTool::new(
            Arc::clone(&mailbox),
            ROOT_PEER_ID,
        )));
        register_if_allowed(Arc::new(ListPeersTool::new(mailbox)));
    }

    (Arc::new(root_registry), spawner)
}

fn apply_session_tool_overlay(raw_registry: &mut ToolRegistry, overlay: &SessionToolOverlay) {
    for server_name in &overlay.overridden_mcp_servers {
        let prefix = format!("{server_name}__");
        let colliding: Vec<String> = raw_registry
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .filter(|name| name.starts_with(&prefix))
            .collect();
        for name in colliding {
            _ = raw_registry.remove(&name);
        }
    }
    if let Some(mcp_client) = &overlay.session_mcp_client {
        register_plugin_tools(raw_registry, mcp_client);
    }
    for tool in &overlay.tool_overrides {
        if let Some(router) = &overlay.capability_router {
            let name = tool.spec().name;
            if let Some(existing) = raw_registry.get(&name) {
                router.set_fallback_tool(name, existing);
            }
        }
        raw_registry.register(Arc::clone(tool));
    }
    if let Some(handler) = &overlay.elicitation_handler
        && handler.supports_form()
    {
        raw_registry.register(Arc::new(AskUserTool::new(Arc::clone(handler))));
    }
}

pub(crate) fn build_attachment_resolver(
    attachments_cfg: AttachmentsConfig,
    catalog_model: Option<CatalogModel>,
    plugins: &[Arc<PluginClient>],
) -> Option<Arc<AttachmentResolver>> {
    let mut resolver = AttachmentResolver::from_optional_model(attachments_cfg, catalog_model)?;
    if !plugins.is_empty() {
        resolver = resolver.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())));
    }
    Some(Arc::new(resolver))
}

pub(in crate::workspace) fn attach_optional_plugins(
    agent: Agent,
    plugins: &[Arc<PluginClient>],
) -> Agent {
    if plugins.is_empty() {
        agent
    } else {
        agent.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())))
    }
}
