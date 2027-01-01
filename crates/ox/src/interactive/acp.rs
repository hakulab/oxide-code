//! ACP stdio server entrypoint and per-session factory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use ox_acp::{
    AcpConfig, AcpMcpServer, AcpSession, AcpSessionRequest, SessionFactory, SessionHost,
    SessionHostConfig,
};
use ox_core::agent::{Agent, AgentConfig, CancellationToken, PermissionHandler, steering_channel};
use ox_core::catalog::{CatalogModel, ModelCatalog};
use ox_core::client::ReasoningEffort;
use ox_core::config::AgentProfile;
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginClient, PluginConfig};
use ox_core::prompt::PromptSection;
use ox_core::session::SessionStore;
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{
    AgentSpawner, ConfigModelResolver, ModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle,
};
use ox_core::tools::ToolRegistry;
use ox_core::trust::TrustDecision;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::WorkspaceDoctorRunner;
use crate::doctor::DoctorArgs;
use crate::runtime::{
    load_session_model_catalog, resolve_default_config_path, resolve_reasoning_effort,
    resolve_workdir,
};
use crate::sessions::open_shared_session_store;
use crate::workspace::{
    AcpSessionPluginRefresher, AcpSessionPluginRefresherInputs, BuildAgentInputs, GlobalPluginMode,
    PooledWorkspacePlugins, ResolveWorkspaceOptions, SessionCallbackSet, SessionContextUpdate,
    SessionPluginLease, SessionToolOverlay, SubagentWiring, WorkspacePlugins, WorkspaceRuntime,
    build_attachment_resolver, build_tool_registry_with_overlay,
    collect_plugin_prompt_sections_by_plugin, discover_skills, flatten_plugin_prompt_sections,
    resolve_initial_session_mode, resolve_official_plugin_binary, resolve_session_trust,
    spawn_single_plugin,
};
use crate::{AcpArgs, WorkspaceArgs};

pub(crate) async fn run_acp(acp: AcpArgs, config_from_cli: bool) -> Result<()> {
    if let Some(target) =
        crate::daemon::resolve_daemon_client_target(crate::daemon::DaemonClientTargetRequest {
            flags: &acp.daemon,
            detach: false,
            workspace: &acp.workspace,
            storage: &acp.session,
            config_from_cli,
            mode: crate::daemon::DaemonOverrideMode::AcpBridge,
        })
        .await?
    {
        return crate::daemon::run_acp_daemon_bridge(&target.socket_path).await;
    }

    run_standalone_acp(acp).await
}

async fn run_standalone_acp(acp: AcpArgs) -> Result<()> {
    let ws = WorkspaceRuntime::resolve(
        &acp.workspace,
        resolve_default_config_path(),
        ResolveWorkspaceOptions {
            clear_reasoning_effort: true,
            ..ResolveWorkspaceOptions::default()
        },
    )
    .await?;

    let acp_config = AcpConfig::from_table(&ws.runtime.acp)?;
    let session_db = acp.session.session_db;
    let session_store = open_shared_session_store(!acp.session.no_session, session_db.clone())?;
    let (plugin_lifecycle_tx, plugin_lifecycle_rx) = mpsc::unbounded_channel();

    // Start process-global plugins once while pooling workspace-scoped plugins per `(cwd, trust)`.
    let pooled_plugins = Arc::new(PooledWorkspacePlugins::new(
        &ws,
        GlobalPluginMode::StandaloneAcp,
        plugin_lifecycle_tx,
    ));

    let attachment_max_bytes = ws.runtime.extensions.attachments.max_bytes;
    let startup_workdir = ws.workdir.clone();
    let startup_trust = ws.trust;
    let startup_session_mode = ws.runtime.extensions.session_mode;
    let factory = Arc::new(StandaloneAcpSessionFactory {
        base_ws: ws,
        workspace_args: acp.workspace.clone(),
        pooled_plugins: Arc::clone(&pooled_plugins),
        session_store: session_store.clone(),
        session_db,
        explicit_config: acp.workspace.provider.config,
        explicit_system: acp.workspace.provider.system,
        cli_reasoning_effort: acp.workspace.provider.reasoning_effort,
        cli_mode: acp.workspace.mode,
        max_turns: acp.workspace.max_turns,
        trust_flag: acp.workspace.trust,
    });

    let mut host_config = SessionHostConfig::stdio(attachment_max_bytes);
    host_config.proxy_client_capabilities = acp_config.proxy_client_capabilities;
    host_config.session_store = session_store.clone();
    host_config.plugin_lifecycle_rx = Some(plugin_lifecycle_rx);
    let host = SessionHost::new(host_config, Arc::clone(&factory) as Arc<dyn SessionFactory>);
    pooled_plugins.attach_session_host(&host);
    if let Err(err) = pooled_plugins.start_global_plugins(&factory.base_ws).await {
        host.shutdown_all().await;
        pooled_plugins.shutdown().await;
        return Err(err);
    }

    let drain_shutdown = CancellationToken::new();
    let drain_task = pooled_plugins.spawn_drain_task(drain_shutdown.clone());

    // Pre-warm the startup workspace so same-cwd sessions avoid extra spawns and `--mode auto`
    // fails fast when no classifier plugin is available.
    let startup_lease = match factory
        .pooled_plugins
        .acquire_session_plugins_for_workdir(&factory.base_ws, &startup_workdir, startup_trust)
        .await
    {
        Ok(lease) => lease,
        Err(err) => {
            host.shutdown_all().await;
            shutdown_standalone_acp(&pooled_plugins, drain_shutdown, drain_task).await;
            return Err(err);
        }
    };
    if let Err(err) = resolve_initial_session_mode(
        acp.workspace.mode,
        startup_session_mode,
        Some(
            startup_lease
                .plugins
                .hook_runner
                .has_permission_classifier(),
        ),
    ) {
        drop(startup_lease);
        host.shutdown_all().await;
        shutdown_standalone_acp(&pooled_plugins, drain_shutdown, drain_task).await;
        return Err(err);
    }

    let result = host
        .serve_connection(tokio::io::stdin(), tokio::io::stdout(), None)
        .await;
    host.shutdown_all().await;

    drop(startup_lease);
    shutdown_standalone_acp(&pooled_plugins, drain_shutdown, drain_task).await;
    result
}

async fn shutdown_standalone_acp(
    pooled_plugins: &PooledWorkspacePlugins,
    drain_shutdown: CancellationToken,
    drain_task: tokio::task::JoinHandle<()>,
) {
    drain_shutdown.cancel();
    _ = drain_task.await;
    pooled_plugins.shutdown().await;
}

struct StandaloneAcpSessionFactory {
    base_ws: WorkspaceRuntime,
    workspace_args: WorkspaceArgs,
    pooled_plugins: Arc<PooledWorkspacePlugins>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_db: Option<PathBuf>,
    explicit_config: Option<PathBuf>,
    explicit_system: Option<String>,
    cli_reasoning_effort: Option<ReasoningEffort>,
    cli_mode: Option<SessionMode>,
    max_turns: Option<usize>,
    trust_flag: bool,
}

#[async_trait]
impl SessionFactory for StandaloneAcpSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        self.create_standalone_session(req).await
    }
}

impl StandaloneAcpSessionFactory {
    async fn create_standalone_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        let workdir = match req.cwd.as_ref() {
            Some(dir) => resolve_workdir(Some(dir.clone()))?,
            None => self.base_ws.workdir.clone(),
        };
        let resolved_ws = if req.untrusted || workdir != self.base_ws.workdir {
            let mut ws_args = self.workspace_args.clone();
            ws_args.cwd = Some(workdir.clone());
            Some(
                WorkspaceRuntime::resolve(
                    &ws_args,
                    resolve_default_config_path(),
                    ResolveWorkspaceOptions {
                        clear_reasoning_effort: true,
                        bundled_package_dirs: None,
                        force_untrusted: req.untrusted,
                    },
                )
                .await?,
            )
        } else {
            None
        };
        let session_ws = resolved_ws.as_ref().unwrap_or(&self.base_ws);
        let trust = resolve_session_trust(&workdir, self.trust_flag, req.untrusted);
        let leased = self
            .pooled_plugins
            .acquire_session_plugins_for_workdir(session_ws, &workdir, trust)
            .await?;
        let SessionPluginLease {
            plugins,
            host_callbacks,
            lease,
        } = leased;

        let options = AcpSessionOptions {
            session_store: self.session_store.as_ref(),
            session_db: self.session_db.as_deref(),
            explicit_config: self.explicit_config.as_deref(),
            explicit_system: self.explicit_system.as_deref(),
            cli_reasoning_effort: self.cli_reasoning_effort,
            cli_mode: self.cli_mode,
            max_turns: self.max_turns,
            trust_flag: self.trust_flag,
        };
        let session =
            create_session_for_workspace(session_ws, &plugins, options, req, host_callbacks)
                .await?;
        Ok(session.with_on_shutdown(move || async move {
            drop(lease);
        }))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AcpSessionOptions<'a> {
    pub(crate) session_store: Option<&'a Arc<Mutex<SessionStore>>>,
    pub(crate) session_db: Option<&'a Path>,
    pub(crate) explicit_config: Option<&'a Path>,
    pub(crate) explicit_system: Option<&'a str>,
    pub(crate) cli_reasoning_effort: Option<ReasoningEffort>,
    pub(crate) cli_mode: Option<SessionMode>,
    pub(crate) max_turns: Option<usize>,
    pub(crate) trust_flag: bool,
}

#[cfg(test)]
pub(crate) struct AcpSessionFactory {
    pub(crate) ws: WorkspaceRuntime,
    pub(crate) plugins: WorkspacePlugins,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) session_db: Option<PathBuf>,
    pub(crate) explicit_config: Option<PathBuf>,
    pub(crate) explicit_system: Option<String>,
    pub(crate) cli_reasoning_effort: Option<ReasoningEffort>,
    pub(crate) cli_mode: Option<SessionMode>,
    pub(crate) max_turns: Option<usize>,
    pub(crate) trust_flag: bool,
}

struct SessionAssembly {
    workdir: PathBuf,
    trust: TrustDecision,
    skills: Arc<SkillRegistry>,
    profiles: Arc<BTreeMap<String, AgentProfile>>,
    session_mode: Arc<RwLock<SessionMode>>,
    max_parallel_tool_calls: Arc<AtomicUsize>,
    permission_handler: Arc<dyn PermissionHandler>,
    subagent_permission_handler: Arc<dyn PermissionHandler>,
    model_resolver: Arc<dyn ModelResolver>,
    mailbox: Arc<AgentMailbox>,
    team: Arc<TeamHandle>,
}

impl SessionAssembly {
    fn is_trusted(&self) -> bool {
        self.trust == TrustDecision::Allowed
    }
}

struct WrapSessionInputs {
    agent: Agent,
    config_model_resolver: Arc<ConfigModelResolver>,
    session_context: SessionContextUpdate,
    permission_handler: Arc<dyn PermissionHandler>,
    plugin_refresher: AcpSessionPluginRefresher,
    team: Arc<TeamHandle>,
    team_event_rx: mpsc::UnboundedReceiver<TeamEvent>,
    session_mcp_client: Option<Arc<PluginClient>>,
    is_trusted: bool,
    session_id: String,
    host_callbacks: SessionCallbackSet,
}

#[cfg(test)]
impl AcpSessionFactory {
    pub(crate) async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        self.create_session_with_callbacks(
            req,
            SessionCallbackSet::single(Arc::clone(&self.plugins.host_callback)),
        )
        .await
    }

    pub(crate) async fn create_session_with_callbacks(
        &self,
        req: AcpSessionRequest,
        host_callbacks: SessionCallbackSet,
    ) -> Result<AcpSession> {
        create_session_for_workspace(
            &self.ws,
            &self.plugins,
            AcpSessionOptions {
                session_store: self.session_store.as_ref(),
                session_db: self.session_db.as_deref(),
                explicit_config: self.explicit_config.as_deref(),
                explicit_system: self.explicit_system.as_deref(),
                cli_reasoning_effort: self.cli_reasoning_effort,
                cli_mode: self.cli_mode,
                max_turns: self.max_turns,
                trust_flag: self.trust_flag,
            },
            req,
            host_callbacks,
        )
        .await
    }
}

pub(crate) async fn create_session_for_workspace(
    ws: &WorkspaceRuntime,
    plugins: &WorkspacePlugins,
    options: AcpSessionOptions<'_>,
    req: AcpSessionRequest,
    host_callbacks: SessionCallbackSet,
) -> Result<AcpSession> {
    let builder = AcpSessionBuilder {
        ws,
        plugins,
        options,
    };
    builder
        .create_session_with_callbacks(req, host_callbacks)
        .await
}

struct AcpSessionBuilder<'a> {
    ws: &'a WorkspaceRuntime,
    plugins: &'a WorkspacePlugins,
    options: AcpSessionOptions<'a>,
}

impl AcpSessionBuilder<'_> {
    async fn create_session_with_callbacks(
        &self,
        req: AcpSessionRequest,
        host_callbacks: SessionCallbackSet,
    ) -> Result<AcpSession> {
        let workdir = req
            .cwd
            .map_or_else(|| Ok(self.ws.workdir.clone()), |d| resolve_workdir(Some(d)))?;
        let trust = resolve_session_trust(&workdir, self.options.trust_flag, req.untrusted);
        let project_root = (trust == TrustDecision::Allowed).then_some(workdir.as_path());

        let skills = discover_skills(
            &workdir,
            trust,
            self.ws.runtime.extensions.user_skills_dir.as_deref(),
            &self.ws.runtime.extensions.package_skill_dirs,
        );
        let profiles = Arc::new(self.ws.runtime.subagent.profiles_for_workdir(project_root));

        let catalog = load_session_model_catalog(project_root, &self.ws.runtime.subagent.models)?;
        let reasoning_effort = self.resolve_session_reasoning_effort(&catalog);
        let default_target = self.resolve_session_default_target(&catalog, reasoning_effort);
        let config_model_resolver = self.ws.runtime.build_config_model_resolver_with_profiles(
            Arc::clone(&self.ws.wire),
            default_target.clone(),
            (*profiles).clone(),
            catalog,
        );
        let model_resolver: Arc<dyn ModelResolver> = config_model_resolver.clone();

        let default_mode = self.resolve_session_mode()?;
        let session_mode = Arc::new(RwLock::new(default_mode));

        let agent_cfg =
            self.build_session_agent_config(&default_target, reasoning_effort, default_mode);

        let prompt_sections_by_plugin =
            collect_plugin_prompt_sections_by_plugin(&self.plugins.clients, &workdir, trust).await;
        let prompt_sections =
            flatten_plugin_prompt_sections(&self.plugins.clients, &prompt_sections_by_plugin);
        let (mailbox, team, team_event_rx) = self.build_session_team();
        let session_overlay = self
            .build_session_overlay(
                &workdir,
                req.mcp_servers,
                req.tool_overrides,
                req.elicitation_handler,
                Some(req.capability_router),
                req.read_only,
            )
            .await?;
        let session_mcp_client = session_overlay.session_mcp_client.clone();
        let assembly = SessionAssembly {
            workdir,
            trust,
            skills,
            profiles,
            session_mode,
            max_parallel_tool_calls: Agent::new_max_parallel_tool_calls_handle(
                agent_cfg.max_parallel_tool_calls,
            ),
            permission_handler: req.permission_handler,
            subagent_permission_handler: req.subagent_permission_handler,
            model_resolver,
            mailbox,
            team,
        };
        let is_trusted = assembly.is_trusted();

        let (tools, session_context) =
            self.build_session_tools(&assembly, &agent_cfg, &session_overlay);
        let agent = self.build_session_agent(
            &assembly,
            agent_cfg,
            tools,
            prompt_sections,
            default_target.catalog_model,
        );

        let plugin_refresher = self.build_session_plugin_refresher(
            &req.session_id,
            &assembly,
            &host_callbacks,
            prompt_sections_by_plugin,
            session_overlay,
        );

        Ok(self.wrap_acp_session(WrapSessionInputs {
            agent,
            config_model_resolver,
            session_context,
            permission_handler: assembly.permission_handler,
            plugin_refresher,
            team: assembly.team,
            team_event_rx,
            session_mcp_client,
            is_trusted,
            session_id: req.session_id,
            host_callbacks,
        }))
    }

    fn resolve_session_mode(&self) -> Result<SessionMode> {
        let resolved = resolve_initial_session_mode(
            self.options.cli_mode,
            self.ws.runtime.extensions.session_mode,
            Some(self.plugins.hook_runner.has_permission_classifier()),
        )?;
        Ok(resolved.noninteractive_mode())
    }

    fn resolve_session_reasoning_effort(&self, catalog: &ModelCatalog) -> Option<ReasoningEffort> {
        let active_model_id = self
            .ws
            .runtime
            .model
            .config_key
            .as_deref()
            .and_then(|key| self.ws.runtime.subagent.models.get(key))
            .and_then(|cfg| cfg.extends.as_deref())
            .unwrap_or(&self.ws.runtime.model.wire_model);

        resolve_reasoning_effort(
            catalog,
            active_model_id,
            self.options.cli_reasoning_effort,
            self.ws.runtime.model.reasoning_effort,
        )
    }

    fn resolve_session_default_target(
        &self,
        catalog: &ModelCatalog,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelTarget {
        let model_cfg = self
            .ws
            .runtime
            .model
            .config_key
            .as_deref()
            .and_then(|key| self.ws.runtime.subagent.models.get(key));
        let catalog_entry = match model_cfg {
            Some(cfg) => catalog.resolve_for_config(cfg),
            None => catalog.get(&self.ws.runtime.model.wire_model),
        };

        let (display_name, pricing, context_window, max_output_tokens, catalog_model) =
            if let Some(entry) = catalog_entry {
                (
                    Some(entry.display_name().to_owned()),
                    model_cfg.and_then(|cfg| cfg.pricing).or(entry.pricing),
                    model_cfg
                        .and_then(|cfg| cfg.context_window.map(u64::from))
                        .or(Some(u64::from(entry.context_window))),
                    model_cfg
                        .and_then(|cfg| cfg.max_output_tokens)
                        .or(Some(entry.max_output_tokens)),
                    Some(entry.clone()),
                )
            } else if self.ws.runtime.model.catalog_model.is_some() {
                (
                    None,
                    model_cfg.and_then(|cfg| cfg.pricing),
                    model_cfg.and_then(|cfg| cfg.context_window.map(u64::from)),
                    model_cfg.and_then(|cfg| cfg.max_output_tokens),
                    None,
                )
            } else {
                (
                    self.ws.runtime.model.display_name.clone(),
                    self.ws.runtime.model.pricing,
                    self.ws.runtime.model.context_window,
                    self.ws.runtime.model.max_output_tokens,
                    None,
                )
            };

        ResolvedModelTarget {
            wire: Arc::clone(&self.ws.wire),
            model: self.ws.runtime.model.wire_model.clone(),
            provider: Some(self.ws.runtime.model.provider.wire.as_str().to_owned()),
            pricing,
            display_name,
            context_window,
            max_output_tokens,
            reasoning_effort,
            catalog_model,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        }
    }

    fn build_session_agent_config(
        &self,
        default_target: &ResolvedModelTarget,
        reasoning_effort: Option<ReasoningEffort>,
        default_mode: SessionMode,
    ) -> AgentConfig {
        let mut agent_cfg = self.ws.runtime.agent_config(
            self.options.explicit_system.map(str::to_owned),
            self.options.max_turns,
        );
        agent_cfg.pricing = default_target.pricing;
        agent_cfg.context_window = default_target.context_window;
        agent_cfg.max_output_tokens = default_target.max_output_tokens;
        agent_cfg.reasoning_effort = reasoning_effort;
        agent_cfg.session_mode = default_mode;
        agent_cfg
    }

    fn build_session_team(
        &self,
    ) -> (
        Arc<AgentMailbox>,
        Arc<TeamHandle>,
        mpsc::UnboundedReceiver<TeamEvent>,
    ) {
        let mailbox = Arc::new(AgentMailbox::new());
        let (initial_steering_tx, _initial_steering_rx) = steering_channel();
        _ = mailbox.register(ROOT_PEER_ID, initial_steering_tx);
        let (team_event_tx, team_event_rx) = mpsc::unbounded_channel();
        let placeholder_spawner = AgentSpawner::new(
            Arc::clone(&self.ws.wire),
            Arc::new(ToolRegistry::new()),
            &self.ws.runtime.model.wire_model,
        );
        let team = Arc::new(
            TeamHandle::with_mailbox(placeholder_spawner, Arc::clone(&mailbox))
                .with_event_sender(team_event_tx),
        );
        (mailbox, team, team_event_rx)
    }

    async fn build_session_overlay(
        &self,
        workdir: &Path,
        mcp_servers: Vec<AcpMcpServer>,
        tool_overrides: Vec<Arc<dyn ox_core::tools::Tool>>,
        elicitation_handler: Option<Arc<dyn ox_core::elicitation::ElicitationHandler>>,
        capability_router: Option<Arc<ox_acp::CapabilityRouter>>,
        read_only: bool,
    ) -> Result<SessionToolOverlay> {
        let overridden_mcp_servers: Vec<String> = mcp_servers
            .iter()
            .map(|server| server.name().to_owned())
            .collect();
        let session_mcp_client = if mcp_servers.is_empty() {
            None
        } else {
            Some(self.spawn_session_mcp(workdir, &mcp_servers).await?)
        };
        Ok(SessionToolOverlay {
            overridden_mcp_servers,
            session_mcp_client,
            tool_overrides,
            elicitation_handler,
            capability_router,
            read_only,
        })
    }

    async fn spawn_session_mcp(
        &self,
        workdir: &Path,
        servers: &[AcpMcpServer],
    ) -> Result<Arc<PluginClient>> {
        let Some(binary_path) = resolve_official_plugin_binary("mcp") else {
            bail!("ox-plugin-mcp binary not found; cannot start session-scoped MCP servers");
        };
        let plugin_cfg = PluginConfig {
            name: "acp-session-mcp".to_owned(),
            command: vec![binary_path.to_string_lossy().into_owned()],
            enabled: Some(true),
            timeout_ms: Some(0),
            startup_timeout_ms: Some(0),
            env: BTreeMap::new(),
            config: build_session_mcp_plugin_config(servers),
        };
        spawn_single_plugin(
            &plugin_cfg,
            Some(workdir),
            &self.plugins.host_callback,
            None,
        )
        .await
        .context("failed to start session-scoped ox-plugin-mcp")
    }

    fn build_session_tools(
        &self,
        assembly: &SessionAssembly,
        agent_cfg: &AgentConfig,
        session_overlay: &SessionToolOverlay,
    ) -> (Arc<ToolRegistry>, SessionContextUpdate) {
        let is_trusted = assembly.is_trusted();

        let (tools, spawner) = build_tool_registry_with_overlay(
            &self.plugins.clients,
            &assembly.skills,
            self.ws.runtime.active_profile(),
            Some(session_overlay),
            SubagentWiring {
                wire: &self.ws.wire,
                wire_model: &self.ws.runtime.model.wire_model,
                max_turns: agent_cfg.max_turns,
                max_stop_blocks: agent_cfg.max_stop_blocks,
                max_parallel_tool_calls: agent_cfg.max_parallel_tool_calls,
                max_parallel_tool_calls_handle: Some(Arc::clone(&assembly.max_parallel_tool_calls)),
                trusted: Some(is_trusted),
                hooks: &self.plugins.hook_runner,
                model_resolver: Arc::clone(&assembly.model_resolver),
                profiles: Arc::clone(&assembly.profiles),
                permission_handler: Some(Arc::clone(&assembly.subagent_permission_handler)),
                session_mode: Some(Arc::clone(&assembly.session_mode)),
                mailbox: Some(Arc::clone(&assembly.mailbox)),
                session_store: self.options.session_store.cloned(),
                team: Some(Arc::clone(&assembly.team)),
            },
        );

        let session_context = SessionContextUpdate {
            workdir: assembly.workdir.clone(),
            trusted: Some(is_trusted),
            hooks: self.plugins.hook_runner.clone(),
            tools: Arc::clone(&tools),
            base_spawner: spawner,
            team: Some(Arc::clone(&assembly.team)),
            mailbox: Some(Arc::clone(&assembly.mailbox)),
            subagent_permission_handler: Some(Arc::clone(&assembly.subagent_permission_handler)),
            session_mode: Arc::clone(&assembly.session_mode),
            wire: Arc::clone(&self.ws.wire),
            model: self.ws.runtime.model.wire_model.clone(),
            model_resolver: Some(Arc::clone(&assembly.model_resolver)),
        };

        (tools, session_context)
    }

    fn build_session_agent(
        &self,
        assembly: &SessionAssembly,
        agent_cfg: AgentConfig,
        tools: Arc<ToolRegistry>,
        prompt_sections: Vec<PromptSection>,
        catalog_model: Option<CatalogModel>,
    ) -> Agent {
        let attachment_resolver = build_attachment_resolver(
            self.ws.runtime.extensions.attachments.clone(),
            catalog_model,
            &self.plugins.clients,
        );
        self.ws
            .build_agent(BuildAgentInputs {
                workdir: assembly.workdir.clone(),
                trust: assembly.trust,
                agent_cfg,
                tools,
                skills: Arc::clone(&assembly.skills),
                plugins: self.plugins,
                prompt_sections,
                attachment_resolver,
            })
            .with_session_mode_handle(Arc::clone(&assembly.session_mode))
            .with_max_parallel_tool_calls_handle(Arc::clone(&assembly.max_parallel_tool_calls))
            .with_permission_handler(Arc::clone(&assembly.permission_handler))
    }

    fn build_session_plugin_refresher(
        &self,
        session_id: &str,
        assembly: &SessionAssembly,
        host_callbacks: &SessionCallbackSet,
        cached_sections: BTreeMap<String, Vec<PromptSection>>,
        session_overlay: SessionToolOverlay,
    ) -> AcpSessionPluginRefresher {
        self.ws
            .acp_session_plugin_refresher(AcpSessionPluginRefresherInputs {
                session_id: session_id.to_owned(),
                workdir: assembly.workdir.clone(),
                trust: assembly.trust,
                skills: Arc::clone(&assembly.skills),
                profiles: Arc::clone(&assembly.profiles),
                session_mode: Arc::clone(&assembly.session_mode),
                permission_handler: Arc::clone(&assembly.subagent_permission_handler),
                model_resolver: Arc::clone(&assembly.model_resolver),
                mailbox: Some(Arc::clone(&assembly.mailbox)),
                team: Some(Arc::clone(&assembly.team)),
                session_store: self.options.session_store.cloned(),
                host_callbacks: host_callbacks.clone(),
                clients: self.plugins.clients.clone(),
                cached_sections,
                session_overlay,
                explicit_system: self.options.explicit_system.map(str::to_owned),
            })
    }

    fn wrap_acp_session(&self, inputs: WrapSessionInputs) -> AcpSession {
        let WrapSessionInputs {
            mut agent,
            config_model_resolver,
            session_context,
            permission_handler,
            mut plugin_refresher,
            team,
            team_event_rx,
            session_mcp_client,
            is_trusted,
            session_id,
            host_callbacks,
        } = inputs;
        let doctor_args = DoctorArgs {
            config: self.options.explicit_config.map(Path::to_path_buf),
            cwd: Some(agent.workdir().to_path_buf()),
            trust: is_trusted,
            session_db: self.options.session_db.map(Path::to_path_buf),
            stats_db: None,
            json: false,
        };

        let registration_tokens =
            host_callbacks.register_session(&session_id, &session_context, &permission_handler);
        agent.set_session_id(&session_id);

        let model_callbacks = host_callbacks.clone();
        let model_session_id = session_id.clone();

        let mut session = AcpSession::new(agent)
            .with_model_resolver(config_model_resolver)
            .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
            .with_team(team, team_event_rx)
            .with_on_model_change(move |target| {
                model_callbacks.set_model_for_session(
                    &model_session_id,
                    &target.wire,
                    &target.model,
                );
            })
            .with_on_plugin_manifest_refresh(move |agent, plugin_name, refreshed_sections| {
                plugin_refresher.refresh(agent, plugin_name, refreshed_sections);
            })
            .with_on_drop(move || {
                host_callbacks.unregister_session(&session_id, &registration_tokens);
            });

        if let Some(mcp_client) = session_mcp_client {
            session = session.with_on_shutdown(move || async move {
                _ = mcp_client.shutdown().await;
            });
        }
        if let Some(provider) = self.ws.runtime.subagent.active_provider.clone() {
            session = session.with_provider(provider);
        }
        if let Some(key) = self.ws.runtime.model.config_key.clone() {
            session = session.with_active_model_key(key);
        }

        session
    }
}

fn build_session_mcp_plugin_config(servers: &[AcpMcpServer]) -> Value {
    let mut map = Map::with_capacity(servers.len());
    for server in servers {
        match server {
            AcpMcpServer::Stdio {
                name,
                command,
                args,
                env,
            } => {
                map.insert(
                    name.clone(),
                    json!({
                        "command": command,
                        "args": args,
                        "env": env,
                    }),
                );
            }
            AcpMcpServer::Http { name, url, headers } => {
                map.insert(
                    name.clone(),
                    json!({
                        "url": url,
                        "headers": headers,
                    }),
                );
            }
        }
    }
    json!({ "servers": map })
}
