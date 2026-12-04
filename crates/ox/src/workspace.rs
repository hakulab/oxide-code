//! Workspace trust gating, skill discovery, system prompt assembly, and plugin / tool wiring.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use ox_core::agent::{Agent, AgentConfig, SystemPromptRefresher};
use ox_core::attachments::AttachmentResolver;
use ox_core::catalog::CatalogModel;
use ox_core::client::Wire;
use ox_core::config::AttachmentsConfig;
use ox_core::hooks::{HookConfig, HookInput, HookRunner, PermissionDecision};
use ox_core::memory::{MemoryConfig, MemoryStore};
use ox_core::plugin::{
    HOST_METHOD_LOG, HostAskPermissionResult, HostCallback, HostInvokeToolResult, HostLogLevel,
    HostLogParams, HostRequest, PluginClient, PluginConfig, PluginHint, PluginManager,
    PromptSectionsParams, RpcError, register_plugin_tools,
};
use ox_core::prompt::{PromptSection, SystemPromptBuilder};
use ox_core::skills::{LoadSkillTool, SkillRegistry};
use ox_core::subagent::{AgentSpawner, InvokeSubagentTool};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_core::trust::{TrustDecision, TrustStore};

use crate::WorkspaceArgs;
use crate::runtime::{
    ResolvedRuntime, build_wire, resolve_provider, resolve_provider_with_default, resolve_workdir,
};

pub(crate) struct WorkspaceHostCallback {
    workdir: RwLock<PathBuf>,
    hooks: OnceLock<HookRunner>,
    tools: RwLock<Option<Arc<ToolRegistry>>>,
    hint_tx: RwLock<Option<mpsc::UnboundedSender<(String, PluginHint)>>>,
}

impl WorkspaceHostCallback {
    pub(crate) fn new(workdir: PathBuf) -> Self {
        Self {
            workdir: RwLock::new(workdir),
            hooks: OnceLock::new(),
            tools: RwLock::new(None),
            hint_tx: RwLock::new(None),
        }
    }

    fn workdir(&self) -> PathBuf {
        self.workdir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_workdir(&self, workdir: PathBuf) {
        let mut guard = self.workdir.write().unwrap_or_else(PoisonError::into_inner);
        *guard = workdir;
    }

    pub(crate) fn set_hooks(&self, hooks: HookRunner) {
        _ = self.hooks.set(hooks);
    }

    pub(crate) fn set_tools(&self, tools: Arc<ToolRegistry>) {
        let mut guard = self.tools.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tools);
    }

    pub(crate) fn set_hint_sender(&self, tx: mpsc::UnboundedSender<(String, PluginHint)>) {
        let mut guard = self.hint_tx.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tx);
    }

    async fn handle_request_for(
        &self,
        plugin_name: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::Log(log_params)) => {
                emit_plugin_log(&log_params);
                Ok(json!({}))
            }

            Some(HostRequest::AskPermission(perm)) => {
                let outcome = if let Some(hooks) = self.hooks.get() {
                    let workdir = self.workdir();
                    let input = HookInput::permission_request(
                        &workdir,
                        perm.tool_name,
                        perm.arguments,
                        perm.reason,
                    );
                    hooks.evaluate_permission(&input).await
                } else {
                    None
                };
                let result = match outcome {
                    Some(outcome) => HostAskPermissionResult {
                        decision: outcome.decision,
                        reason: outcome.reason,
                    },

                    None => HostAskPermissionResult {
                        decision: PermissionDecision::Ask,
                        reason: None,
                    },
                };
                serde_json::to_value(result).map_err(|err| {
                    RpcError::new(
                        -32603,
                        format!("failed to serialize permission result: {err}"),
                    )
                })
            }

            Some(HostRequest::InvokeTool(invoke)) => {
                let tools = self
                    .tools
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let Some(tools) = tools else {
                    return Err(RpcError::new(-32603, "tool registry is not initialized"));
                };
                let Some(tool) = tools.get(&invoke.name) else {
                    return Err(RpcError::invalid_params(format!(
                        "tool not found: {}",
                        invoke.name
                    )));
                };
                let ctx = ToolContext::new(self.workdir());
                let result = match tool.execute(&ctx, invoke.arguments).await {
                    Ok(output) => HostInvokeToolResult {
                        content: output.content,
                        is_error: output.is_error,
                    },

                    Err(err) => HostInvokeToolResult {
                        content: err.to_string(),
                        is_error: true,
                    },
                };
                serde_json::to_value(result).map_err(|err| {
                    RpcError::new(-32603, format!("failed to serialize tool result: {err}"))
                })
            }

            Some(HostRequest::EmitHint(hint)) => {
                if hint.id.trim().is_empty()
                    || hint.id.chars().any(char::is_control)
                    || ox_tui::sanitize_plugin_hint_text(&hint.text).is_none()
                {
                    return Ok(json!({ "accepted": false, "reason": "invalid hint" }));
                }
                let sender = self
                    .hint_tx
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if let Some(tx) = sender
                    && tx.send((plugin_name.to_owned(), hint)).is_ok()
                {
                    Ok(json!({ "accepted": true }))
                } else {
                    Ok(json!({ "accepted": false, "reason": "tui hint channel unavailable" }))
                }
            }

            Some(HostRequest::Complete(_)) | None => Err(RpcError::method_not_found(method)),
        }
    }
}

struct ScopedHostCallback {
    plugin_name: String,
    inner: Arc<WorkspaceHostCallback>,
}

#[async_trait]
impl HostCallback for ScopedHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.inner
            .handle_request_for(&self.plugin_name, method, params)
            .await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        self.inner.handle_notification(method, params).await;
    }
}

fn emit_plugin_log(params: &HostLogParams) {
    let target = params.target.as_deref().unwrap_or("plugin");
    match params.level {
        HostLogLevel::Trace => tracing::trace!(target, message = %params.message, "plugin log"),
        HostLogLevel::Debug => tracing::debug!(target, message = %params.message, "plugin log"),
        HostLogLevel::Info => tracing::info!(target, message = %params.message, "plugin log"),
        HostLogLevel::Warn => tracing::warn!(target, message = %params.message, "plugin log"),
        HostLogLevel::Error => tracing::error!(target, message = %params.message, "plugin log"),
    }
}

#[async_trait]
impl HostCallback for WorkspaceHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.handle_request_for("plugin", method, params).await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        if method == HOST_METHOD_LOG
            && let Ok(log_params) = serde_json::from_value::<HostLogParams>(params)
        {
            emit_plugin_log(&log_params);
        }
    }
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

pub(crate) fn make_system_refresher(
    explicit_system: Option<String>,
    workdir: PathBuf,
    memory_cfg: MemoryConfig,
    skills: Arc<SkillRegistry>,
    plugin_sections: Vec<PromptSection>,
    trust: TrustDecision,
) -> SystemPromptRefresher {
    Arc::new(move || {
        build_system_prompt(
            explicit_system.as_deref(),
            &workdir,
            &memory_cfg,
            &skills,
            &plugin_sections,
            trust,
        )
        .ok()
        .flatten()
    })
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

pub(crate) fn build_tool_registry(
    plugins: &[Arc<PluginClient>],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: &HookRunner,
) -> Arc<ToolRegistry> {
    let mut base_registry = ToolRegistry::with_defaults();
    for client in plugins {
        register_plugin_tools(&mut base_registry, client);
    }

    if !skills.is_empty() {
        base_registry.register(Arc::new(LoadSkillTool::new(Arc::clone(skills))));
    }

    let base_tools = Arc::new(base_registry);
    let spawner = AgentSpawner::new(Arc::clone(wire), Arc::clone(&base_tools), wire_model)
        .with_max_turns(max_turns)
        .with_hooks(hooks.clone());

    let mut root_registry = ToolRegistry::new();
    for spec in base_tools.specs() {
        if let Some(tool) = base_tools.get(&spec.name) {
            root_registry.register(tool);
        }
    }
    root_registry.register(Arc::new(InvokeSubagentTool::new(spawner)));

    Arc::new(root_registry)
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

#[expect(
    clippy::too_many_arguments,
    reason = "workspace bootstrap wires plugins, skills, wire, hooks, and state DB together"
)]
pub(crate) async fn build_tools_and_plugins(
    workdir: &Path,
    plugins: &[PluginConfig],
    skills: &Arc<SkillRegistry>,
    wire: &Arc<dyn Wire>,
    wire_model: &str,
    max_turns: usize,
    hooks: Vec<HookConfig>,
    state_db_path: Option<&Path>,
    hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
) -> Result<(Arc<ToolRegistry>, HookRunner, Vec<Arc<PluginClient>>)> {
    let (callback, hook_runner, clients) =
        spawn_plugins_and_hooks(workdir, plugins, hooks, state_db_path).await?;
    if let Some(tx) = hint_tx {
        callback.set_hint_sender(tx);
    }
    let tools = build_tool_registry(&clients, skills, wire, wire_model, max_turns, &hook_runner);
    callback.set_tools(Arc::clone(&tools));
    Ok((tools, hook_runner, clients))
}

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
        let runtime = match options.default_config {
            DefaultConfigResolution::Standard => resolve_provider(lookup).await?,
            DefaultConfigResolution::WithDefault(default_config_path) => {
                lookup.default_config_path = default_config_path;
                resolve_provider_with_default(lookup).await?
            }
        };
        let wire = build_wire(runtime.provider.clone())?;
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

    let explicit_system = agent_cfg.system.clone();
    agent_cfg.system = build_system_prompt(
        explicit_system.as_deref(),
        &workdir,
        &memory_cfg,
        &skills,
        &plugin_sections,
        trust,
    )?;
    let system_refresher = make_system_refresher(
        explicit_system,
        workdir.clone(),
        memory_cfg,
        Arc::clone(&skills),
        plugin_sections,
        trust,
    );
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

    let (tools, hook_runner, plugin_clients) = build_tools_and_plugins(
        &workdir,
        &plugins,
        &skills,
        &wire,
        &agent_cfg.model,
        agent_cfg.max_turns,
        hooks,
        state_db_path.as_deref(),
        hint_tx,
    )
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
        "Trust workspace {} to load project-local skills and prompt overrides? [y/N] ",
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

pub(crate) fn discover_skills(workdir: &Path, trust: TrustDecision) -> Arc<SkillRegistry> {
    let roots = match trust {
        TrustDecision::Allowed => SkillRegistry::default_roots(workdir),
        TrustDecision::Untrusted => SkillRegistry::default_roots(workdir)
            .into_iter()
            .filter(|root| !root.starts_with(workdir))
            .collect(),
    };
    Arc::new(SkillRegistry::discover(&roots))
}

pub(crate) fn build_system_prompt(
    explicit_system: Option<&str>,
    workdir: &Path,
    memory_cfg: &MemoryConfig,
    skills: &SkillRegistry,
    plugin_sections: &[PromptSection],
    trust: TrustDecision,
) -> Result<Option<String>> {
    let mut builder = SystemPromptBuilder::new();

    if let Some(instructions) = explicit_system
        && !instructions.trim().is_empty()
    {
        builder = builder.with_section("instructions", instructions);
    }

    if let Ok(store) = MemoryStore::resolve(workdir, memory_cfg)
        && (trust == TrustDecision::Allowed || !store.dir().starts_with(workdir))
        && let Some(memory) = store.prompt_section()
    {
        builder = builder.with_section("memory", memory);
    }

    if let Some(skill_index) = skills.prompt_index() {
        builder = builder.with_section("skills", skill_index);
    }

    builder.extend_sections(plugin_sections.iter().cloned());

    if trust == TrustDecision::Allowed {
        builder.apply_overrides_from_dir(workdir.join(".ox").join("prompts"))?;
    }

    let rendered = builder.render();
    if rendered.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rendered))
    }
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
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use ox_core::memory::MemoryConfig;
    use ox_core::message::ToolSpec;
    use ox_core::plugin::{
        HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LOG,
        HostAskPermissionResult, HostCallback, HostInvokeToolResult, PluginConfig, PluginManifest,
        RPC_INVALID_PARAMS, RPC_METHOD_NOT_FOUND,
    };
    use ox_core::prompt::PromptSection;
    use ox_core::test_support::{ScriptedPlugin, ScriptedReply};
    use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
    use ox_core::trust::{TrustDecision, TrustStore};

    use super::{
        WorkspaceHostCallback, build_system_prompt, build_tools_and_plugins,
        collect_plugin_prompt_sections, discover_skills, resolve_workspace_trust_in_store,
        shutdown_plugins, spawn_plugins,
    };

    struct EmptyWire;

    #[async_trait]
    impl Wire for EmptyWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            Ok(Box::pin(stream::empty()))
        }
    }

    #[test]
    fn build_system_prompt_assembles_instructions_memory_skills_and_trust_gated_overrides() {
        let dir = TempDir::new().expect("create temp workspace");
        let memory_dir = dir.path().join(".ox").join("memory");
        std::fs::create_dir_all(&memory_dir).expect("create memory dir");
        std::fs::write(memory_dir.join("MEMORY.md"), "- Remember clippy rules\n")
            .expect("write MEMORY.md");

        let skill_dir = dir.path().join(".ox").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: demo
                description: Demo skill
                ---
                Use demo instructions.
            "},
        )
        .expect("write SKILL.md");

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("instructions.md"), "Overridden base")
            .expect("write prompt override");

        let memory_cfg = MemoryConfig {
            mode: ox_core::memory::MemoryMode::Local,
            dir: None,
        };

        let trusted_skills = discover_skills(dir.path(), TrustDecision::Allowed);
        assert!(trusted_skills.get("demo").is_some());
        let trusted_prompt = build_system_prompt(
            Some("Base instructions"),
            dir.path(),
            &memory_cfg,
            &trusted_skills,
            &[],
            TrustDecision::Allowed,
        )
        .expect("build trusted system prompt")
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains("Overridden base"));
        assert!(!trusted_prompt.contains("Base instructions"));
        assert!(trusted_prompt.contains("Remember clippy rules"));
        assert!(trusted_prompt.contains("- demo: Demo skill"));

        let untrusted_skills = discover_skills(dir.path(), TrustDecision::Untrusted);
        assert!(untrusted_skills.get("demo").is_none());
        let untrusted_prompt = build_system_prompt(
            Some("Base instructions"),
            dir.path(),
            &memory_cfg,
            &untrusted_skills,
            &[],
            TrustDecision::Untrusted,
        )
        .expect("build untrusted system prompt")
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Base instructions"));
        assert!(!untrusted_prompt.contains("Overridden base"));
        assert!(!untrusted_prompt.contains("Remember clippy rules"));
    }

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

        let reloaded = TrustStore::load(&trust_file).expect("reload trust store");
        assert!(reloaded.is_trusted(dir.path()).expect("persisted trust"));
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
        let (tools, _hooks, plugins) = build_tools_and_plugins(
            dir.path(),
            &[],
            &skills,
            &wire,
            "gemini-4-hydrogen",
            DEFAULT_MAX_TURNS,
            Vec::new(),
            None,
            None,
        )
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

        let (tools, _hooks, plugins) = build_tools_and_plugins(
            dir.path(),
            &[],
            &empty_skills,
            &wire,
            "gemini-4-hydrogen",
            DEFAULT_MAX_TURNS,
            Vec::new(),
            None,
            None,
        )
        .await
        .expect("build tools");

        assert!(plugins.is_empty());
        assert!(tools.get("invoke_subagent").is_some());
        assert!(tools.get("load_skill").is_none());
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

    #[tokio::test]
    async fn workspace_host_callback_handles_log_requests_and_notifications() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

        for level in ["trace", "debug", "info", "warn", "error"] {
            let result = callback
                .handle_request(
                    HOST_METHOD_LOG,
                    json!({
                        "level": level,
                        "target": "test-plugin",
                        "message": format!("msg-{level}"),
                    }),
                )
                .await
                .expect("host/log request should succeed");
            assert_eq!(result, json!({}));
        }

        callback
            .handle_notification(
                HOST_METHOD_LOG,
                json!({
                    "level": "info",
                    "message": "notification message",
                }),
            )
            .await;
        callback
            .handle_notification(HOST_METHOD_LOG, json!({ "level": "invalid" }))
            .await;
        callback.handle_notification("host/other", json!({})).await;

        let err = callback
            .handle_request(HOST_METHOD_LOG, json!({ "level": "bogus", "message": "x" }))
            .await
            .expect_err("malformed host/log params should fail");
        assert_eq!(err.code, RPC_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn workspace_host_callback_delegates_ask_permission_to_hooks() {
        let dir = TempDir::new().expect("create temp dir");

        let unset = WorkspaceHostCallback::new(dir.path().to_path_buf());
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
        assert_eq!(unset_res.reason, None);

        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());
        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PermissionRequest,
                matcher: Some("allow_tool".into()),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"approved"}}\n'"#
                        .into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::PermissionRequest,
                matcher: Some("deny_tool".into()),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}\n'"#
                        .into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
        ]);
        callback.set_hooks(hooks);

        let allow_val = callback
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "allow_tool",
                    "arguments": {},
                }),
            )
            .await
            .expect("allow hook should succeed");
        let allow_res: HostAskPermissionResult =
            serde_json::from_value(allow_val).expect("deserialize allow result");
        assert_eq!(allow_res.decision, PermissionDecision::Allow);
        assert_eq!(allow_res.reason.as_deref(), Some("approved"));

        let deny_val = callback
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "deny_tool",
                    "arguments": {},
                    "reason": "needs access",
                }),
            )
            .await
            .expect("deny hook should succeed");
        let deny_res: HostAskPermissionResult =
            serde_json::from_value(deny_val).expect("deserialize deny result");
        assert_eq!(deny_res.decision, PermissionDecision::Deny);
        assert_eq!(deny_res.reason.as_deref(), Some("blocked by policy"));

        let nomatch_val = callback
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "other_tool",
                    "arguments": {},
                }),
            )
            .await
            .expect("unmatched tool should default to ask");
        let nomatch_res: HostAskPermissionResult =
            serde_json::from_value(nomatch_val).expect("deserialize ask result");
        assert_eq!(nomatch_res.decision, PermissionDecision::Ask);
        assert_eq!(nomatch_res.reason, None);
    }

    #[tokio::test]
    async fn workspace_host_callback_invokes_tools_and_rejects_unknown_methods() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

        let uninit_err = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": {} }),
            )
            .await
            .expect_err("uninitialized tool registry should fail");
        assert_eq!(uninit_err.code, -32603);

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

        let missing_err = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "missing_tool", "arguments": {} }),
            )
            .await
            .expect_err("unknown tool should return invalid params");
        assert_eq!(missing_err.code, RPC_INVALID_PARAMS);

        let complete_err = callback
            .handle_request(HOST_METHOD_COMPLETE, json!({ "prompt": "hi" }))
            .await
            .expect_err("host/complete should return method not found");
        assert_eq!(complete_err.code, RPC_METHOD_NOT_FOUND);

        let unknown_err = callback
            .handle_request("host/does_not_exist", json!({}))
            .await
            .expect_err("unknown method should return method not found");
        assert_eq!(unknown_err.code, RPC_METHOD_NOT_FOUND);

        let bad_params_err = callback
            .handle_request(HOST_METHOD_INVOKE_TOOL, json!({ "wrong": 123 }))
            .await
            .expect_err("malformed params should return invalid params");
        assert_eq!(bad_params_err.code, RPC_INVALID_PARAMS);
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
        let untrusted_prompt = build_system_prompt(
            None,
            dir.path(),
            &MemoryConfig::default(),
            &skills,
            &sections,
            TrustDecision::Untrusted,
        )
        .expect("build untrusted prompt")
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Dynamic plugin section"));
        assert!(untrusted_prompt.contains("Manifest fallback section"));
        assert!(!untrusted_prompt.contains("Workspace override"));

        let trusted_prompt = build_system_prompt(
            None,
            dir.path(),
            &MemoryConfig::default(),
            &skills,
            &sections,
            TrustDecision::Allowed,
        )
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

    #[tokio::test]
    async fn workspace_host_callback_set_tools_replaces_earlier_registry() {
        let dir = TempDir::new().expect("create temp workspace");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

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
        assert_eq!(reply["is_error"], false);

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
        assert_eq!(reply["is_error"], false);
    }

    #[tokio::test]
    async fn scoped_host_callback_forwards_and_rejects_emit_hint() {
        let dir = TempDir::new().expect("create temp workspace");
        let inner = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let scoped = super::ScopedHostCallback {
            plugin_name: "git-helper".to_owned(),
            inner: Arc::clone(&inner),
        };

        // Without a TUI hint channel, valid hints are rejected cleanly.
        let unavailable = scoped
            .handle_request(
                ox_core::plugin::HOST_METHOD_EMIT_HINT,
                json!({ "id": "diff", "text": "Run /diff", "priority": 10 }),
            )
            .await
            .expect("emit_hint without channel");
        assert_eq!(unavailable["accepted"], false);
        assert_eq!(unavailable["reason"], "tui hint channel unavailable");

        // Attach a hint channel and verify invalid hints are rejected before sending.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.set_hint_sender(tx);

        let empty_id = scoped
            .handle_request(
                ox_core::plugin::HOST_METHOD_EMIT_HINT,
                json!({ "id": "  ", "text": "Run /diff" }),
            )
            .await
            .expect("emit_hint empty id");
        assert_eq!(empty_id["accepted"], false);
        assert_eq!(empty_id["reason"], "invalid hint");

        let empty_text = scoped
            .handle_request(
                ox_core::plugin::HOST_METHOD_EMIT_HINT,
                json!({ "id": "diff", "text": "   \n\t " }),
            )
            .await
            .expect("emit_hint empty text");
        assert_eq!(empty_text["accepted"], false);
        assert_eq!(empty_text["reason"], "invalid hint");

        let control_id = scoped
            .handle_request(
                ox_core::plugin::HOST_METHOD_EMIT_HINT,
                json!({ "id": "bad\nid", "text": "Run /diff" }),
            )
            .await
            .expect("emit_hint control id");
        assert_eq!(control_id["accepted"], false);
        assert_eq!(control_id["reason"], "invalid hint");

        let ansi_only_text = scoped
            .handle_request(
                ox_core::plugin::HOST_METHOD_EMIT_HINT,
                json!({ "id": "diff", "text": "\x1b[31m\x1b[0m" }),
            )
            .await
            .expect("emit_hint ansi-only text");
        assert_eq!(ansi_only_text["accepted"], false);
        assert_eq!(ansi_only_text["reason"], "invalid hint");
        assert!(rx.try_recv().is_err());

        // Valid hint is forwarded with the scoped plugin name.
        let accepted = scoped
            .handle_request(
                ox_core::plugin::HOST_METHOD_EMIT_HINT,
                json!({ "id": "diff", "text": "Run /diff", "priority": 15 }),
            )
            .await
            .expect("emit_hint valid");
        assert_eq!(accepted["accepted"], true);

        let (plugin_name, hint) = rx.try_recv().expect("forwarded hint");
        assert_eq!(plugin_name, "git-helper");
        assert_eq!(hint.id, "diff");
        assert_eq!(hint.text, "Run /diff");
        assert_eq!(hint.priority, 15);
    }
}
