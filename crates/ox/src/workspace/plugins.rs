//! Plugin lifecycle, tool registry construction, and attachment resolver wiring.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result, bail};
use futures_util::future::join_all;
use ox_core::agent::{Agent, PermissionHandler};
use ox_core::attachments::AttachmentResolver;
use ox_core::catalog::CatalogModel;
use ox_core::client::Wire;
use ox_core::config::{AgentProfile, AttachmentsConfig, SandboxConfig};
use ox_core::elicitation::{AskUserTool, ElicitationHandler};
use ox_core::hooks::{HookConfig, HookRunner};
use ox_core::mailbox::{AgentMailbox, ListPeersTool, ROOT_PEER_ID, SendMessageTool};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    HostCallback, PluginClient, PluginConfig, PluginHint, PluginLifecycleEvent, PluginManager,
    PluginTaskEvent, PromptSectionsParams, register_plugin_tools, resolve_plugin_binary_in,
};
use ox_core::prompt::PromptSection;
use ox_core::session::SessionStore;
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{
    AgentSpawner, InvokeSubagentTool, ModelResolver, TeamHandle, filter_tool_registry,
};
use ox_core::tools::{Tool, ToolRegistry};
use ox_core::trust::TrustDecision;
use ox_sys::xdg;
use serde_json::Value;
use tokio::sync::mpsc;

use super::callback::{ScopedHostCallback, WorkspaceHostCallback};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoEnablePolicy {
    Always,
    WhenConfigured(&'static [&'static str]),
    WhenConfiguredLayered(&'static [&'static str]),
}

#[derive(Clone, Copy)]
struct OfficialPluginSpec {
    name: &'static str,
    binary: &'static str,
    policy: AutoEnablePolicy,
    default_timeout_ms: Option<u64>,
    default_startup_timeout_ms: Option<u64>,
}

const OFFICIAL_PLUGINS: &[OfficialPluginSpec] = &[
    OfficialPluginSpec {
        name: "compaction",
        binary: "ox-plugin-compaction",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "memory",
        binary: "ox-plugin-memory",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "stats",
        binary: "ox-plugin-stats",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: None,
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "tools",
        binary: "ox-plugin-tools",
        policy: AutoEnablePolicy::Always,
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "guard",
        binary: "ox-plugin-guard",
        policy: AutoEnablePolicy::WhenConfiguredLayered(&["guard.toml"]),
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: None,
    },
    OfficialPluginSpec {
        name: "mcp",
        binary: "ox-plugin-mcp",
        policy: AutoEnablePolicy::WhenConfigured(&["mcp.toml", "mcp.json"]),
        default_timeout_ms: Some(0),
        default_startup_timeout_ms: Some(0),
    },
];

pub(crate) struct PluginDiscoveryContext<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) trust: TrustDecision,
    pub(crate) exe_dir: Option<&'a Path>,
    pub(crate) path_env: Option<&'a OsStr>,
    pub(crate) xdg_config_home: Option<&'a Path>,
}

pub(crate) fn is_daemon_global_plugin(name: &str) -> bool {
    matches!(name, "compaction" | "stats" | "memory")
}

pub(crate) fn resolve_official_plugin_binary(name: &str) -> Option<PathBuf> {
    let spec = OFFICIAL_PLUGINS
        .iter()
        .find(|spec| spec.name == name || spec.binary == name)?;
    ox_core::plugin::resolve_plugin_binary(spec.binary)
}

pub(crate) fn merge_inline_plugin_tables(
    plugins: &[PluginConfig],
    mcp: &toml::Table,
    guard: &toml::Table,
) -> Result<Vec<PluginConfig>> {
    let mut merged = Vec::with_capacity(plugins.len() + 2);
    for (name, table) in [("mcp", mcp), ("guard", guard)] {
        if table.is_empty() {
            continue;
        }
        merged.push(inline_plugin_table_to_config(name, table)?);
    }
    merged.extend(plugins.iter().cloned());
    Ok(merged)
}

fn inline_plugin_table_to_config(name: &str, table: &toml::Table) -> Result<PluginConfig> {
    let mut payload = table.clone();
    let enabled = match payload.remove("enabled") {
        Some(toml::Value::Boolean(flag)) => Some(flag),
        Some(other) => {
            let kind = other.type_str();
            bail!("[{name}].enabled must be a boolean, got {kind}");
        }
        None => None,
    };
    let config = if payload.is_empty() {
        Value::Null
    } else {
        serde_json::to_value(payload)
            .with_context(|| format!("failed to serialize [{name}] configuration table"))?
    };
    Ok(PluginConfig {
        name: name.to_owned(),
        command: Vec::new(),
        enabled,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config,
    })
}

pub(crate) fn resolve_effective_plugins(
    configured: &[PluginConfig],
    workdir: &Path,
    trust: TrustDecision,
) -> Vec<PluginConfig> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let xdg_config_home = xdg::config_home();
    let ctx = PluginDiscoveryContext {
        workdir,
        trust,
        exe_dir: exe_dir.as_deref(),
        path_env: path_env.as_deref(),
        xdg_config_home: xdg_config_home.as_deref(),
    };
    resolve_effective_plugins_with_ctx(configured, &ctx)
}

pub(crate) fn resolve_effective_plugins_with_ctx(
    configured: &[PluginConfig],
    ctx: &PluginDiscoveryContext<'_>,
) -> Vec<PluginConfig> {
    let mut folded = fold_configured_plugins(configured);
    let mut effective = Vec::with_capacity(OFFICIAL_PLUGINS.len() + folded.len());

    for spec in OFFICIAL_PLUGINS {
        let mut user_entry = take_folded_plugin(&mut folded, spec.name);
        if user_entry
            .as_ref()
            .is_some_and(|entry| entry.enabled == Some(false))
        {
            continue;
        }
        if let Some(mut entry) = user_entry.take_if(|entry| !entry.command.is_empty()) {
            apply_official_timeout_defaults(&mut entry, spec);
            effective.push(entry);
            continue;
        }

        let discovered_configs = match spec.policy {
            AutoEnablePolicy::Always => Vec::new(),

            AutoEnablePolicy::WhenConfigured(filenames) => {
                let discovered = discover_plugin_config(ctx, filenames);
                let active = discovered.is_some()
                    || user_entry.as_ref().is_some_and(|entry| {
                        entry.enabled == Some(true) || is_non_empty_config(&entry.config)
                    });
                if !active {
                    continue;
                }
                discovered
                    .into_iter()
                    .map(|path| ("--config", path))
                    .collect()
            }

            AutoEnablePolicy::WhenConfiguredLayered(filenames) => {
                let discovered = discover_layered_plugin_configs(ctx, filenames);
                let active = !discovered.is_empty()
                    || user_entry.as_ref().is_some_and(|entry| {
                        entry.enabled == Some(true) || is_non_empty_config(&entry.config)
                    });
                if !active {
                    continue;
                }
                discovered
            }
        };

        let Some(binary_path) = resolve_plugin_binary_in(spec.binary, ctx.exe_dir, ctx.path_env)
        else {
            if user_entry.is_some() {
                tracing::warn!(
                    plugin = spec.name,
                    binary = spec.binary,
                    "official plugin binary not found, skipping configured override"
                );
            } else {
                tracing::debug!(
                    plugin = spec.name,
                    binary = spec.binary,
                    "official plugin binary not found, skipping auto-enable"
                );
            }
            continue;
        };

        let mut command = vec![binary_path.to_string_lossy().into_owned()];
        for (flag, config_path) in discovered_configs {
            command.push(flag.to_owned());
            command.push(config_path.to_string_lossy().into_owned());
        }

        let resolved = match user_entry {
            Some(mut entry) => {
                entry.command = command;
                apply_official_timeout_defaults(&mut entry, spec);
                entry
            }

            None => PluginConfig {
                name: spec.name.to_owned(),
                command,
                enabled: None,
                timeout_ms: spec.default_timeout_ms,
                startup_timeout_ms: spec.default_startup_timeout_ms,
                env: BTreeMap::new(),
                config: Value::Null,
            },
        };
        effective.push(resolved);
    }

    for entry in folded {
        if entry.is_enabled() {
            effective.push(entry);
        }
    }

    effective
}

fn apply_official_timeout_defaults(entry: &mut PluginConfig, spec: &OfficialPluginSpec) {
    if entry.startup_timeout_ms.is_none() && matches!(entry.timeout_ms, None | Some(0)) {
        entry.startup_timeout_ms = spec.default_startup_timeout_ms;
    }
    if entry.timeout_ms.is_none() {
        entry.timeout_ms = spec.default_timeout_ms;
    }
}

pub(crate) fn inject_tools_sandbox_config(
    plugins: &mut [PluginConfig],
    sandbox: &SandboxConfig,
    workdir: &Path,
    ox_bin: Option<&Path>,
) -> Result<()> {
    if !sandbox.enabled {
        return Ok(());
    }
    let spec = sandbox.resolve(workdir);
    let spec_value =
        serde_json::to_value(&spec).context("failed to serialize resolved sandbox policy")?;
    let bin_value = ox_bin
        .map(|bin| serde_json::to_value(bin).context("failed to serialize ox binary path"))
        .transpose()?;
    for plugin in plugins.iter_mut() {
        if plugin.name != "tools" {
            continue;
        }
        if !plugin.config.is_object() {
            plugin.config = Value::Object(serde_json::Map::new());
        }
        if let Some(obj) = plugin.config.as_object_mut() {
            obj.insert("sandbox".to_owned(), spec_value.clone());
            if let Some(bin_val) = &bin_value {
                obj.insert("ox_bin".to_owned(), bin_val.clone());
            }
        }
    }
    Ok(())
}

pub(crate) fn fold_configured_plugins(configured: &[PluginConfig]) -> Vec<PluginConfig> {
    let mut folded: Vec<PluginConfig> = Vec::with_capacity(configured.len());
    for cfg in configured {
        if let Some(existing) = folded.iter_mut().find(|entry| entry.name == cfg.name) {
            if !cfg.command.is_empty() {
                existing.command.clone_from(&cfg.command);
            }
            if cfg.enabled.is_some() {
                existing.enabled = cfg.enabled;
            }
            if cfg.timeout_ms.is_some() {
                existing.timeout_ms = cfg.timeout_ms;
            }
            if cfg.startup_timeout_ms.is_some() {
                existing.startup_timeout_ms = cfg.startup_timeout_ms;
            }
            existing
                .env
                .extend(cfg.env.iter().map(|(k, v)| (k.clone(), v.clone())));
            if !cfg.config.is_null() {
                existing.config.clone_from(&cfg.config);
            }
        } else {
            folded.push(cfg.clone());
        }
    }
    folded
}

fn take_folded_plugin(folded: &mut Vec<PluginConfig>, name: &str) -> Option<PluginConfig> {
    let idx = folded.iter().position(|entry| entry.name == name)?;
    Some(folded.remove(idx))
}

fn discover_plugin_config(ctx: &PluginDiscoveryContext<'_>, filenames: &[&str]) -> Option<PathBuf> {
    let trusted_project_dir =
        (ctx.trust == TrustDecision::Allowed).then(|| ctx.workdir.join(".ox"));
    let xdg_dir = ctx.xdg_config_home.map(|home| home.join("ox"));

    for dir in [trusted_project_dir, xdg_dir].into_iter().flatten() {
        for filename in filenames {
            let candidate = dir.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn discover_layered_plugin_configs(
    ctx: &PluginDiscoveryContext<'_>,
    filenames: &[&str],
) -> Vec<(&'static str, PathBuf)> {
    let xdg_dir = ctx.xdg_config_home.map(|home| home.join("ox"));
    let trusted_project_dir =
        (ctx.trust == TrustDecision::Allowed).then(|| ctx.workdir.join(".ox"));

    let mut found = Vec::new();
    for (flag, dir) in [("--config", xdg_dir), ("--overlay", trusted_project_dir)] {
        if let Some(dir) = dir
            && let Some(candidate) = filenames
                .iter()
                .map(|filename| dir.join(filename))
                .find(|path| path.is_file())
        {
            found.push((flag, candidate));
        }
    }
    found
}

fn is_non_empty_config(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

pub(crate) struct PluginSpawnInputs<'a> {
    pub(crate) workdir: &'a Path,
    pub(crate) plugins: &'a [PluginConfig],
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
    pub(crate) hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    pub(crate) lifecycle_tx: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    pub(crate) task_event_tx: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
}

pub(crate) async fn spawn_plugins_and_hooks(
    inputs: PluginSpawnInputs<'_>,
) -> Result<(
    Arc<WorkspaceHostCallback>,
    HookRunner,
    Vec<Arc<PluginClient>>,
)> {
    let callback = Arc::new(
        WorkspaceHostCallback::new(
            inputs.workdir.to_path_buf(),
            Arc::clone(inputs.wire),
            inputs.wire_model.to_owned(),
            inputs.model_resolver,
            inputs.hint_tx,
        )
        .with_task_event_sender(inputs.task_event_tx),
    );
    let clients = spawn_plugins(
        inputs.plugins,
        Arc::clone(&callback),
        inputs.lifecycle_tx.as_ref(),
    )
    .await?;
    let hook_runner = HookRunner::new(inputs.hooks).with_plugins(clients.clone());
    callback.set_hooks(hook_runner.clone());
    Ok((callback, hook_runner, clients))
}

async fn spawn_plugins(
    plugins: &[PluginConfig],
    callback: Arc<WorkspaceHostCallback>,
    lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
) -> Result<Vec<Arc<PluginClient>>> {
    let mut clients = Vec::with_capacity(plugins.len());

    for plugin_cfg in plugins {
        if !plugin_cfg.is_enabled() {
            continue;
        }
        match spawn_single_plugin(plugin_cfg, &callback, lifecycle_tx).await {
            Ok(client) => clients.push(client),

            Err(err) => {
                shutdown_plugins(&clients).await;
                return Err(err)
                    .with_context(|| format!("failed to start plugin `{}`", plugin_cfg.name));
            }
        }
    }

    Ok(clients)
}

pub(super) fn find_plugin_config<'a>(
    plugins: &'a [PluginConfig],
    target: &str,
    config_name_override: Option<&str>,
) -> Option<&'a PluginConfig> {
    if let Some(override_name) = config_name_override
        && let Some(found) = plugins
            .iter()
            .find(|cfg| cfg.is_enabled() && cfg.name == override_name)
    {
        return Some(found);
    }
    if let Some(found) = plugins
        .iter()
        .find(|cfg| cfg.is_enabled() && cfg.name == target)
    {
        return Some(found);
    }
    plugins.iter().find(|cfg| {
        cfg.is_enabled()
            && OFFICIAL_PLUGINS
                .iter()
                .any(|spec| spec.name == cfg.name && spec.binary == target)
    })
}

pub(super) async fn spawn_plugins_best_effort(
    plugins: &[PluginConfig],
    callback: Arc<WorkspaceHostCallback>,
    lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
) -> (Vec<(String, Arc<PluginClient>)>, Vec<(String, String)>) {
    let enabled: Vec<&PluginConfig> = plugins
        .iter()
        .filter(|plugin_cfg| plugin_cfg.is_enabled())
        .collect();
    let results = join_all(enabled.into_iter().map(|plugin_cfg| {
        let callback = Arc::clone(&callback);
        async move {
            let outcome = spawn_single_plugin(plugin_cfg, &callback, lifecycle_tx).await;
            (plugin_cfg.name.clone(), outcome)
        }
    }))
    .await;

    let mut clients = Vec::with_capacity(results.len());
    let mut failed = Vec::new();
    for (name, outcome) in results {
        match outcome {
            Ok(client) => clients.push((name, client)),

            Err(err) => {
                tracing::warn!(
                    plugin = %name,
                    error = %err,
                    "failed to start plugin"
                );
                failed.push((name, err.to_string()));
            }
        }
    }

    (clients, failed)
}

pub(crate) async fn spawn_single_plugin(
    plugin_cfg: &PluginConfig,
    callback: &Arc<WorkspaceHostCallback>,
    lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
) -> Result<Arc<PluginClient>, ox_core::plugin::PluginError> {
    let scoped = Arc::new(ScopedHostCallback::new(
        plugin_cfg.name.clone(),
        Arc::clone(callback),
    ));
    let host_callback: Arc<dyn HostCallback> = Arc::clone(&scoped) as Arc<dyn HostCallback>;
    let mut client = PluginClient::spawn(plugin_cfg, host_callback).await?;
    if let Some(tx) = lifecycle_tx {
        client = client.with_lifecycle_sender(tx.clone());
    }
    scoped.set_manifest_name(client.manifest().name.clone());
    Ok(Arc::new(client))
}

pub(crate) async fn shutdown_plugins(clients: &[Arc<PluginClient>]) {
    for client in clients {
        _ = client.shutdown().await;
    }
}

pub(crate) struct SubagentWiring<'a> {
    pub(crate) wire: &'a Arc<dyn Wire>,
    pub(crate) wire_model: &'a str,
    pub(crate) max_turns: Option<usize>,
    pub(crate) max_stop_blocks: usize,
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
}

pub(crate) fn build_tool_registry(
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
            register_plugin_tools(&mut raw_registry, mcp_client);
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

    if !skills.is_empty() {
        raw_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(skills))));
    }

    let base_registry = match active_profile {
        Some(profile) => {
            filter_tool_registry(&raw_registry, profile.tools.as_deref(), profile.read_only)
        }
        None => raw_registry,
    };

    let base_tools = Arc::new(base_registry);
    let mut spawner = AgentSpawner::new(
        Arc::clone(subagent.wire),
        Arc::clone(&base_tools),
        subagent.wire_model,
    )
    .with_max_turns(subagent.max_turns)
    .with_max_stop_blocks(subagent.max_stop_blocks)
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
    if let Some(store) = subagent.session_store {
        spawner = spawner.with_session_store(store);
    }
    if let Some(team) = &subagent.team {
        spawner = spawner.with_team(team);
        team.set_spawner(spawner.clone());
    }

    let mut root_registry = (*base_tools).clone();
    root_registry.set_include_subagent_only(false);
    let read_only = active_profile.is_some_and(|profile| profile.read_only);
    let allowed_tools = active_profile.and_then(|profile| profile.tools.as_deref());
    let mut register_if_allowed = |tool: Arc<dyn Tool>| {
        let spec = tool.spec();
        if (!read_only || spec.read_only)
            && allowed_tools.is_none_or(|allowed| allowed.iter().any(|name| name == &spec.name))
        {
            root_registry.register(tool);
        }
    };
    let invoke_tool = match subagent.team {
        Some(team) => InvokeSubagentTool::with_team(spawner.clone(), team),
        None => InvokeSubagentTool::new(spawner.clone()),
    };
    register_if_allowed(Arc::new(invoke_tool));
    if let Some(mailbox) = subagent.mailbox {
        register_if_allowed(Arc::new(SendMessageTool::new(
            Arc::clone(&mailbox),
            ROOT_PEER_ID,
        )));
        register_if_allowed(Arc::new(ListPeersTool::new(mailbox)));
    }

    (Arc::new(root_registry), spawner)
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

pub(super) fn attach_optional_plugins(agent: Agent, plugins: &[Arc<PluginClient>]) -> Agent {
    if plugins.is_empty() {
        agent
    } else {
        agent.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())))
    }
}

pub(crate) async fn collect_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
) -> Vec<PromptSection> {
    let by_plugin = collect_plugin_prompt_sections_by_plugin(plugins, workdir, trust).await;
    flatten_plugin_prompt_sections(plugins, &by_plugin)
}

pub(crate) fn flatten_plugin_prompt_sections(
    plugins: &[Arc<PluginClient>],
    by_plugin: &HashMap<String, Vec<PromptSection>>,
) -> Vec<PromptSection> {
    plugins
        .iter()
        .flat_map(|client| {
            by_plugin
                .get(&client.manifest().name)
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

pub(crate) async fn collect_plugin_prompt_sections_by_plugin(
    plugins: &[Arc<PluginClient>],
    workdir: &Path,
    trust: TrustDecision,
) -> HashMap<String, Vec<PromptSection>> {
    let params = PromptSectionsParams {
        cwd: Some(workdir.to_path_buf()),
        trusted: Some(trust == TrustDecision::Allowed),
    };
    let mut by_plugin = HashMap::with_capacity(plugins.len());
    for client in plugins {
        let name = client.manifest().name.clone();
        let plugin_sections = match client.prompt_sections(&params).await {
            Ok(sections) => sections,

            Err(err) => {
                tracing::warn!(
                    plugin = %name,
                    error = %err,
                    "failed to query plugin prompt sections, falling back to manifest"
                );
                client.manifest().prompt_sections.clone()
            }
        };
        by_plugin.insert(name, plugin_sections);
    }
    by_plugin
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures_util::stream;
    use indoc::indoc;
    use ox_core::agent::{ASK_USER_TOOL_NAME, DEFAULT_MAX_STOP_BLOCKS};
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{ClientError, EventStream, Request, Wire};
    use ox_core::config::AgentProfile;
    use ox_core::hooks::HookRunner;
    use ox_core::plugin::{HostCallback, PluginConfig, PluginManifest};
    use ox_core::prompt::PromptSection;
    use ox_core::skills::SkillRegistry;
    use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
    use ox_core::test_support::{ScriptedPlugin, ScriptedReply, TEST_MODEL};
    use ox_core::trust::TrustDecision;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        SubagentWiring, build_tool_registry, collect_plugin_prompt_sections, shutdown_plugins,
        spawn_plugins, spawn_plugins_best_effort,
    };
    use crate::test_support::{mock_plugin_command, write_executable};
    use crate::workspace::callback::WorkspaceHostCallback;
    use crate::workspace::prompt::{
        SystemPromptInputs, build_system_prompt_and_refresher, discover_skills,
    };

    #[test]
    fn merge_inline_plugin_tables_auto_enables_respects_enabled_and_lets_plugins_override() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let mcp_bin = write_executable(exe_dir.path(), "ox-plugin-mcp");
        let guard_bin = write_executable(exe_dir.path(), "ox-plugin-guard");
        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let mcp: toml::Table = toml::from_str(indoc! {r#"
            timeout_ms = 60000

            [servers.local]
            command = ["mcp-local"]
        "#})
        .expect("parse mcp table");
        let guard: toml::Table = toml::from_str(indoc! {"
            enabled = true

            [file_edits]
            enabled = true
        "})
        .expect("parse guard table");

        let merged = super::merge_inline_plugin_tables(&[], &mcp, &guard).expect("merge tables");
        let resolved = super::resolve_effective_plugins_with_ctx(&merged, &ctx);

        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].name, "guard");
        assert_eq!(
            resolved[0].command,
            vec![guard_bin.to_string_lossy().into_owned()]
        );
        assert_eq!(resolved[0].enabled, Some(true));
        assert_eq!(
            resolved[0].config,
            json!({ "file_edits": { "enabled": true } })
        );
        assert_eq!(resolved[1].name, "mcp");
        assert_eq!(
            resolved[1].command,
            vec![mcp_bin.to_string_lossy().into_owned()]
        );
        assert_eq!(resolved[1].enabled, None);
        assert_eq!(resolved[1].timeout_ms, Some(0));
        assert_eq!(
            resolved[1].config,
            json!({
                "timeout_ms": 60_000,
                "servers": { "local": { "command": ["mcp-local"] } }
            })
        );

        let disabled_guard: toml::Table = toml::from_str("enabled = false\n").expect("parse");
        let merged_disabled =
            super::merge_inline_plugin_tables(&[], &toml::Table::new(), &disabled_guard)
                .expect("merge disabled guard");
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&merged_disabled, &ctx),
            []
        );

        let explicit = vec![
            PluginConfig {
                enabled: Some(false),
                ..plugin_entry("guard")
            },
            PluginConfig {
                timeout_ms: Some(45_000),
                ..plugin_entry("mcp")
            },
        ];
        let overridden =
            super::merge_inline_plugin_tables(&explicit, &mcp, &guard).expect("merge override");
        let resolved_override = super::resolve_effective_plugins_with_ctx(&overridden, &ctx);

        assert_eq!(resolved_override.len(), 1);
        assert_eq!(resolved_override[0].name, "mcp");
        assert_eq!(resolved_override[0].timeout_ms, Some(45_000));
        assert_eq!(
            resolved_override[0].config,
            json!({
                "timeout_ms": 60_000,
                "servers": { "local": { "command": ["mcp-local"] } }
            })
        );

        let invalid: toml::Table = toml::from_str(r#"enabled = "yes""#).expect("parse");
        let err = super::merge_inline_plugin_tables(&[], &invalid, &toml::Table::new())
            .expect_err("non-boolean enabled must fail");
        assert!(err.to_string().contains("[mcp].enabled must be a boolean"));
    }

    #[test]
    fn resolve_effective_plugins_prefers_sibling_exe_dir_over_path_and_skips_missing() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let path_dir = TempDir::new().expect("path dir");

        let sibling_compaction = write_executable(exe_dir.path(), "ox-plugin-compaction");
        _ = write_executable(path_dir.path(), "ox-plugin-compaction");
        let path_stats = write_executable(path_dir.path(), "ox-plugin-stats");
        _ = write_executable(exe_dir.path(), "ox-plugin-evil");
        _ = write_executable(path_dir.path(), "ox-plugin-evil");

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: Some(path_dir.path().as_os_str()),
            xdg_config_home: None,
        };

        let resolved = super::resolve_effective_plugins_with_ctx(&[], &ctx);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].name, "compaction");
        assert_eq!(
            resolved[0].command,
            vec![sibling_compaction.to_string_lossy().into_owned()]
        );
        assert_eq!(resolved[0].timeout_ms, Some(0));
        assert_eq!(resolved[1].name, "stats");
        assert_eq!(
            resolved[1].command,
            vec![path_stats.to_string_lossy().into_owned()]
        );

        let empty_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: None,
            path_env: None,
            xdg_config_home: None,
        };
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &empty_ctx),
            []
        );

        let relative_path_env =
            std::env::join_paths([Path::new(""), Path::new("."), Path::new("./bin")])
                .expect("join relative PATH entries");
        let relative_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: None,
            path_env: Some(relative_path_env.as_os_str()),
            xdg_config_home: None,
        };
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &relative_ctx),
            []
        );

        let mixed_path_env = std::env::join_paths([Path::new(""), Path::new("."), path_dir.path()])
            .expect("join mixed PATH entries");
        assert_eq!(
            ox_core::plugin::resolve_plugin_binary_in(
                "ox-plugin-stats",
                None,
                Some(mixed_path_env.as_os_str()),
            ),
            Some(path_stats)
        );
    }

    #[test]
    fn resolve_effective_plugins_supports_opt_out_config_only_and_explicit_command() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let compaction_bin = write_executable(exe_dir.path(), "ox-plugin-compaction");
        _ = write_executable(exe_dir.path(), "ox-plugin-stats");

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let configured = vec![
            PluginConfig {
                enabled: Some(false),
                ..plugin_entry("stats")
            },
            PluginConfig {
                timeout_ms: Some(45_000),
                env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
                config: json!({ "max_tokens": 2048 }),
                ..plugin_entry("compaction")
            },
            PluginConfig {
                env: BTreeMap::from([("B".to_owned(), "2".to_owned())]),
                ..plugin_entry("compaction")
            },
            PluginConfig {
                command: vec!["/custom/mcp".to_owned()],
                ..plugin_entry("mcp")
            },
            PluginConfig {
                enabled: Some(false),
                command: vec!["/custom/disabled".to_owned()],
                ..plugin_entry("disabled-custom")
            },
            PluginConfig {
                command: Vec::new(),
                ..plugin_entry("broken-custom")
            },
        ];

        let resolved = super::resolve_effective_plugins_with_ctx(&configured, &ctx);
        let names: Vec<&str> = resolved.iter().map(|cfg| cfg.name.as_str()).collect();
        assert_eq!(names, vec!["compaction", "mcp", "broken-custom"]);

        assert_eq!(
            resolved[0].command,
            vec![compaction_bin.to_string_lossy().into_owned()]
        );
        assert_eq!(resolved[0].timeout_ms, Some(45_000));
        assert_eq!(resolved[0].env.get("A").map(String::as_str), Some("1"));
        assert_eq!(resolved[0].env.get("B").map(String::as_str), Some("2"));
        assert_eq!(resolved[0].config, json!({ "max_tokens": 2048 }));

        assert_eq!(resolved[1].command, vec!["/custom/mcp"]);
        assert_eq!(resolved[2].command, Vec::<String>::new());
    }

    #[test]
    fn resolve_effective_plugins_gates_mcp_on_trust_config_files_inline_config_and_enabled() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let xdg_dir = TempDir::new().expect("xdg dir");
        let mcp_bin = write_executable(exe_dir.path(), "ox-plugin-mcp");
        let mcp_bin_str = mcp_bin.to_string_lossy().into_owned();

        let base_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: Some(xdg_dir.path()),
        };

        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &base_ctx),
            []
        );

        let project_ox = workdir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");
        let project_mcp = project_ox.join("mcp.toml");
        std::fs::write(&project_mcp, "[servers]\n").expect("write project mcp.toml");

        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &base_ctx),
            []
        );

        let trusted_ctx = super::PluginDiscoveryContext {
            trust: TrustDecision::Allowed,
            ..base_ctx
        };
        let trusted_resolved = super::resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
        assert_eq!(trusted_resolved.len(), 1);
        assert_eq!(trusted_resolved[0].name, "mcp");
        assert_eq!(
            trusted_resolved[0].command,
            vec![
                mcp_bin_str.clone(),
                "--config".to_owned(),
                project_mcp.to_string_lossy().into_owned(),
            ]
        );

        let user_ox = xdg_dir.path().join("ox");
        std::fs::create_dir_all(&user_ox).expect("create user ox dir");
        let user_mcp_json = user_ox.join("mcp.json");
        std::fs::write(&user_mcp_json, "{}").expect("write user mcp.json");

        let xdg_resolved = super::resolve_effective_plugins_with_ctx(&[], &base_ctx);
        assert_eq!(xdg_resolved.len(), 1);
        assert_eq!(
            xdg_resolved[0].command,
            vec![
                mcp_bin_str.clone(),
                "--config".to_owned(),
                user_mcp_json.to_string_lossy().into_owned(),
            ]
        );

        let trusted_precedence = super::resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
        assert_eq!(trusted_precedence.len(), 1);
        assert_eq!(
            trusted_precedence[0].command,
            vec![
                mcp_bin_str.clone(),
                "--config".to_owned(),
                project_mcp.to_string_lossy().into_owned(),
            ]
        );

        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("mcp")
        }];
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&disabled, &trusted_ctx),
            []
        );

        let no_files_ctx = super::PluginDiscoveryContext {
            xdg_config_home: None,
            ..base_ctx
        };
        let inline_cfg = vec![PluginConfig {
            config: json!({ "servers": { "local": { "command": "echo" } } }),
            ..plugin_entry("mcp")
        }];
        let inline_resolved = super::resolve_effective_plugins_with_ctx(&inline_cfg, &no_files_ctx);
        assert_eq!(inline_resolved.len(), 1);
        assert_eq!(inline_resolved[0].command, vec![mcp_bin_str.clone()]);

        let force_enabled = vec![PluginConfig {
            enabled: Some(true),
            ..plugin_entry("mcp")
        }];
        let forced_resolved =
            super::resolve_effective_plugins_with_ctx(&force_enabled, &no_files_ctx);
        assert_eq!(forced_resolved.len(), 1);
        assert_eq!(forced_resolved[0].command, vec![mcp_bin_str]);
    }

    #[test]
    fn resolve_effective_plugins_auto_enables_memory_and_supports_opt_out_and_override() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let memory_bin = write_executable(exe_dir.path(), "ox-plugin-memory");
        let memory_bin_str = memory_bin.to_string_lossy().into_owned();

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let auto = super::resolve_effective_plugins_with_ctx(&[], &ctx);
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].name, "memory");
        assert_eq!(auto[0].command, vec![memory_bin_str]);
        assert_eq!(auto[0].timeout_ms, None);

        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("memory")
        }];
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&disabled, &ctx),
            []
        );

        let custom = vec![PluginConfig {
            command: vec!["/custom/memory".to_owned()],
            ..plugin_entry("memory")
        }];
        let overridden = super::resolve_effective_plugins_with_ctx(&custom, &ctx);
        assert_eq!(overridden.len(), 1);
        assert_eq!(overridden[0].name, "memory");
        assert_eq!(overridden[0].command, vec!["/custom/memory"]);
        assert_eq!(overridden[0].timeout_ms, None);

        let missing_ctx = super::PluginDiscoveryContext {
            exe_dir: None,
            ..ctx
        };
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &missing_ctx),
            []
        );
    }

    #[test]
    fn resolve_effective_plugins_auto_enables_tools_with_unbounded_default_timeout() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let tools_bin = write_executable(exe_dir.path(), "ox-plugin-tools");
        let tools_bin_str = tools_bin.to_string_lossy().into_owned();

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let auto = super::resolve_effective_plugins_with_ctx(&[], &ctx);
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].name, "tools");
        assert_eq!(auto[0].command, vec![tools_bin_str.clone()]);
        assert_eq!(auto[0].timeout_ms, Some(0));

        let env_only = vec![PluginConfig {
            env: BTreeMap::from([("FOO".to_owned(), "bar".to_owned())]),
            ..plugin_entry("tools")
        }];
        let with_env = super::resolve_effective_plugins_with_ctx(&env_only, &ctx);
        assert_eq!(with_env.len(), 1);
        assert_eq!(with_env[0].timeout_ms, Some(0));
        assert_eq!(with_env[0].env.get("FOO").map(String::as_str), Some("bar"));

        let custom_timeout = vec![PluginConfig {
            timeout_ms: Some(15_000),
            ..plugin_entry("tools")
        }];
        let overridden = super::resolve_effective_plugins_with_ctx(&custom_timeout, &ctx);
        assert_eq!(overridden.len(), 1);
        assert_eq!(overridden[0].command, vec![tools_bin_str]);
        assert_eq!(overridden[0].timeout_ms, Some(15_000));

        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("tools")
        }];
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&disabled, &ctx),
            []
        );
    }

    #[test]
    fn resolve_effective_plugins_gates_guard_on_trust_config_files_inline_config_and_enabled() {
        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        let xdg_dir = TempDir::new().expect("xdg dir");
        let guard_bin = write_executable(exe_dir.path(), "ox-plugin-guard");
        let guard_bin_str = guard_bin.to_string_lossy().into_owned();

        let base_ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: Some(xdg_dir.path()),
        };

        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &base_ctx),
            []
        );

        let project_ox = workdir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");
        let project_guard = project_ox.join("guard.toml");
        std::fs::write(&project_guard, "rules = []\n").expect("write project guard.toml");

        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&[], &base_ctx),
            []
        );

        let trusted_ctx = super::PluginDiscoveryContext {
            trust: TrustDecision::Allowed,
            ..base_ctx
        };
        let trusted_resolved = super::resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
        assert_eq!(trusted_resolved.len(), 1);
        assert_eq!(trusted_resolved[0].name, "guard");
        assert_eq!(trusted_resolved[0].timeout_ms, Some(0));
        assert_eq!(
            trusted_resolved[0].command,
            vec![
                guard_bin_str.clone(),
                "--overlay".to_owned(),
                project_guard.to_string_lossy().into_owned(),
            ]
        );

        let user_ox = xdg_dir.path().join("ox");
        std::fs::create_dir_all(&user_ox).expect("create user ox dir");
        let user_guard = user_ox.join("guard.toml");
        std::fs::write(&user_guard, "rules = []\n").expect("write user guard.toml");

        let xdg_resolved = super::resolve_effective_plugins_with_ctx(&[], &base_ctx);
        assert_eq!(xdg_resolved.len(), 1);
        assert_eq!(
            xdg_resolved[0].command,
            vec![
                guard_bin_str.clone(),
                "--config".to_owned(),
                user_guard.to_string_lossy().into_owned(),
            ]
        );

        let layered_resolved = super::resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
        assert_eq!(layered_resolved.len(), 1);
        assert_eq!(
            layered_resolved[0].command,
            vec![
                guard_bin_str.clone(),
                "--config".to_owned(),
                user_guard.to_string_lossy().into_owned(),
                "--overlay".to_owned(),
                project_guard.to_string_lossy().into_owned(),
            ]
        );

        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("guard")
        }];
        assert_eq!(
            super::resolve_effective_plugins_with_ctx(&disabled, &trusted_ctx),
            []
        );

        let no_files_ctx = super::PluginDiscoveryContext {
            xdg_config_home: None,
            ..base_ctx
        };
        let inline_cfg = vec![PluginConfig {
            config: json!({
                "rules": [{ "event": "Stop", "prompt": "Check." }]
            }),
            ..plugin_entry("guard")
        }];
        let inline_resolved = super::resolve_effective_plugins_with_ctx(&inline_cfg, &no_files_ctx);
        assert_eq!(inline_resolved.len(), 1);
        assert_eq!(inline_resolved[0].command, vec![guard_bin_str]);
        assert_eq!(inline_resolved[0].timeout_ms, Some(0));
    }

    #[test]
    fn resolve_effective_plugins_applies_and_folds_startup_timeout_defaults() {
        fn by_name<'a>(entries: &'a [PluginConfig], name: &str) -> &'a PluginConfig {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("missing plugin `{name}`"))
        }

        let workdir = TempDir::new().expect("workdir");
        let exe_dir = TempDir::new().expect("exe dir");
        _ = write_executable(exe_dir.path(), "ox-plugin-compaction");
        _ = write_executable(exe_dir.path(), "ox-plugin-tools");
        _ = write_executable(exe_dir.path(), "ox-plugin-guard");
        _ = write_executable(exe_dir.path(), "ox-plugin-mcp");

        let project_ox = workdir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create .ox");
        std::fs::write(project_ox.join("guard.toml"), "rules = []\n").expect("write guard.toml");
        std::fs::write(project_ox.join("mcp.toml"), "[servers]\n").expect("write mcp.toml");

        let ctx = super::PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: TrustDecision::Allowed,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: None,
        };

        let defaults = super::resolve_effective_plugins_with_ctx(&[], &ctx);
        assert_eq!(by_name(&defaults, "mcp").timeout_ms, Some(0));
        assert_eq!(by_name(&defaults, "mcp").startup_timeout_ms, Some(0));
        for other in ["compaction", "tools", "guard"] {
            assert_eq!(by_name(&defaults, other).timeout_ms, Some(0), "{other}");
            assert_eq!(
                by_name(&defaults, other).startup_timeout_ms,
                None,
                "{other}"
            );
        }

        // Explicit [[plugins]].timeout_ms on mcp leaves startup_timeout_ms unset so it inherits.
        let explicit_timeout = vec![PluginConfig {
            timeout_ms: Some(45_000),
            ..plugin_entry("mcp")
        }];
        let resolved = super::resolve_effective_plugins_with_ctx(&explicit_timeout, &ctx);
        assert_eq!(by_name(&resolved, "mcp").timeout_ms, Some(45_000));
        assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, None);

        // Explicit [[plugins]].timeout_ms = 0 on mcp preserves startup_timeout_ms = Some(0).
        let explicit_unbounded_timeout = vec![PluginConfig {
            timeout_ms: Some(0),
            ..plugin_entry("mcp")
        }];
        let resolved = super::resolve_effective_plugins_with_ctx(&explicit_unbounded_timeout, &ctx);
        assert_eq!(by_name(&resolved, "mcp").timeout_ms, Some(0));
        assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, Some(0));

        // Explicit [[plugins]].startup_timeout_ms is preserved alongside default timeout_ms = 0.
        let explicit_startup = vec![PluginConfig {
            startup_timeout_ms: Some(90_000),
            ..plugin_entry("mcp")
        }];
        let resolved = super::resolve_effective_plugins_with_ctx(&explicit_startup, &ctx);
        assert_eq!(by_name(&resolved, "mcp").timeout_ms, Some(0));
        assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, Some(90_000));

        // Duplicate entries fold startup_timeout_ms with later non-None values winning.
        let folded_entries = vec![
            PluginConfig {
                startup_timeout_ms: Some(60_000),
                ..plugin_entry("mcp")
            },
            PluginConfig {
                env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
                ..plugin_entry("mcp")
            },
            PluginConfig {
                startup_timeout_ms: Some(120_000),
                ..plugin_entry("mcp")
            },
        ];
        let resolved = super::resolve_effective_plugins_with_ctx(&folded_entries, &ctx);
        assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, Some(120_000));
        assert_eq!(
            by_name(&resolved, "mcp").env.get("A").map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    async fn spawn_plugins_skips_disabled_entries_even_with_empty_command() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
        let disabled = vec![PluginConfig {
            enabled: Some(false),
            ..plugin_entry("disabled-plugin")
        }];
        let clients = spawn_plugins(&disabled, callback, None)
            .await
            .expect("disabled plugin should be skipped");
        assert!(clients.is_empty());
    }

    #[tokio::test]
    async fn spawn_plugins_reports_plugin_name_context_on_failure() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
        let bad = vec![plugin_entry("broken-plugin")];
        let err = spawn_plugins(&bad, callback, None)
            .await
            .expect_err("empty command should fail");
        assert!(
            err.to_string()
                .contains("failed to start plugin `broken-plugin`")
        );
    }

    #[tokio::test]
    async fn spawn_plugins_shuts_down_started_plugins_on_partial_failure() {
        let dir = TempDir::new().expect("create temp dir");
        let shutdown_marker = dir.path().join("first-plugin-shutdown");
        let callback = test_callback(dir.path());

        let plugins = vec![
            PluginConfig {
                command: mock_plugin_command("echo_shutdown", &[&shutdown_marker]),
                timeout_ms: Some(5_000),
                ..plugin_entry("healthy-first")
            },
            plugin_entry("broken-second"),
        ];

        let err = spawn_plugins(&plugins, callback, None)
            .await
            .expect_err("second plugin failure should abort spawn_plugins");
        assert!(
            err.to_string()
                .contains("failed to start plugin `broken-second`")
        );
        assert!(
            shutdown_marker.exists(),
            "first plugin must be shut down when a later plugin fails to start"
        );
    }

    #[tokio::test]
    async fn spawn_plugins_best_effort_isolates_failures_and_preserves_config_order() {
        let dir = TempDir::new().expect("create temp dir");
        let marker_a = dir.path().join("shutdown-a");
        let marker_c = dir.path().join("shutdown-c");
        let callback = test_callback(dir.path());

        let plugins = vec![
            PluginConfig {
                command: mock_plugin_command("echo_shutdown", &[&marker_a]),
                timeout_ms: Some(5_000),
                ..plugin_entry("first-healthy")
            },
            plugin_entry("middle-broken"),
            PluginConfig {
                enabled: Some(false),
                ..plugin_entry("skipped-disabled")
            },
            PluginConfig {
                command: mock_plugin_command("echo_shutdown", &[&marker_c]),
                timeout_ms: Some(5_000),
                ..plugin_entry("last-healthy")
            },
        ];

        let (clients, failed) = spawn_plugins_best_effort(&plugins, callback, None).await;
        assert_eq!(clients.len(), 2);
        assert_eq!(clients[0].0, "first-healthy");
        assert_eq!(clients[1].0, "last-healthy");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, "middle-broken");

        _ = clients[0].1.shutdown().await;
        assert!(marker_a.exists());
        assert!(!marker_c.exists());

        _ = clients[1].1.shutdown().await;
        assert!(marker_c.exists());
    }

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
                Arc::new(ox_core::skills::SkillRegistry::default())
            };

            let hooks = HookRunner::new(Vec::new());
            let resolver = Arc::new(ox_core::subagent::ConfigModelResolver::new(
                Arc::clone(&wire),
                None,
                ox_core::subagent::ResolvedModelTarget {
                    wire: Arc::clone(&wire),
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
                ox_core::catalog::ModelCatalog::default(),
            ));
            let (tools, _spawner) = build_tool_registry(
                &[],
                &skills,
                None,
                SubagentWiring {
                    wire: &wire,
                    wire_model: TEST_MODEL,
                    max_turns: None,
                    max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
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
                tools.get("invoke_subagent").is_some(),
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
        let make_resolver = || {
            Arc::new(ox_core::subagent::ConfigModelResolver::new(
                Arc::clone(&wire),
                None,
                ox_core::subagent::ResolvedModelTarget {
                    wire: Arc::clone(&wire),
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
                ox_core::catalog::ModelCatalog::default(),
            ))
        };

        let build_for_profile = |profile: &ox_core::config::AgentProfile, mailbox| {
            build_tool_registry(
                &[],
                &skills,
                Some(profile),
                SubagentWiring {
                    wire: &wire,
                    wire_model: TEST_MODEL,
                    max_turns: None,
                    max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
                    trusted: None,
                    hooks: &hooks,
                    model_resolver: make_resolver(),
                    profiles: Arc::new(BTreeMap::new()),
                    permission_handler: None,
                    session_mode: None,
                    mailbox,
                    session_store: None,
                    team: None,
                },
            )
        };

        let no_invoke_profile = ox_core::config::AgentProfile {
            tools: Some(vec!["load_skill".to_owned()]),
            read_only: true,
            ..ox_core::config::AgentProfile::default()
        };
        let (tools, _spawner) = build_for_profile(&no_invoke_profile, None);
        assert!(tools.get("load_skill").is_some());
        assert!(tools.get("invoke_subagent").is_none());

        let read_only_profile = ox_core::config::AgentProfile {
            tools: None,
            read_only: true,
            ..ox_core::config::AgentProfile::default()
        };
        let (tools, _spawner) = build_for_profile(
            &read_only_profile,
            Some(Arc::new(ox_core::mailbox::AgentMailbox::new())),
        );
        assert!(tools.get("load_skill").is_some());
        assert!(tools.get("list_peers").is_some());
        assert!(tools.get("invoke_subagent").is_none());
        assert!(tools.get("send_message").is_none());

        let with_invoke_profile = ox_core::config::AgentProfile {
            tools: Some(vec!["invoke_subagent".to_owned()]),
            ..ox_core::config::AgentProfile::default()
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

        let overlay = super::SessionToolOverlay {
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

        let (tools, _spawner) = super::build_tool_registry_with_overlay(
            &[Arc::clone(&workspace_plugin)],
            &skills,
            Some(&profile),
            Some(&overlay),
            SubagentWiring {
                wire: &wire,
                wire_model: TEST_MODEL,
                max_turns: None,
                max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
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

    #[tokio::test]
    async fn collect_plugin_prompt_sections_forwards_cwd_trust_and_falls_back_to_manifest() {
        let dir = TempDir::new().expect("create temp dir");
        let expected_cwd = dir.path().to_str().expect("utf8 temp dir").to_owned();
        let callback: Arc<dyn HostCallback> = test_callback(dir.path());

        let dyn_client = Arc::new(
            ScriptedPlugin::new(PluginManifest::new("dyn", "0.1.0"))
                .with_callback(Arc::clone(&callback))
                .on_request("prompt/sections", move |params| {
                    assert_eq!(
                        params.get("cwd").and_then(Value::as_str),
                        Some(expected_cwd.as_str())
                    );
                    let content = match params.get("trusted").and_then(Value::as_bool) {
                        Some(true) => "Dynamic plugin section",
                        Some(false) => "Untrusted dynamic plugin section",
                        None => panic!("expected trusted bool in prompt/sections params"),
                    };
                    ScriptedReply::Result(json!({
                        "sections": [{ "name": "dyn_sec", "content": content }],
                    }))
                })
                .connect()
                .await
                .expect("connect dyn plugin"),
        );

        let static_client = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                prompt_sections: vec![PromptSection::new(
                    "static_sec",
                    "Manifest fallback section",
                )],
                ..PluginManifest::new("static", "0.1.0")
            })
            .with_callback(callback)
            .connect()
            .await
            .expect("connect static plugin"),
        );

        let clients = vec![dyn_client, static_client];
        let untrusted_sections =
            collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Untrusted).await;
        assert_eq!(
            untrusted_sections,
            vec![
                PromptSection::new("dyn_sec", "Untrusted dynamic plugin section"),
                PromptSection::new("static_sec", "Manifest fallback section"),
            ]
        );

        let trusted_sections =
            collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Allowed).await;
        assert_eq!(
            trusted_sections,
            vec![
                PromptSection::new("dyn_sec", "Dynamic plugin section"),
                PromptSection::new("static_sec", "Manifest fallback section"),
            ]
        );

        shutdown_plugins(&clients).await;
    }

    #[test]
    fn build_system_prompt_gates_workspace_plugin_section_overrides_on_trust() {
        let dir = TempDir::new().expect("create temp dir");
        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("dyn_sec.md"), "Workspace override")
            .expect("write override");

        let sections = vec![
            PromptSection::new("dyn_sec", "Dynamic plugin section"),
            PromptSection::new("static_sec", "Manifest fallback section"),
        ];
        let skills = discover_skills(dir.path(), TrustDecision::Untrusted, None, &[]);
        let (untrusted_prompt, _, _) = build_system_prompt_and_refresher(SystemPromptInputs {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Untrusted,
            model: None,
            instruction_files: Vec::new(),
            explicit_system: None,
            skills: Arc::clone(&skills),
            plugin_sections: sections.clone(),
            prompt_dirs: Vec::new(),
        });
        let untrusted_prompt = untrusted_prompt.expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Dynamic plugin section"));
        assert!(untrusted_prompt.contains("Manifest fallback section"));
        assert!(!untrusted_prompt.contains("Workspace override"));

        let (trusted_prompt, _, _) = build_system_prompt_and_refresher(SystemPromptInputs {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            model: None,
            instruction_files: Vec::new(),
            explicit_system: None,
            skills,
            plugin_sections: sections,
            prompt_dirs: Vec::new(),
        });
        let trusted_prompt = trusted_prompt.expect("non-empty prompt");
        assert!(trusted_prompt.contains("Workspace override"));
        assert!(!trusted_prompt.contains("Dynamic plugin section"));
        assert!(trusted_prompt.contains("Manifest fallback section"));
    }

    #[test]
    fn inject_tools_sandbox_config_populates_tools_plugin_and_preserves_existing_keys() {
        let dir = TempDir::new().expect("tempdir");
        let ox_bin = Path::new("/usr/local/bin/ox");
        let enabled_cfg = super::SandboxConfig::default();
        let expected_spec =
            serde_json::to_value(enabled_cfg.resolve(dir.path())).expect("serialize expected spec");

        let mut plugins = vec![
            PluginConfig {
                config: json!({ "existing_key": "keep" }),
                ..plugin_entry("tools")
            },
            plugin_entry("memory"),
        ];
        super::inject_tools_sandbox_config(&mut plugins, &enabled_cfg, dir.path(), Some(ox_bin))
            .expect("inject with existing config");

        let tools_cfg = plugins[0].config.as_object().expect("tools config object");
        assert_eq!(tools_cfg.get("existing_key"), Some(&json!("keep")));
        assert_eq!(tools_cfg.get("ox_bin"), Some(&json!("/usr/local/bin/ox")));
        assert_eq!(tools_cfg.get("sandbox"), Some(&expected_spec));
        assert_eq!(plugins[1].config, Value::Null);

        let mut null_plugins = vec![plugin_entry("tools")];
        super::inject_tools_sandbox_config(&mut null_plugins, &enabled_cfg, dir.path(), None)
            .expect("inject into null config");
        let promoted_cfg = null_plugins[0]
            .config
            .as_object()
            .expect("promoted tools config object");
        assert_eq!(promoted_cfg.get("sandbox"), Some(&expected_spec));
        assert!(!promoted_cfg.contains_key("ox_bin"));

        let mut disabled_plugins = vec![plugin_entry("tools")];
        let disabled_cfg = super::SandboxConfig {
            enabled: false,
            ..super::SandboxConfig::default()
        };
        super::inject_tools_sandbox_config(
            &mut disabled_plugins,
            &disabled_cfg,
            dir.path(),
            Some(ox_bin),
        )
        .expect("skip when disabled");
        assert_eq!(disabled_plugins[0].config, Value::Null);
    }

    fn test_callback(workdir: &Path) -> Arc<WorkspaceHostCallback> {
        Arc::new(WorkspaceHostCallback::new(
            workdir.to_path_buf(),
            Arc::new(EmptyWire),
            TEST_MODEL.to_owned(),
            None,
            None,
        ))
    }

    struct EmptyWire;

    #[async_trait]
    impl Wire for EmptyWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            Ok(Box::pin(stream::empty()))
        }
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

    fn plugin_entry(name: &str) -> PluginConfig {
        PluginConfig {
            name: name.to_owned(),
            command: Vec::new(),
            enabled: None,
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        }
    }
}
