//! Workspace trust gating, skill discovery, system prompt assembly, and plugin / tool wiring.

mod callback;
mod plugins;
mod pooled_plugins;
mod prompt;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use ox_core::agent::{Agent, AgentConfig, PermissionHandler};
use ox_core::attachments::AttachmentResolver;
use ox_core::client::{Wire, build_wire_with_auth};
use ox_core::config::default_bundled_package_dirs;
use ox_core::hooks::HookRunner;
use ox_core::mailbox::{AgentMailbox, PeerRegistry, PeerSessionHandle, ROOT_PEER_ID};
use ox_core::permissions::{AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE, SessionMode};
use ox_core::plugin::{
    PluginClient, PluginConfig, PluginHint, PluginLifecycleEvent, PluginManager, PluginTaskEvent,
};
use ox_core::prompt::PromptSection;
use ox_core::session::SessionStore;
use ox_core::subagent::{AgentSpawner, ModelResolver, TeamEvent, TeamHandle};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_core::trust::{TrustDecision, TrustStore};
use ox_sys::sync::write_unpoisoned;
use tokio::sync::mpsc;

use self::callback::ReloadedRuntimeUpdate;
pub(crate) use self::callback::{
    EnqueuePromptFuture, EnqueuePromptHandler, HostListCommandsFuture, HostListCommandsHandler,
    HostSelectFuture, HostSelectHandler, SessionCallbackSet, SessionContextUpdate,
    WorkspaceHostCallback, format_auth_challenge_notice,
};
pub(crate) use self::plugins::{
    PluginDiscoveryContext, PluginSpawnInputs, ProcessPluginDiscoveryEnv, SessionToolOverlay,
    SkillsConfigInjection, SubagentWiring, build_attachment_resolver,
    build_tool_registry_with_overlay, collect_plugin_prompt_sections_by_plugin,
    collect_referenced_auth_plugins, flatten_plugin_prompt_sections, fold_configured_plugins,
    inject_skills_config, is_daemon_global_plugin, merge_inline_plugin_tables,
    official_plugin_project_config_files, resolve_effective_plugins,
    resolve_effective_plugins_with_ctx, resolve_official_plugin_binary, shutdown_plugins,
    spawn_plugins_and_hooks, spawn_single_plugin, update_plugin_prompt_section_cache,
};
use self::plugins::{
    attach_optional_plugins, build_tool_registry, collect_plugin_prompt_sections,
    find_plugin_config, inject_tools_sandbox_config, spawn_plugins, spawn_plugins_best_effort,
};
pub(crate) use self::pooled_plugins::{
    GlobalPluginMode, PooledWorkspacePlugins, SessionPluginLease,
};
use self::prompt::{SystemPromptInputs, build_system_prompt_and_refresher};
use crate::WorkspaceArgs;
use crate::runtime::{
    ResolvedRuntime, WorkspaceExtensions, load_workspace_config, resolve_provider, resolve_workdir,
};

pub(crate) struct WorkspacePlugins {
    pub(crate) host_callback: Arc<WorkspaceHostCallback>,
    pub(crate) hook_runner: HookRunner,
    pub(crate) clients: Vec<Arc<PluginClient>>,
}

pub(crate) struct AssembledAgent {
    pub(crate) agent: Agent,
    pub(crate) plugins: Vec<Arc<PluginClient>>,
    pub(crate) host_callback: Arc<WorkspaceHostCallback>,
    pub(crate) team: Option<Arc<TeamHandle>>,
}

#[derive(Default)]
pub(crate) struct PluginChannels {
    pub(crate) hint: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    pub(crate) lifecycle: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    pub(crate) task_event: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
}

pub(crate) struct AssembleAgentInputs {
    pub(crate) agent_cfg: AgentConfig,
    pub(crate) explicit_system: Option<String>,
    pub(crate) channels: PluginChannels,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
    pub(crate) permission_handler: Option<Arc<dyn PermissionHandler>>,
    pub(crate) mailbox: Option<Arc<AgentMailbox>>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) team_event_tx: Option<mpsc::UnboundedSender<TeamEvent>>,
}

pub(crate) struct BuildAgentInputs<'a> {
    pub(crate) workdir: PathBuf,
    pub(crate) trust: TrustDecision,
    pub(crate) agent_cfg: AgentConfig,
    pub(crate) explicit_system: Option<String>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) plugins: &'a WorkspacePlugins,
    pub(crate) prompt_sections: Vec<PromptSection>,
    pub(crate) attachment_resolver: Option<Arc<AttachmentResolver>>,
}

pub(crate) struct PreparedWorkspacePlugins {
    pub(crate) clients: Vec<Arc<PluginClient>>,
    pub(crate) config_names: Vec<(String, String)>,
    pub(crate) failed: Vec<(String, String)>,
    pub(crate) plugin_prompt_sections: BTreeMap<String, Vec<PromptSection>>,
    pub(crate) preloaded_context_tags: Vec<String>,
    reloaded_hooks: Option<Vec<ox_core::hooks::HookConfig>>,
}

pub(crate) struct PreparedSinglePlugin {
    pub(crate) config_name: String,
    pub(crate) client: Result<Arc<PluginClient>, String>,
    pub(crate) prompt_sections: Vec<PromptSection>,
    pub(crate) preloaded_context_tags: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitialSessionMode {
    Default(SessionMode),
    Selected(SessionMode),
    PendingAuto,
    AutoUnavailable,
}

impl InitialSessionMode {
    pub(crate) fn mode(self) -> SessionMode {
        match self {
            Self::Default(mode) | Self::Selected(mode) => mode,
            Self::PendingAuto | Self::AutoUnavailable => SessionMode::Manual,
        }
    }

    pub(crate) fn noninteractive_mode(self) -> SessionMode {
        if self == Self::AutoUnavailable {
            tracing::warn!("{AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE}");
        }
        self.mode()
    }
}

/// `None` means that plugins are still loading and may provide a classifier.
pub(crate) fn resolve_initial_session_mode(
    cli_mode: Option<SessionMode>,
    config_mode: Option<SessionMode>,
    has_classifier: Option<bool>,
) -> Result<InitialSessionMode> {
    match (cli_mode.or(config_mode), has_classifier) {
        (Some(SessionMode::Auto), None) => Ok(InitialSessionMode::PendingAuto),
        (Some(SessionMode::Auto), Some(false)) if cli_mode.is_some() => {
            bail!("{AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE}")
        }
        (Some(SessionMode::Auto), Some(false)) => Ok(InitialSessionMode::AutoUnavailable),
        (Some(mode), _) => Ok(InitialSessionMode::Selected(mode)),
        (None, available) => Ok(InitialSessionMode::Default(
            SessionMode::default_for_classifier(available.unwrap_or(false)),
        )),
    }
}

pub(crate) struct AcpSessionPluginRefresherInputs {
    pub(crate) session_id: String,
    pub(crate) workdir: PathBuf,
    pub(crate) trust: TrustDecision,
    pub(crate) profiles: Arc<BTreeMap<String, ox_core::config::AgentProfile>>,
    pub(crate) session_mode: Arc<std::sync::RwLock<SessionMode>>,
    pub(crate) permission_handler: Arc<dyn PermissionHandler>,
    pub(crate) model_resolver: Arc<dyn ModelResolver>,
    pub(crate) mailbox: Option<Arc<AgentMailbox>>,
    pub(crate) team: Option<Arc<TeamHandle>>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) host_callbacks: SessionCallbackSet,
    pub(crate) clients: Vec<Arc<PluginClient>>,
    pub(crate) cached_sections: BTreeMap<String, Vec<PromptSection>>,
    pub(crate) session_overlay: SessionToolOverlay,
    pub(crate) explicit_system: Option<String>,
}

pub(crate) struct AcpSessionPluginRefresher {
    session_id: String,
    workdir: PathBuf,
    trust: TrustDecision,
    profiles: Arc<BTreeMap<String, ox_core::config::AgentProfile>>,
    session_mode: Arc<std::sync::RwLock<SessionMode>>,
    permission_handler: Arc<dyn PermissionHandler>,
    model_resolver: Arc<dyn ModelResolver>,
    mailbox: Option<Arc<AgentMailbox>>,
    team: Option<Arc<TeamHandle>>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    host_callbacks: SessionCallbackSet,
    clients: Vec<Arc<PluginClient>>,
    cached_sections: BTreeMap<String, Vec<PromptSection>>,
    session_overlay: SessionToolOverlay,
    extension_hooks: Vec<ox_core::hooks::HookConfig>,
    instruction_files: Vec<PathBuf>,
    prompt_dirs: Vec<PathBuf>,
    attachments: ox_core::config::AttachmentsConfig,
    active_profile: Option<ox_core::config::AgentProfile>,
    explicit_system: Option<String>,
}

impl AcpSessionPluginRefresher {
    pub(crate) fn refresh(
        &mut self,
        agent: &mut Agent,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
        let prompt_sections = update_plugin_prompt_section_cache(
            &mut self.cached_sections,
            &self.clients,
            plugin_name,
            refreshed_prompt_sections,
        );
        let session_id = self.session_id.clone();
        let host_callbacks = self.host_callbacks.clone();
        let catalog_model = agent
            .attachment_resolver()
            .map(|resolver| resolver.model().clone());
        rewire_agent_plugins(
            agent,
            RewireAgentPluginsInputs {
                workdir: self.workdir.clone(),
                trust: self.trust,
                command_hooks: self.extension_hooks.clone(),
                clients: &self.clients,
                profiles: Arc::clone(&self.profiles),
                active_profile: self.active_profile.as_ref(),
                session_overlay: Some(&self.session_overlay),
                model_resolver: Arc::clone(&self.model_resolver),
                permission_handler: Some(Arc::clone(&self.permission_handler)),
                session_mode: Arc::clone(&self.session_mode),
                mailbox: self.mailbox.clone(),
                session_store: self.session_store.clone(),
                team: self.team.clone(),
                prompt_sections,
                instruction_files: self.instruction_files.clone(),
                explicit_system: self.explicit_system.clone(),
                prompt_dirs: self.prompt_dirs.clone(),
                attachments: self.attachments.clone(),
                catalog_model,
            },
            |hook_runner, tools, spawner, _live_wire, _model_resolver| {
                host_callbacks.set_tools_for_session(&session_id, hook_runner, tools, spawner);
            },
        );
    }
}

struct RewireAgentPluginsInputs<'a> {
    workdir: PathBuf,
    trust: TrustDecision,
    command_hooks: Vec<ox_core::hooks::HookConfig>,
    clients: &'a [Arc<PluginClient>],
    profiles: Arc<BTreeMap<String, ox_core::config::AgentProfile>>,
    active_profile: Option<&'a ox_core::config::AgentProfile>,
    session_overlay: Option<&'a SessionToolOverlay>,
    model_resolver: Arc<dyn ModelResolver>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    session_mode: Arc<std::sync::RwLock<SessionMode>>,
    mailbox: Option<Arc<AgentMailbox>>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    team: Option<Arc<TeamHandle>>,
    prompt_sections: Vec<PromptSection>,
    instruction_files: Vec<PathBuf>,
    explicit_system: Option<String>,
    prompt_dirs: Vec<PathBuf>,
    attachments: ox_core::config::AttachmentsConfig,
    catalog_model: Option<ox_core::catalog::CatalogModel>,
}

fn rewire_agent_plugins(
    agent: &mut Agent,
    inputs: RewireAgentPluginsInputs<'_>,
    update_callbacks: impl FnOnce(
        &HookRunner,
        &Arc<ToolRegistry>,
        &AgentSpawner,
        Arc<dyn Wire>,
        Arc<dyn ModelResolver>,
    ),
) {
    let hook_runner = HookRunner::new(inputs.command_hooks).with_plugins(inputs.clients.to_vec());
    let live_wire = Arc::clone(agent.wire());
    let (tools, spawner) = build_tool_registry_with_overlay(
        inputs.clients,
        inputs.active_profile,
        inputs.session_overlay,
        SubagentWiring {
            wire: &live_wire,
            wire_model: &agent.config().model,
            max_turns: agent.config().max_turns,
            max_stop_blocks: agent.config().max_stop_blocks,
            max_parallel_tool_calls: agent.config().max_parallel_tool_calls,
            max_parallel_tool_calls_handle: Some(agent.max_parallel_tool_calls_handle()),
            trusted: Some(inputs.trust == TrustDecision::Allowed),
            hooks: &hook_runner,
            model_resolver: Arc::clone(&inputs.model_resolver),
            profiles: inputs.profiles,
            permission_handler: inputs.permission_handler,
            session_mode: Some(inputs.session_mode),
            mailbox: inputs.mailbox,
            session_store: inputs.session_store,
            team: inputs.team,
        },
    );
    update_callbacks(
        &hook_runner,
        &tools,
        &spawner,
        live_wire,
        inputs.model_resolver,
    );

    let (system, system_breakdown, system_refresher) =
        build_system_prompt_and_refresher(SystemPromptInputs {
            workdir: inputs.workdir,
            trust: inputs.trust,
            model: Some(agent.config().model.clone()),
            instruction_files: inputs.instruction_files,
            explicit_system: inputs.explicit_system,
            profile_system: inputs
                .active_profile
                .and_then(|profile| profile.system_prompt.clone()),
            allowed_sections: inputs
                .active_profile
                .and_then(|profile| profile.sections.clone()),
            excluded_sections: inputs
                .active_profile
                .map(|profile| profile.exclude_sections.clone())
                .unwrap_or_default(),
            plugin_sections: inputs.prompt_sections,
            prompt_dirs: inputs.prompt_dirs,
        });

    let attachment_resolver =
        build_attachment_resolver(inputs.attachments, inputs.catalog_model, inputs.clients);

    agent.set_tools(tools);
    agent.set_hooks(hook_runner);
    agent.set_plugins(
        (!inputs.clients.is_empty())
            .then(|| Arc::new(PluginManager::from_clients(inputs.clients.to_vec()))),
    );
    agent.set_attachment_resolver(attachment_resolver);
    agent.set_system_prompt(system, system_breakdown, Some(system_refresher));
}

pub(crate) struct PluginApplyInputs<'a> {
    pub(crate) host_callback: &'a Arc<WorkspaceHostCallback>,
    pub(crate) explicit_system: Option<&'a str>,
    pub(crate) active_profile: Option<&'a ox_core::config::AgentProfile>,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
    pub(crate) permission_handler: Option<Arc<dyn PermissionHandler>>,
    pub(crate) mailbox: Option<Arc<AgentMailbox>>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) team: Option<Arc<TeamHandle>>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ResolveWorkspaceOptions {
    pub(crate) clear_reasoning_effort: bool,
    pub(crate) bundled_package_dirs: Option<Vec<PathBuf>>,
    pub(crate) force_untrusted: bool,
}

pub(crate) struct WorkspaceRuntime {
    pub(crate) workdir: PathBuf,
    pub(crate) trust: TrustDecision,
    pub(crate) runtime: ResolvedRuntime,
    pub(crate) wire: Arc<dyn Wire>,
}

impl WorkspaceExtensions {
    pub(crate) fn resolve_plugins_for_workdir(
        &self,
        workdir: &Path,
        trust: TrustDecision,
    ) -> Result<Vec<PluginConfig>> {
        let mut resolved = resolve_effective_plugins(
            &self.configured_plugins,
            &self.referenced_auth_plugins,
            workdir,
            trust,
        );
        let ox_bin = std::env::current_exe().ok();
        inject_tools_sandbox_config(&mut resolved, &self.sandbox, workdir, ox_bin.as_deref())?;
        inject_skills_config(
            &mut resolved,
            &SkillsConfigInjection {
                workdir,
                trust,
                user_skills_dir: self.user_skills_dir.as_deref(),
                package_skill_dirs: &self.package_skill_dirs,
                include_global_roots: None,
                inline_trigger: self.skill_inline_trigger.as_deref(),
            },
        )?;
        Ok(resolved)
    }

    fn resolve_plugins(&mut self, workdir: &Path, trust: TrustDecision) -> Result<()> {
        self.plugins = self.resolve_plugins_for_workdir(workdir, trust)?;
        Ok(())
    }
}

impl WorkspaceRuntime {
    pub(crate) async fn resolve(
        workspace: &WorkspaceArgs,
        default_config_path: Option<PathBuf>,
        options: ResolveWorkspaceOptions,
    ) -> Result<Self> {
        let workdir = resolve_workdir(workspace.cwd.clone())?;
        let trust = resolve_session_trust(&workdir, workspace.trust, options.force_untrusted);
        let project_root = (trust == TrustDecision::Allowed).then_some(workdir.as_path());
        let mut lookup = workspace.provider.to_lookup(project_root);
        if options.clear_reasoning_effort {
            lookup.reasoning_effort_arg = None;
        }
        lookup.default_config_path = default_config_path;
        lookup.bundled_package_dirs = options.bundled_package_dirs;
        let mut runtime = resolve_provider(lookup).await?;
        runtime.extensions.resolve_plugins(&workdir, trust)?;
        let wire = build_wire_with_auth(
            runtime.subagent.active_provider.clone(),
            runtime.model.provider.clone(),
            Some(runtime.auth_registry.clone()),
        )?;
        Ok(Self {
            workdir,
            trust,
            runtime,
            wire,
        })
    }

    pub(crate) async fn start_plugins(
        &self,
        channels: PluginChannels,
        model_resolver: Option<Arc<dyn ModelResolver>>,
    ) -> Result<WorkspacePlugins> {
        let model_resolver = model_resolver.unwrap_or_else(|| {
            self.runtime
                .build_model_resolver(Arc::clone(&self.wire), self.runtime.model.reasoning_effort)
        });
        let (host_callback, hook_runner, clients) = spawn_plugins_and_hooks(PluginSpawnInputs {
            workdir: &self.workdir,
            plugin_workdir: Some(&self.workdir),
            plugins: &self.runtime.extensions.plugins,
            hooks: self.runtime.extensions.hooks.clone(),
            wire: &self.wire,
            wire_model: &self.runtime.model.wire_model,
            model_resolver: Some(model_resolver),
            hint_tx: channels.hint,
            lifecycle_tx: channels.lifecycle,
            task_event_tx: channels.task_event,
        })
        .await?;
        host_callback.set_trusted(Some(self.trust == TrustDecision::Allowed));
        self.runtime.auth_registry.sync_from_clients(&clients);
        Ok(WorkspacePlugins {
            host_callback,
            hook_runner,
            clients,
        })
    }

    pub(crate) fn empty_plugins(
        &self,
        channels: PluginChannels,
        model_resolver: Option<Arc<dyn ModelResolver>>,
    ) -> WorkspacePlugins {
        let model_resolver = model_resolver.unwrap_or_else(|| {
            self.runtime
                .build_model_resolver(Arc::clone(&self.wire), self.runtime.model.reasoning_effort)
        });
        let host_callback = Arc::new(
            WorkspaceHostCallback::new(
                self.workdir.clone(),
                Arc::clone(&self.wire),
                self.runtime.model.wire_model.clone(),
                Some(model_resolver),
                channels.hint,
            )
            .with_task_event_sender(channels.task_event),
        );
        host_callback.set_trusted(Some(self.trust == TrustDecision::Allowed));
        let hook_runner = HookRunner::new(self.runtime.extensions.hooks.clone());
        host_callback.set_hooks(hook_runner.clone());
        WorkspacePlugins {
            host_callback,
            hook_runner,
            clients: Vec::new(),
        }
    }

    pub(crate) async fn reload_extensions(
        &self,
        config_path: Option<&Path>,
        default_config_path: Option<&Path>,
    ) -> Result<WorkspaceExtensions> {
        let (mut loaded, path) = load_workspace_config(
            config_path.map(Path::to_path_buf),
            default_config_path.map(Path::to_path_buf),
            default_bundled_package_dirs(),
        )
        .await?;
        let mut extensions = WorkspaceExtensions::take_from(&mut loaded, path.as_deref())?;
        extensions
            .sandbox
            .clone_from(&self.runtime.extensions.sandbox);
        extensions.resolve_plugins(&self.workdir, self.trust)?;
        Ok(extensions)
    }

    pub(crate) async fn assemble_agent(
        &self,
        mut inputs: AssembleAgentInputs,
        requested_mode: Option<SessionMode>,
    ) -> Result<AssembledAgent> {
        let channels = std::mem::take(&mut inputs.channels);
        let plugins = self
            .start_plugins(channels, inputs.model_resolver.clone())
            .await?;
        let resolved = match resolve_initial_session_mode(
            requested_mode,
            self.runtime.extensions.session_mode,
            Some(plugins.hook_runner.has_permission_classifier()),
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                shutdown_plugins(&plugins.clients).await;
                return Err(err);
            }
        };
        let (prompt_sections, context_tags) = collect_plugin_prompt_sections(
            &plugins.clients,
            &self.workdir,
            self.trust,
            &inputs.agent_cfg.pinned_context,
        )
        .await;
        inputs.agent_cfg.preloaded_context_tags = context_tags;
        Ok(self.assemble_agent_with_plugins(
            inputs,
            plugins,
            prompt_sections,
            resolved.noninteractive_mode(),
        ))
    }

    pub(crate) fn assemble_agent_without_plugins(
        &self,
        mut inputs: AssembleAgentInputs,
        mode: SessionMode,
    ) -> AssembledAgent {
        let channels = std::mem::take(&mut inputs.channels);
        let plugins = self.empty_plugins(channels, inputs.model_resolver.clone());
        self.assemble_agent_with_plugins(inputs, plugins, Vec::new(), mode)
    }

    fn assemble_agent_with_plugins(
        &self,
        mut inputs: AssembleAgentInputs,
        plugins: WorkspacePlugins,
        prompt_sections: Vec<PromptSection>,
        mode: SessionMode,
    ) -> AssembledAgent {
        inputs.agent_cfg.session_mode = mode;
        *write_unpoisoned(&plugins.host_callback.session_mode_handle()) = mode;

        if let Some(handler) = &inputs.permission_handler {
            plugins
                .host_callback
                .set_permission_handler(Arc::clone(handler));
        }
        plugins.host_callback.set_mailbox(inputs.mailbox.clone());

        let team = inputs.mailbox.as_ref().map(|mailbox| {
            let placeholder = AgentSpawner::new(
                Arc::clone(&self.wire),
                Arc::new(ToolRegistry::new()),
                &inputs.agent_cfg.model,
            );
            let mut handle = TeamHandle::with_mailbox(placeholder, Arc::clone(mailbox));
            if let Some(tx) = inputs.team_event_tx {
                handle = handle.with_event_sender(tx);
            }
            Arc::new(handle)
        });

        let profiles = Arc::new(self.runtime.subagent.profiles.clone());
        let model_resolver = inputs.model_resolver.unwrap_or_else(|| {
            self.runtime
                .build_model_resolver(Arc::clone(&self.wire), inputs.agent_cfg.reasoning_effort)
        });
        let max_parallel_tool_calls_handle =
            Agent::new_max_parallel_tool_calls_handle(inputs.agent_cfg.max_parallel_tool_calls);
        let (tools, spawner) = build_tool_registry(
            &plugins.clients,
            self.runtime.active_profile(),
            SubagentWiring {
                wire: &self.wire,
                wire_model: &inputs.agent_cfg.model,
                max_turns: inputs.agent_cfg.max_turns,
                max_stop_blocks: inputs.agent_cfg.max_stop_blocks,
                max_parallel_tool_calls: inputs.agent_cfg.max_parallel_tool_calls,
                max_parallel_tool_calls_handle: Some(Arc::clone(&max_parallel_tool_calls_handle)),
                trusted: Some(self.trust == TrustDecision::Allowed),
                hooks: &plugins.hook_runner,
                model_resolver,
                profiles,
                permission_handler: inputs.permission_handler.clone(),
                session_mode: Some(plugins.host_callback.session_mode_handle()),
                mailbox: inputs.mailbox,
                session_store: inputs.session_store,
                team: team.clone(),
            },
        );
        plugins.host_callback.set_tools(Arc::clone(&tools));
        plugins.host_callback.set_base_spawner(spawner);
        plugins.host_callback.set_team(team.clone());

        let attachment_resolver = build_attachment_resolver(
            self.runtime.extensions.attachments.clone(),
            self.runtime.model.catalog_model.clone(),
            &plugins.clients,
        );
        let mut agent = self.build_agent(BuildAgentInputs {
            workdir: self.workdir.clone(),
            trust: self.trust,
            agent_cfg: inputs.agent_cfg,
            explicit_system: inputs.explicit_system,
            tools,
            plugins: &plugins,
            prompt_sections,
            attachment_resolver,
        });
        agent = agent
            .with_shared_session_id(plugins.host_callback.session_id_handle())
            .with_session_mode_handle(plugins.host_callback.session_mode_handle())
            .with_max_parallel_tool_calls_handle(max_parallel_tool_calls_handle);
        if let Some(handler) = inputs.permission_handler {
            agent = agent.with_permission_handler(handler);
        }

        AssembledAgent {
            agent,
            plugins: plugins.clients,
            host_callback: plugins.host_callback,
            team,
        }
    }

    pub(crate) async fn prepare_plugins(
        &self,
        host_callback: Arc<WorkspaceHostCallback>,
        lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
        reloaded_extensions: Option<WorkspaceExtensions>,
        pinned_context: &[String],
    ) -> PreparedWorkspacePlugins {
        let plugin_configs = reloaded_extensions
            .as_ref()
            .map_or(self.runtime.extensions.plugins.as_slice(), |ext| {
                ext.plugins.as_slice()
            });
        let (spawned, failed) = spawn_plugins_best_effort(
            plugin_configs,
            Some(&self.workdir),
            host_callback,
            lifecycle_tx,
        )
        .await;
        let mut clients = Vec::with_capacity(spawned.len());
        let mut config_names = Vec::with_capacity(spawned.len());
        for (config_name, client) in spawned {
            config_names.push((client.manifest().name.clone(), config_name));
            clients.push(client);
        }
        let (plugin_prompt_sections, preloaded_context_tags) =
            collect_plugin_prompt_sections_by_plugin(
                &clients,
                &self.workdir,
                self.trust,
                pinned_context,
            )
            .await;
        PreparedWorkspacePlugins {
            clients,
            config_names,
            failed,
            plugin_prompt_sections,
            preloaded_context_tags,
            reloaded_hooks: reloaded_extensions.map(|ext| ext.hooks),
        }
    }

    pub(crate) async fn prepare_single_plugin(
        &self,
        target: &str,
        config_name_override: Option<&str>,
        host_callback: Arc<WorkspaceHostCallback>,
        lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
        plugins: &[PluginConfig],
        pinned_context: &[String],
    ) -> Result<PreparedSinglePlugin> {
        let Some(plugin_cfg) = find_plugin_config(plugins, target, config_name_override) else {
            bail!("plugin `{target}` is not configured");
        };
        let config_name = plugin_cfg.name.clone();
        match spawn_single_plugin(
            plugin_cfg,
            Some(&self.workdir),
            &host_callback,
            lifecycle_tx,
        )
        .await
        {
            Ok(client) => {
                let (prompt_sections, preloaded_context_tags) = collect_plugin_prompt_sections(
                    std::slice::from_ref(&client),
                    &self.workdir,
                    self.trust,
                    pinned_context,
                )
                .await;
                Ok(PreparedSinglePlugin {
                    config_name,
                    client: Ok(client),
                    prompt_sections,
                    preloaded_context_tags,
                })
            }

            Err(err) => Ok(PreparedSinglePlugin {
                config_name,
                client: Err(err.to_string()),
                prompt_sections: Vec::new(),
                preloaded_context_tags: Vec::new(),
            }),
        }
    }

    pub(crate) fn apply_prepared_plugins(
        &self,
        agent: &mut Agent,
        prepared: PreparedWorkspacePlugins,
        inputs: PluginApplyInputs<'_>,
    ) -> (Vec<Arc<PluginClient>>, Vec<(String, String)>) {
        let PreparedWorkspacePlugins {
            clients,
            failed,
            plugin_prompt_sections,
            preloaded_context_tags,
            reloaded_hooks,
            ..
        } = prepared;
        let prompt_sections = flatten_plugin_prompt_sections(&clients, &plugin_prompt_sections);
        agent.set_preloaded_context_tags(preloaded_context_tags);
        if let Some(hooks) = reloaded_hooks {
            agent.set_hooks(HookRunner::new(hooks));
        }
        self.rebuild_agent_plugins(agent, &clients, prompt_sections, inputs);
        (clients, failed)
    }

    pub(crate) fn rebuild_agent_plugins(
        &self,
        agent: &mut Agent,
        clients: &[Arc<PluginClient>],
        prompt_sections: Vec<PromptSection>,
        inputs: PluginApplyInputs<'_>,
    ) {
        self.runtime.auth_registry.sync_from_clients(clients);
        let active_profile = inputs.active_profile;
        let model_resolver = inputs.model_resolver.unwrap_or_else(|| {
            self.runtime
                .build_model_resolver_for_agent(agent, &self.wire, active_profile)
        });
        let catalog_model = agent
            .attachment_resolver()
            .map(|resolver| resolver.model().clone())
            .or_else(|| {
                self.runtime
                    .subagent
                    .catalog
                    .get(&agent.config().model)
                    .cloned()
            });
        let host_callback = inputs.host_callback;
        let team_for_cb = inputs.team.clone();
        let trusted = Some(self.trust == TrustDecision::Allowed);
        let model_name = agent.config().model.clone();
        rewire_agent_plugins(
            agent,
            RewireAgentPluginsInputs {
                workdir: self.workdir.clone(),
                trust: self.trust,
                command_hooks: agent.hooks().command_hooks().to_vec(),
                clients,
                profiles: Arc::new(self.runtime.subagent.profiles.clone()),
                active_profile,
                session_overlay: None,
                model_resolver,
                permission_handler: inputs.permission_handler,
                session_mode: host_callback.session_mode_handle(),
                mailbox: inputs.mailbox,
                session_store: inputs.session_store,
                team: inputs.team,
                prompt_sections,
                instruction_files: self.runtime.extensions.instruction_files.clone(),
                explicit_system: inputs.explicit_system.map(str::to_owned),
                prompt_dirs: self.runtime.extensions.prompt_dirs.clone(),
                attachments: self.runtime.extensions.attachments.clone(),
                catalog_model,
            },
            |hook_runner, tools, spawner, live_wire, model_resolver| {
                host_callback.update_reloaded_runtime(ReloadedRuntimeUpdate {
                    hooks: hook_runner.clone(),
                    tools: Arc::clone(tools),
                    base_spawner: spawner.clone(),
                    team: team_for_cb,
                    trusted,
                    wire: live_wire,
                    model: model_name,
                    model_resolver: Some(model_resolver),
                });
            },
        );
    }

    /// Creates a self-contained refresher that rebuilds tools, hooks, prompt sections, and
    /// host callback registrations for a single ACP session after a plugin manifest update.
    pub(crate) fn acp_session_plugin_refresher(
        &self,
        inputs: AcpSessionPluginRefresherInputs,
    ) -> AcpSessionPluginRefresher {
        AcpSessionPluginRefresher {
            session_id: inputs.session_id,
            workdir: inputs.workdir,
            trust: inputs.trust,
            profiles: inputs.profiles,
            session_mode: inputs.session_mode,
            permission_handler: inputs.permission_handler,
            model_resolver: inputs.model_resolver,
            mailbox: inputs.mailbox,
            team: inputs.team,
            session_store: inputs.session_store,
            host_callbacks: inputs.host_callbacks,
            clients: inputs.clients,
            cached_sections: inputs.cached_sections,
            session_overlay: inputs.session_overlay,
            extension_hooks: self.runtime.extensions.hooks.clone(),
            instruction_files: self.runtime.extensions.instruction_files.clone(),
            prompt_dirs: self.runtime.extensions.prompt_dirs.clone(),
            attachments: self.runtime.extensions.attachments.clone(),
            active_profile: self.runtime.active_profile().cloned(),
            explicit_system: inputs.explicit_system,
        }
    }

    pub(crate) fn build_agent(&self, inputs: BuildAgentInputs<'_>) -> Agent {
        let BuildAgentInputs {
            workdir,
            trust,
            mut agent_cfg,
            explicit_system,
            tools,
            plugins,
            prompt_sections,
            attachment_resolver,
        } = inputs;
        let active_profile = self.runtime.active_profile();
        let profile_system = active_profile.and_then(|profile| profile.system_prompt.clone());
        let (system, system_breakdown, system_refresher) =
            build_system_prompt_and_refresher(SystemPromptInputs {
                workdir: workdir.clone(),
                trust,
                model: Some(agent_cfg.model.clone()),
                instruction_files: self.runtime.extensions.instruction_files.clone(),
                explicit_system,
                profile_system,
                allowed_sections: active_profile.and_then(|profile| profile.sections.clone()),
                excluded_sections: active_profile
                    .map(|profile| profile.exclude_sections.clone())
                    .unwrap_or_default(),
                plugin_sections: prompt_sections,
                prompt_dirs: self.runtime.extensions.prompt_dirs.clone(),
            });
        agent_cfg.system = system;
        agent_cfg.system_breakdown = system_breakdown;
        let mut agent = attach_optional_plugins(
            Agent::new(
                Arc::clone(&self.wire),
                tools,
                ToolContext::new(workdir),
                agent_cfg,
            )
            .with_hooks(plugins.hook_runner.clone())
            .with_workspace_trust(trust == TrustDecision::Allowed)
            .with_system_refresher(system_refresher),
            &plugins.clients,
        );
        if let Some(resolver) = attachment_resolver {
            agent = agent.with_attachment_resolver(resolver);
        }
        agent
    }
}

pub(crate) fn start_peer_session_handle(
    mailbox: Arc<AgentMailbox>,
    session_id: String,
    cwd: PathBuf,
    title: Option<String>,
) -> Option<PeerSessionHandle> {
    let registry = match PeerRegistry::default_registry() {
        Ok(registry) => registry,
        Err(err) => {
            tracing::debug!(error = %err, "peer IPC disabled: failed to resolve registry path");
            return None;
        }
    };
    match PeerSessionHandle::start(registry, mailbox, ROOT_PEER_ID, session_id, cwd, title) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!(error = %err, "failed to start cross-process peer IPC listener");
            None
        }
    }
}

pub(crate) fn resolve_session_trust(
    workdir: &Path,
    trust_flag: bool,
    force_untrusted: bool,
) -> TrustDecision {
    if force_untrusted {
        return TrustDecision::Untrusted;
    }
    resolve_workspace_trust(workdir, trust_flag)
}

pub(crate) fn resolve_workspace_trust(workdir: &Path, trust_flag: bool) -> TrustDecision {
    if trust_flag {
        return TrustDecision::Allowed;
    }

    let Ok(store) = TrustStore::load_default() else {
        return TrustDecision::Untrusted;
    };

    if matches!(store.gate_project(workdir), Ok(TrustDecision::Allowed)) {
        TrustDecision::Allowed
    } else {
        TrustDecision::Untrusted
    }
}

pub(crate) fn prepare_workspace_trust_prompt(
    workdir: &Path,
    trust_flag: bool,
) -> Option<Vec<String>> {
    if trust_flag {
        return None;
    }

    let Ok(store) = TrustStore::load_default() else {
        return None;
    };

    prepare_workspace_trust_prompt_in_store(&store, workdir)
}

pub(crate) fn persist_workspace_trust(workdir: &Path) -> Result<()> {
    let mut store = TrustStore::load_default()?;
    persist_workspace_trust_in_store(&mut store, workdir)
}

fn prepare_workspace_trust_prompt_in_store(
    store: &TrustStore,
    workdir: &Path,
) -> Option<Vec<String>> {
    if matches!(store.gate_project(workdir), Ok(TrustDecision::Allowed)) {
        return None;
    }

    let detected_items = detect_project_local_surfaces(workdir);
    if detected_items.is_empty() {
        return None;
    }

    Some(detected_items)
}

fn persist_workspace_trust_in_store(store: &mut TrustStore, workdir: &Path) -> Result<()> {
    store.trust(workdir)?;
    store.save()?;
    Ok(())
}

fn detect_project_local_surfaces(workdir: &Path) -> Vec<String> {
    let dot_ox = workdir.join(".ox");
    let mut surfaces: Vec<String> = [
        ("AGENTS.md", workdir.join("AGENTS.md").is_file()),
        (
            ".agents/skills/",
            workdir.join(".agents").join("skills").is_dir(),
        ),
        (".ox/skills/", dot_ox.join("skills").is_dir()),
        (".ox/profiles/", dot_ox.join("profiles").is_dir()),
        (".ox/prompts/", dot_ox.join("prompts").is_dir()),
        (".ox/models.toml", dot_ox.join("models.toml").is_file()),
    ]
    .into_iter()
    .filter(|&(_, present)| present)
    .map(|(label, _)| label.to_owned())
    .collect();

    for filename in official_plugin_project_config_files() {
        if dot_ox.join(filename).is_file() {
            surfaces.push(format!(".ox/{filename}"));
        }
    }

    surfaces
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, RwLock};

    use async_trait::async_trait;
    use ox_core::agent::{Agent, AgentConfig, PermissionHandler, PermissionRequest};
    use ox_core::client::ReasoningEffort;
    use ox_core::hooks::{HookRunner, PermissionDecision};
    use ox_core::message::ToolSpec;
    use ox_core::permissions::SessionMode;
    use ox_core::plugin::{
        HOST_METHOD_INVOKE_TOOL, HostCallback as _, HostInvokeToolResult, PluginCommandContext,
        PluginCommandOutput, PluginCommandOutputMode, PluginManifest,
    };
    use ox_core::prompt::PromptSection;
    use ox_core::subagent::{AgentSpawner, ModelResolver, ResolvedModelTarget, SpawnError};
    use ox_core::test_support::{ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL};
    use ox_core::tools::{ToolContext, ToolRegistry};
    use ox_core::trust::{TrustDecision, TrustStore};
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        AcpSessionPluginRefresher, SessionCallbackSet, SessionContextUpdate, WorkspaceHostCallback,
        persist_workspace_trust_in_store, prepare_workspace_trust_prompt,
        prepare_workspace_trust_prompt_in_store,
    };

    struct AllowAllPermissions;

    #[async_trait]
    impl PermissionHandler for AllowAllPermissions {
        async fn check(&self, _request: &PermissionRequest<'_>) -> PermissionDecision {
            PermissionDecision::Allow
        }
    }

    struct FixedModelResolver {
        wire: Arc<dyn ox_core::client::Wire>,
    }

    impl ModelResolver for FixedModelResolver {
        fn resolve(
            &self,
            _provider: Option<&str>,
            _model: Option<&str>,
            _reasoning_effort: Option<ReasoningEffort>,
        ) -> Result<ResolvedModelTarget, SpawnError> {
            Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.wire),
                model: TEST_MODEL.to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                catalog_model: None,
                resolution: ox_core::subagent::ModelResolution::Inherited,
            })
        }
    }

    #[test]
    fn workspace_trust_prompt_gates_on_surfaces_and_persists_trust() {
        let dir = TempDir::new().expect("create temp workspace");
        let trust_file = dir.path().join("trusted.toml");
        let mut store = TrustStore::load(&trust_file).expect("load empty trust store");

        // Empty workspace has no project-local surfaces to gate.
        assert_eq!(
            prepare_workspace_trust_prompt_in_store(&store, dir.path()),
            None
        );

        std::fs::write(dir.path().join("AGENTS.md"), "# repo").expect("write AGENTS.md");
        std::fs::create_dir_all(dir.path().join(".ox").join("skills")).expect("create skills dir");
        std::fs::write(dir.path().join(".ox").join("mcp.toml"), "[servers]\n")
            .expect("write mcp.toml");

        let detected = prepare_workspace_trust_prompt_in_store(&store, dir.path())
            .expect("untrusted workspace with project-local surfaces should prompt");
        assert_eq!(detected, vec!["AGENTS.md", ".ox/skills/", ".ox/mcp.toml"]);

        // Explicit --trust skips the prompt without loading or writing trusted.toml.
        assert_eq!(prepare_workspace_trust_prompt(dir.path(), true), None);

        // Persisting trust writes trusted.toml and suppresses subsequent prompts.
        persist_workspace_trust_in_store(&mut store, dir.path()).expect("persist workspace trust");
        assert!(store.is_trusted(dir.path()).expect("check trusted"));
        assert_eq!(
            prepare_workspace_trust_prompt_in_store(&store, dir.path()),
            None
        );

        let reloaded = TrustStore::load(&trust_file).expect("reload trust store");
        assert!(reloaded.is_trusted(dir.path()).expect("persisted trust"));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "test fixture wires two scripted plugins for refresher coverage"
    )]
    async fn connect_refresher_test_plugins(
        dir: &std::path::Path,
    ) -> (
        Arc<ox_core::plugin::PluginClient>,
        Arc<ox_core::plugin::PluginClient>,
    ) {
        let updated_dyn_manifest = PluginManifest {
            capabilities: ox_core::plugin::PluginCapabilities {
                dynamic_prompt_sections: true,
                ..ox_core::plugin::PluginCapabilities::default()
            },
            tools: vec![ToolSpec {
                name: "dyn_tool".to_owned(),
                description: "Dynamically refreshed tool".to_owned(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                parallel_safe: false,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            }],
            prompt_sections: vec![PromptSection::new("dyn", "stale manifest fallback")],
            ..PluginManifest::new("dyn", "0.1.0")
        };
        let dyn_manifest_for_cmd = updated_dyn_manifest.clone();
        let dyn_client = Arc::new(
            ScriptedPlugin::new(PluginManifest::new("dyn", "0.1.0"))
                .on_request("initialize", |_| {
                    let mut val = serde_json::to_value(PluginManifest::new("dyn", "0.1.0"))
                        .expect("serialize dyn manifest");
                    val["capabilities"] = json!({ "dynamic_prompt_sections": true });
                    ScriptedReply::Result(val)
                })
                .on_request("command/invoke", move |_| {
                    ScriptedReply::Result(
                        serde_json::to_value(PluginCommandOutput {
                            content: "refreshed".to_owned(),
                            description: None,
                            mode: PluginCommandOutputMode::Markdown,
                            view: None,
                            manifest: Some(dyn_manifest_for_cmd.clone()),
                            context_tags: Vec::new(),
                        })
                        .expect("serialize command output"),
                    )
                })
                .on_request("tool/call", |_| {
                    ScriptedReply::Result(json!({ "content": "dyn-ok", "is_error": false }))
                })
                .connect()
                .await
                .expect("connect dyn plugin"),
        );

        let updated_static_manifest = PluginManifest {
            prompt_sections: vec![PromptSection::new("static", "static v2 manifest section")],
            ..PluginManifest::new("static_only", "0.1.0")
        };
        let static_manifest_for_cmd = updated_static_manifest.clone();
        let static_client = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                prompt_sections: vec![PromptSection::new("static", "static v1 manifest section")],
                ..PluginManifest::new("static_only", "0.1.0")
            })
            .on_request("initialize", |_| {
                let mut val = serde_json::to_value(PluginManifest {
                    prompt_sections: vec![PromptSection::new(
                        "static",
                        "static v1 manifest section",
                    )],
                    ..PluginManifest::new("static_only", "0.1.0")
                })
                .expect("serialize static manifest");
                val["capabilities"] = json!({ "dynamic_prompt_sections": false });
                ScriptedReply::Result(val)
            })
            .on_request("command/invoke", move |_| {
                ScriptedReply::Result(
                    serde_json::to_value(PluginCommandOutput {
                        content: "refreshed static".to_owned(),
                        description: None,
                        mode: PluginCommandOutputMode::Markdown,
                        view: None,
                        manifest: Some(static_manifest_for_cmd.clone()),
                        context_tags: Vec::new(),
                    })
                    .expect("serialize static command output"),
                )
            })
            .connect()
            .await
            .expect("connect static plugin"),
        );

        let cmd_ctx = PluginCommandContext {
            cwd: Some(dir.to_path_buf()),
            ..PluginCommandContext::default()
        };
        _ = dyn_client
            .invoke_command("refresh", "", &cmd_ctx, Some(true))
            .await
            .expect("invoke dyn refresh");
        _ = static_client
            .invoke_command("refresh", "", &cmd_ctx, Some(true))
            .await
            .expect("invoke static refresh");
        (dyn_client, static_client)
    }

    async fn build_acp_refresher_fixture(
        dir: &std::path::Path,
    ) -> (
        Agent,
        AcpSessionPluginRefresher,
        Arc<WorkspaceHostCallback>,
        Arc<dyn ox_core::client::Wire>,
        Arc<ox_core::plugin::PluginClient>,
        Arc<ox_core::plugin::PluginClient>,
    ) {
        let wire: Arc<dyn ox_core::client::Wire> = Arc::new(ScriptedWire::from_turns([]));
        let model_resolver: Arc<dyn ModelResolver> = Arc::new(FixedModelResolver {
            wire: Arc::clone(&wire),
        });
        let permission_handler: Arc<dyn PermissionHandler> = Arc::new(AllowAllPermissions);
        let session_mode = Arc::new(RwLock::new(SessionMode::Auto));
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir.to_path_buf(),
            Arc::clone(&wire),
            TEST_MODEL.to_owned(),
            Some(Arc::clone(&model_resolver)),
            None,
        ));
        let empty_tools = Arc::new(ToolRegistry::new());
        let base_spawner = AgentSpawner::new(
            Arc::clone(&wire),
            Arc::clone(&empty_tools),
            TEST_MODEL.to_owned(),
        );
        for session_id in ["s-active", "s-other"] {
            host_callback.register_session(
                session_id.to_owned(),
                SessionContextUpdate {
                    workdir: dir.to_path_buf(),
                    trusted: Some(true),
                    hooks: ox_core::hooks::HookRunner::default(),
                    wire: Arc::clone(&wire),
                    model: TEST_MODEL.to_owned(),
                    model_resolver: Some(Arc::clone(&model_resolver)),
                    tools: Arc::clone(&empty_tools),
                    base_spawner: base_spawner.clone(),
                    team: None,
                    mailbox: None,
                    subagent_permission_handler: None,
                    session_mode: Arc::clone(&session_mode),
                },
                Arc::clone(&permission_handler),
            );
        }
        *host_callback
            .session_id_handle()
            .write()
            .expect("lock session id") = Some("s-active".to_owned());

        let (dyn_client, static_client) = connect_refresher_test_plugins(dir).await;
        let cached_sections = BTreeMap::from([
            (
                "dyn".to_owned(),
                vec![PromptSection::new("dyn", "cached dynamic v1")],
            ),
            (
                "static_only".to_owned(),
                vec![PromptSection::new("static", "static v1 manifest section")],
            ),
        ]);
        let agent = Agent::new(
            Arc::clone(&wire),
            Arc::clone(&empty_tools),
            ToolContext::new(dir.to_path_buf()),
            AgentConfig::new(TEST_MODEL),
        );
        let refresher = AcpSessionPluginRefresher {
            session_id: "s-active".to_owned(),
            workdir: dir.to_path_buf(),
            trust: TrustDecision::Allowed,
            profiles: Arc::new(BTreeMap::new()),
            session_mode,
            permission_handler,
            model_resolver,
            mailbox: None,
            team: None,
            session_store: None,
            host_callbacks: SessionCallbackSet::single(Arc::clone(&host_callback)),
            clients: vec![Arc::clone(&dyn_client), Arc::clone(&static_client)],
            cached_sections,
            session_overlay: super::SessionToolOverlay::default(),
            extension_hooks: Vec::new(),
            instruction_files: Vec::new(),
            prompt_dirs: Vec::new(),
            attachments: ox_core::config::AttachmentsConfig::default(),
            active_profile: None,
            explicit_system: None,
        };
        (
            agent,
            refresher,
            host_callback,
            wire,
            dyn_client,
            static_client,
        )
    }

    #[tokio::test]
    async fn acp_session_plugin_refresher_rebuilds_tools_preserves_dynamic_sections_and_updates_session_callback()
     {
        let dir = TempDir::new().expect("create temp workspace");
        let (mut agent, mut refresher, host_callback, wire, dyn_client, static_client) =
            build_acp_refresher_fixture(dir.path()).await;

        // Refreshing a non-dynamic plugin with `None` updates its manifest sections while
        // preserving the sibling plugin's cached dynamic sections and wiring refreshed tools.
        refresher.refresh(&mut agent, "static_only", None);

        assert!(
            agent.tools().get("dyn_tool").is_some(),
            "refreshed plugin tool must be registered on agent"
        );
        let system_v1 = agent
            .config()
            .system
            .clone()
            .expect("system prompt should be assembled");
        assert!(system_v1.contains("cached dynamic v1"));
        assert!(system_v1.contains("static v2 manifest section"));
        assert!(!system_v1.contains("stale manifest fallback"));

        let active_invoke: HostInvokeToolResult = serde_json::from_value(
            host_callback
                .handle_request(
                    HOST_METHOD_INVOKE_TOOL,
                    json!({ "name": "dyn_tool", "arguments": {} }),
                )
                .await
                .expect("active session host callback should expose refreshed tool"),
        )
        .expect("deserialize invoke result");
        assert_eq!(active_invoke.content, "dyn-ok");

        // Refreshing a dynamic-capable plugin with `Some(sections)` replaces its cached section,
        // while a subsequent `None` (e.g. failed dynamic query) retains the cached dynamic section.
        refresher.refresh(
            &mut agent,
            "dyn",
            Some(vec![PromptSection::new("dyn", "cached dynamic v2")]),
        );
        assert!(
            agent
                .config()
                .system
                .as_deref()
                .is_some_and(|s| s.contains("cached dynamic v2"))
        );

        refresher.refresh(&mut agent, "dyn", None);
        let system_v2 = agent.config().system.as_deref().unwrap_or_default();
        assert!(system_v2.contains("cached dynamic v2"));
        assert!(!system_v2.contains("stale manifest fallback"));

        // Updating tools for a non-active session must not overwrite active callback state.
        let inactive_tools = Arc::new(ToolRegistry::new());
        let inactive_spawner = AgentSpawner::new(
            Arc::clone(&wire),
            Arc::clone(&inactive_tools),
            TEST_MODEL.to_owned(),
        );
        host_callback.set_tools_for_session(
            "s-other",
            HookRunner::new(Vec::new()),
            inactive_tools,
            inactive_spawner,
        );
        let still_active: HostInvokeToolResult = serde_json::from_value(
            host_callback
                .handle_request(
                    HOST_METHOD_INVOKE_TOOL,
                    json!({ "name": "dyn_tool", "arguments": {} }),
                )
                .await
                .expect("inactive session refresh must not clobber active session tools"),
        )
        .expect("deserialize invoke result");
        assert_eq!(still_active.content, "dyn-ok");

        _ = dyn_client.shutdown().await;
        _ = static_client.shutdown().await;
    }
}
