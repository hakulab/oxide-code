//! ACP stdio server entrypoint and per-session factory.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result, bail};
use ox_acp::{AcpConfig, AcpMcpServer, AcpServerConfig, AcpSession, AcpSessionRequest};
use ox_core::agent::{Agent, AgentConfig, PermissionHandler, steering_channel};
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
use crate::AcpArgs;
use crate::doctor::DoctorArgs;
use crate::runtime::{
    load_session_model_catalog, resolve_default_config_path, resolve_reasoning_effort,
    resolve_workdir,
};
use crate::sessions::open_shared_session_store;
use crate::workspace::{
    AcpSessionPluginRefresher, AcpSessionPluginRefresherInputs, BuildAgentInputs, PluginChannels,
    ResolveWorkspaceOptions, SessionContextUpdate, SessionToolOverlay, SubagentWiring,
    WorkspacePlugins, WorkspaceRuntime, build_attachment_resolver,
    build_tool_registry_with_overlay, collect_plugin_prompt_sections_by_plugin, discover_skills,
    flatten_plugin_prompt_sections, resolve_initial_session_mode, resolve_official_plugin_binary,
    resolve_workspace_trust, shutdown_plugins, spawn_single_plugin,
};

pub(crate) async fn run_acp(acp: AcpArgs) -> Result<()> {
    let daemon_config =
        crate::daemon::load_daemon_config(acp.workspace.provider.config.as_deref())?;
    let use_daemon = acp.daemon || (daemon_config.enabled && !acp.no_daemon);
    if use_daemon {
        if acp.workspace.mode.is_some() {
            bail!(
                "--mode cannot override the ACP daemon session mode (pass --no-daemon to run standalone)"
            );
        }

        let socket_path = ox_daemon::resolve_socket_path(
            acp.socket.as_deref(),
            daemon_config.socket_path.as_deref(),
        )?;
        return crate::daemon::run_acp_daemon_bridge(
            &socket_path,
            acp.workspace.provider.config.as_deref(),
            acp.session.session_db.as_deref(),
            acp.session.no_session,
        )
        .await;
    }

    let ws = WorkspaceRuntime::resolve(
        &acp.workspace,
        resolve_default_config_path(),
        ResolveWorkspaceOptions {
            interactive: false,
            clear_reasoning_effort: true,
        },
    )
    .await?;

    let acp_config = AcpConfig::from_table(&ws.runtime.acp)?;
    let session_db = acp.session.session_db;
    let session_store = open_shared_session_store(!acp.session.no_session, session_db.clone())?;
    let (plugin_lifecycle_tx, plugin_lifecycle_rx) = mpsc::unbounded_channel();
    let plugins = ws
        .start_plugins(
            PluginChannels {
                lifecycle: Some(plugin_lifecycle_tx),
                ..PluginChannels::default()
            },
            None,
        )
        .await?;
    let attachment_max_bytes = ws.runtime.extensions.attachments.max_bytes;
    let clients = plugins.clients.clone();
    if let Err(err) = resolve_initial_session_mode(
        acp.workspace.mode,
        ws.runtime.extensions.session_mode,
        plugins.hook_runner.has_permission_classifier(),
    ) {
        shutdown_plugins(&clients).await;
        return Err(err);
    }
    let mut server_config = AcpServerConfig::new(attachment_max_bytes)
        .with_proxy_client_capabilities(acp_config.proxy_client_capabilities)
        .with_plugin_lifecycle_rx(plugin_lifecycle_rx);
    if let Some(store) = &session_store {
        server_config = server_config.with_session_store(Arc::clone(store));
    }
    let factory = Arc::new(AcpSessionFactory {
        ws,
        plugins,
        session_store,
        session_db,
        explicit_config: acp.workspace.provider.config,
        explicit_system: acp.workspace.provider.system,
        cli_reasoning_effort: acp.workspace.provider.reasoning_effort,
        cli_mode: acp.workspace.mode,
        max_turns: acp.workspace.max_turns,
        trust_flag: acp.workspace.trust,
    });

    let result = ox_acp::run_stdio(server_config, move |req| {
        let factory = Arc::clone(&factory);
        async move { factory.create_session(req).await }
    })
    .await;

    shutdown_plugins(&clients).await;
    result
}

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
    extra_host_callback: Option<Arc<crate::workspace::WorkspaceHostCallback>>,
}

impl AcpSessionFactory {
    pub(crate) async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        self.create_session_with_extra_callback(req, None).await
    }

    pub(crate) async fn create_session_with_extra_callback(
        &self,
        req: AcpSessionRequest,
        extra_host_callback: Option<Arc<crate::workspace::WorkspaceHostCallback>>,
    ) -> Result<AcpSession> {
        let workdir = match req.cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => self.ws.workdir.clone(),
        };
        let trust = resolve_workspace_trust(&workdir, self.trust_flag, false);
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
                req.mcp_servers,
                req.tool_overrides,
                req.elicitation_handler,
                Some(req.capability_router),
            )
            .await?;
        let session_mcp_client = session_overlay.session_mcp_client.clone();
        let assembly = SessionAssembly {
            workdir,
            trust,
            skills,
            profiles,
            session_mode,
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

        let plugin_refresher =
            self.ws
                .acp_session_plugin_refresher(AcpSessionPluginRefresherInputs {
                    session_id: req.session_id.clone(),
                    workdir: assembly.workdir,
                    trust: assembly.trust,
                    skills: assembly.skills,
                    profiles: assembly.profiles,
                    session_mode: assembly.session_mode,
                    permission_handler: Arc::clone(&assembly.subagent_permission_handler),
                    model_resolver: assembly.model_resolver,
                    mailbox: Some(assembly.mailbox),
                    team: Some(Arc::clone(&assembly.team)),
                    session_store: self.session_store.clone(),
                    host_callback: Arc::clone(&self.plugins.host_callback),
                    clients: self.plugins.clients.clone(),
                    cached_sections: prompt_sections_by_plugin,
                    session_overlay,
                    explicit_system: self.explicit_system.clone(),
                });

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
            extra_host_callback,
        }))
    }

    fn resolve_session_mode(&self) -> Result<SessionMode> {
        let resolved = resolve_initial_session_mode(
            self.cli_mode,
            self.ws.runtime.extensions.session_mode,
            self.plugins.hook_runner.has_permission_classifier(),
        )?;
        if let Some(warning) = resolved.warning {
            tracing::warn!("{warning}");
        }
        Ok(resolved.mode)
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
            self.cli_reasoning_effort,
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
        let mut agent_cfg = self
            .ws
            .runtime
            .agent_config(self.explicit_system.clone(), self.max_turns);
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
        mcp_servers: Vec<AcpMcpServer>,
        tool_overrides: Vec<Arc<dyn ox_core::tools::Tool>>,
        elicitation_handler: Option<Arc<dyn ox_core::elicitation::ElicitationHandler>>,
        capability_router: Option<Arc<ox_acp::CapabilityRouter>>,
    ) -> Result<SessionToolOverlay> {
        let overridden_mcp_servers: Vec<String> = mcp_servers
            .iter()
            .map(|server| server.name().to_owned())
            .collect();
        let session_mcp_client = if mcp_servers.is_empty() {
            None
        } else {
            Some(self.spawn_session_mcp(&mcp_servers).await?)
        };
        Ok(SessionToolOverlay {
            overridden_mcp_servers,
            session_mcp_client,
            tool_overrides,
            elicitation_handler,
            capability_router,
        })
    }

    async fn spawn_session_mcp(&self, servers: &[AcpMcpServer]) -> Result<Arc<PluginClient>> {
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
        spawn_single_plugin(&plugin_cfg, &self.plugins.host_callback, None)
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
            self.ws.runtime.active_profile.as_ref(),
            Some(session_overlay),
            SubagentWiring {
                wire: &self.ws.wire,
                wire_model: &self.ws.runtime.model.wire_model,
                max_turns: agent_cfg.max_turns,
                max_stop_blocks: agent_cfg.max_stop_blocks,
                trusted: Some(is_trusted),
                hooks: &self.plugins.hook_runner,
                model_resolver: Arc::clone(&assembly.model_resolver),
                profiles: Arc::clone(&assembly.profiles),
                permission_handler: Some(Arc::clone(&assembly.subagent_permission_handler)),
                session_mode: Some(Arc::clone(&assembly.session_mode)),
                mailbox: Some(Arc::clone(&assembly.mailbox)),
                session_store: self.session_store.clone(),
                team: Some(Arc::clone(&assembly.team)),
            },
        );

        let session_context = SessionContextUpdate {
            workdir: assembly.workdir.clone(),
            trusted: Some(is_trusted),
            tools: Arc::clone(&tools),
            base_spawner: spawner,
            team: Some(Arc::clone(&assembly.team)),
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
        let mut agent = self
            .ws
            .build_agent(BuildAgentInputs {
                workdir: assembly.workdir.clone(),
                trust: assembly.trust,
                agent_cfg,
                tools,
                skills: Arc::clone(&assembly.skills),
                plugins: &self.plugins,
                prompt_sections,
            })
            .with_session_mode_handle(Arc::clone(&assembly.session_mode))
            .with_permission_handler(Arc::clone(&assembly.permission_handler));

        agent.set_attachment_resolver(build_attachment_resolver(
            self.ws.runtime.extensions.attachments.clone(),
            catalog_model,
            &self.plugins.clients,
        ));

        agent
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
            extra_host_callback,
        } = inputs;
        let doctor_args = DoctorArgs {
            config: self.explicit_config.clone(),
            cwd: Some(agent.workdir().to_path_buf()),
            trust: is_trusted,
            session_db: self.session_db.clone(),
            stats_db: None,
            json: false,
        };

        if let Some(extra_cb) = &extra_host_callback {
            extra_cb.register_session(
                session_id.clone(),
                session_context.clone(),
                Arc::clone(&permission_handler),
            );
        }
        self.plugins.host_callback.register_session(
            session_id.clone(),
            session_context,
            permission_handler,
        );
        agent.set_session_id(&session_id);

        let model_host_callback = Arc::clone(&self.plugins.host_callback);
        let extra_model_callback = extra_host_callback.clone();
        let model_session_id = session_id.clone();
        let unregister_host_callback = Arc::clone(&self.plugins.host_callback);
        let extra_unregister_callback = extra_host_callback;

        let mut session = AcpSession::new(agent)
            .with_model_resolver(config_model_resolver)
            .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
            .with_team(team, team_event_rx)
            .with_on_model_change(move |target| {
                model_host_callback.set_model_for_session(
                    &model_session_id,
                    Arc::clone(&target.wire),
                    target.model.clone(),
                );
                if let Some(extra_cb) = &extra_model_callback {
                    extra_cb.set_model_for_session(
                        &model_session_id,
                        Arc::clone(&target.wire),
                        target.model.clone(),
                    );
                }
            })
            .with_on_plugin_manifest_refresh(move |agent, plugin_name, refreshed_sections| {
                plugin_refresher.refresh(agent, plugin_name, refreshed_sections);
            })
            .with_on_drop(move || {
                unregister_host_callback.unregister_session(&session_id);
                if let Some(extra_cb) = &extra_unregister_callback {
                    extra_cb.unregister_session(&session_id);
                }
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
