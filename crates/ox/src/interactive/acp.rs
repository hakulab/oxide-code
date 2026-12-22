//! ACP stdio server entrypoint and per-session factory.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use ox_acp::{AcpServerConfig, AcpSession, AcpSessionRequest};
use ox_core::agent::{Agent, PermissionHandler};
use ox_core::catalog::ModelCatalog;
use ox_core::client::ReasoningEffort;
use ox_core::session::SessionStore;
use ox_core::subagent::{ConfigModelResolver, ModelResolver, ResolvedModelTarget};
use ox_core::trust::TrustDecision;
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
    ResolveWorkspaceOptions, SessionContextUpdate, SubagentWiring, WorkspacePlugins,
    WorkspaceRuntime, build_attachment_resolver, build_tool_registry,
    collect_plugin_prompt_sections_by_plugin, discover_skills, flatten_plugin_prompt_sections,
    resolve_workspace_trust, shutdown_plugins,
};

pub(crate) async fn run_acp(acp: AcpArgs) -> Result<()> {
    let ws = WorkspaceRuntime::resolve(
        &acp.workspace,
        resolve_default_config_path(),
        ResolveWorkspaceOptions {
            interactive: false,
            clear_reasoning_effort: true,
        },
    )
    .await?;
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
    let mut server_config =
        AcpServerConfig::new(attachment_max_bytes).with_plugin_lifecycle_rx(plugin_lifecycle_rx);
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

pub(super) struct AcpSessionFactory {
    pub(super) ws: WorkspaceRuntime,
    pub(super) plugins: WorkspacePlugins,
    pub(super) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(super) session_db: Option<PathBuf>,
    pub(super) explicit_config: Option<PathBuf>,
    pub(super) explicit_system: Option<String>,
    pub(super) cli_reasoning_effort: Option<ReasoningEffort>,
    pub(super) max_turns: Option<usize>,
    pub(super) trust_flag: bool,
}

impl AcpSessionFactory {
    pub(super) async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        let workdir = match req.cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => self.ws.workdir.clone(),
        };
        let trust_decision = resolve_workspace_trust(&workdir, self.trust_flag, false);
        let is_trusted = trust_decision == TrustDecision::Allowed;
        let project_root = is_trusted.then_some(workdir.as_path());
        let skills = discover_skills(
            &workdir,
            trust_decision,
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
        let default_mode = ox_core::permissions::SessionMode::default_for_classifier(
            self.plugins.hook_runner.has_permission_classifier(),
        );
        let session_mode = Arc::new(RwLock::new(default_mode));
        let mut agent_cfg = self
            .ws
            .runtime
            .agent_config(self.explicit_system.clone(), self.max_turns);
        agent_cfg.pricing = default_target.pricing;
        agent_cfg.context_window = default_target.context_window;
        agent_cfg.max_output_tokens = default_target.max_output_tokens;
        agent_cfg.reasoning_effort = reasoning_effort;
        agent_cfg.session_mode = default_mode;
        let prompt_sections_by_plugin = collect_plugin_prompt_sections_by_plugin(
            &self.plugins.clients,
            &workdir,
            trust_decision,
        )
        .await;
        let prompt_sections =
            flatten_plugin_prompt_sections(&self.plugins.clients, &prompt_sections_by_plugin);
        let permission_handler = req.permission_handler;
        let (tools, session_context) = self.build_session_tools(
            &workdir,
            is_trusted,
            &skills,
            &agent_cfg,
            &model_resolver,
            &profiles,
            &permission_handler,
            &session_mode,
        );
        let agent = self.build_session_agent(
            workdir.clone(),
            trust_decision,
            agent_cfg,
            tools,
            Arc::clone(&skills),
            prompt_sections,
            Arc::clone(&session_mode),
            Arc::clone(&permission_handler),
            default_target.catalog_model,
        );
        let plugin_refresher =
            self.ws
                .acp_session_plugin_refresher(AcpSessionPluginRefresherInputs {
                    session_id: req.session_id.clone(),
                    workdir,
                    trust: trust_decision,
                    skills,
                    profiles,
                    session_mode,
                    permission_handler: Arc::clone(&permission_handler),
                    model_resolver,
                    session_store: self.session_store.clone(),
                    host_callback: Arc::clone(&self.plugins.host_callback),
                    clients: self.plugins.clients.clone(),
                    cached_sections: prompt_sections_by_plugin,
                    explicit_system: self.explicit_system.clone(),
                });
        Ok(self.wrap_acp_session(
            agent,
            config_model_resolver,
            session_context,
            permission_handler,
            plugin_refresher,
            is_trusted,
            req.session_id,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "helper isolates per-session tool registry wiring from create_session"
    )]
    fn build_session_tools(
        &self,
        workdir: &std::path::Path,
        is_trusted: bool,
        skills: &Arc<ox_core::skills::SkillRegistry>,
        agent_cfg: &ox_core::agent::AgentConfig,
        model_resolver: &Arc<dyn ModelResolver>,
        profiles: &Arc<std::collections::BTreeMap<String, ox_core::config::AgentProfile>>,
        permission_handler: &Arc<dyn PermissionHandler>,
        session_mode: &Arc<RwLock<ox_core::permissions::SessionMode>>,
    ) -> (Arc<ox_core::tools::ToolRegistry>, SessionContextUpdate) {
        let (tools, spawner) = build_tool_registry(
            &self.plugins.clients,
            skills,
            self.ws.runtime.active_profile.as_ref(),
            SubagentWiring {
                wire: &self.ws.wire,
                wire_model: &self.ws.runtime.model.wire_model,
                max_turns: agent_cfg.max_turns,
                max_stop_blocks: agent_cfg.max_stop_blocks,
                trusted: Some(is_trusted),
                hooks: &self.plugins.hook_runner,
                model_resolver: Arc::clone(model_resolver),
                profiles: Arc::clone(profiles),
                permission_handler: Some(Arc::clone(permission_handler)),
                session_mode: Some(Arc::clone(session_mode)),
                mailbox: None,
                session_store: self.session_store.clone(),
                team: None,
            },
        );
        let session_context = SessionContextUpdate {
            workdir: workdir.to_path_buf(),
            trusted: Some(is_trusted),
            tools: Arc::clone(&tools),
            base_spawner: spawner,
            session_mode: Arc::clone(session_mode),
            wire: Arc::clone(&self.ws.wire),
            model: self.ws.runtime.model.wire_model.clone(),
            model_resolver: Some(Arc::clone(model_resolver)),
        };
        (tools, session_context)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "helper isolates per-session agent wiring from create_session"
    )]
    fn build_session_agent(
        &self,
        workdir: PathBuf,
        trust: TrustDecision,
        agent_cfg: ox_core::agent::AgentConfig,
        tools: Arc<ox_core::tools::ToolRegistry>,
        skills: Arc<ox_core::skills::SkillRegistry>,
        prompt_sections: Vec<ox_core::prompt::PromptSection>,
        session_mode: Arc<RwLock<ox_core::permissions::SessionMode>>,
        permission_handler: Arc<dyn PermissionHandler>,
        catalog_model: Option<ox_core::catalog::CatalogModel>,
    ) -> Agent {
        let mut agent = self
            .ws
            .build_agent(BuildAgentInputs {
                workdir,
                trust,
                agent_cfg,
                tools,
                skills,
                plugins: &self.plugins,
                prompt_sections,
            })
            .with_session_mode_handle(session_mode)
            .with_permission_handler(permission_handler);
        agent.set_attachment_resolver(build_attachment_resolver(
            self.ws.runtime.extensions.attachments.clone(),
            catalog_model,
            &self.plugins.clients,
        ));
        agent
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
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "ACP session assembly passes distinct per-session handles without an intermediate wrapper"
    )]
    fn wrap_acp_session(
        &self,
        mut agent: Agent,
        config_model_resolver: Arc<ConfigModelResolver>,
        session_context: SessionContextUpdate,
        permission_handler: Arc<dyn PermissionHandler>,
        mut plugin_refresher: AcpSessionPluginRefresher,
        is_trusted: bool,
        session_id: String,
    ) -> AcpSession {
        let doctor_args = DoctorArgs {
            config: self.explicit_config.clone(),
            cwd: Some(agent.workdir().to_path_buf()),
            trust: is_trusted,
            session_db: self.session_db.clone(),
            stats_db: None,
            json: false,
        };
        self.plugins.host_callback.register_session(
            session_id.clone(),
            session_context,
            permission_handler,
        );
        agent.set_session_id(&session_id);
        let model_host_callback = Arc::clone(&self.plugins.host_callback);
        let model_session_id = session_id.clone();
        let unregister_host_callback = Arc::clone(&self.plugins.host_callback);
        let mut session = AcpSession::new(agent)
            .with_model_resolver(config_model_resolver)
            .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
            .with_on_model_change(move |target| {
                model_host_callback.set_model_for_session(
                    &model_session_id,
                    Arc::clone(&target.wire),
                    target.model.clone(),
                );
            })
            .with_on_plugin_manifest_refresh(move |agent, plugin_name, refreshed_sections| {
                plugin_refresher.refresh(agent, plugin_name, refreshed_sections);
            })
            .with_on_drop(move || {
                unregister_host_callback.unregister_session(&session_id);
            });
        if let Some(provider) = self.ws.runtime.subagent.active_provider.clone() {
            session = session.with_provider(provider);
        }
        if let Some(key) = self.ws.runtime.model.config_key.clone() {
            session = session.with_active_model_key(key);
        }
        session
    }
}
