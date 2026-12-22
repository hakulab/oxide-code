//! Workspace trust gating, skill discovery, system prompt assembly, and plugin / tool wiring.

mod callback;
mod plugins;
mod prompt;

use std::collections::BTreeMap;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use ox_core::agent::{Agent, AgentConfig, PermissionHandler};
use ox_core::attachments::AttachmentResolver;
use ox_core::client::{Wire, build_wire};
use ox_core::hooks::HookRunner;
use ox_core::mailbox::{AgentMailbox, PeerRegistry, PeerSessionHandle, ROOT_PEER_ID};
use ox_core::plugin::{
    PluginClient, PluginHint, PluginLifecycleEvent, PluginManager, PluginTaskEvent,
};
use ox_core::prompt::PromptSection;
use ox_core::session::SessionStore;
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{AgentSpawner, ModelResolver, TeamEvent, TeamHandle};
use ox_core::tools::{ToolContext, ToolRegistry};
use ox_core::trust::{TrustDecision, TrustStore};
use ox_sys::sync::write_unpoisoned;
use tokio::sync::mpsc;

use self::callback::ReloadedRuntimeUpdate;
pub(crate) use self::callback::{SessionContextUpdate, WorkspaceHostCallback};
use self::plugins::{
    PluginSpawnInputs, attach_optional_plugins, find_plugin_config, spawn_plugins_and_hooks,
    spawn_plugins_best_effort, spawn_single_plugin,
};
pub(crate) use self::plugins::{
    SubagentWiring, build_attachment_resolver, build_tool_registry, collect_plugin_prompt_sections,
    collect_plugin_prompt_sections_by_plugin, flatten_plugin_prompt_sections,
    fold_configured_plugins, merge_inline_plugin_tables, resolve_effective_plugins,
    resolve_official_plugin_binary, shutdown_plugins,
};
use self::prompt::{SystemPromptInputs, build_system_prompt_and_refresher};
pub(crate) use self::prompt::{collect_skill_roots, discover_skills};
use crate::WorkspaceArgs;
use crate::runtime::{ResolvedRuntime, resolve_provider, resolve_workdir};

pub(crate) struct WorkspacePlugins {
    pub(crate) host_callback: Arc<WorkspaceHostCallback>,
    pub(crate) hook_runner: HookRunner,
    pub(crate) clients: Vec<Arc<PluginClient>>,
    pub(crate) prompt_sections: Vec<PromptSection>,
    pub(crate) attachment_resolver: Option<Arc<AttachmentResolver>>,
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
    pub(crate) skills: Arc<SkillRegistry>,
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
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) skills: Arc<SkillRegistry>,
    pub(crate) plugins: &'a WorkspacePlugins,
    pub(crate) prompt_sections: Vec<PromptSection>,
}

pub(crate) struct PreparedWorkspacePlugins {
    pub(crate) clients: Vec<Arc<PluginClient>>,
    pub(crate) config_names: Vec<(String, String)>,
    pub(crate) failed: Vec<(String, String)>,
    pub(crate) plugin_prompt_sections: BTreeMap<String, Vec<PromptSection>>,
}

pub(crate) struct PreparedSinglePlugin {
    pub(crate) config_name: String,
    pub(crate) client: Result<Arc<PluginClient>, String>,
    pub(crate) prompt_sections: Vec<PromptSection>,
}

pub(crate) struct AcpSessionPluginRefresherInputs {
    pub(crate) session_id: String,
    pub(crate) workdir: PathBuf,
    pub(crate) trust: TrustDecision,
    pub(crate) skills: Arc<SkillRegistry>,
    pub(crate) profiles: Arc<std::collections::BTreeMap<String, ox_core::config::AgentProfile>>,
    pub(crate) session_mode: Arc<std::sync::RwLock<ox_core::permissions::SessionMode>>,
    pub(crate) permission_handler: Arc<dyn PermissionHandler>,
    pub(crate) model_resolver: Arc<dyn ModelResolver>,
    pub(crate) session_store: Option<Arc<std::sync::Mutex<ox_core::session::SessionStore>>>,
    pub(crate) host_callback: Arc<WorkspaceHostCallback>,
    pub(crate) clients: Vec<Arc<PluginClient>>,
    pub(crate) cached_sections: std::collections::HashMap<String, Vec<PromptSection>>,
    pub(crate) explicit_system: Option<String>,
}

pub(crate) struct AcpSessionPluginRefresher {
    session_id: String,
    workdir: PathBuf,
    trust: TrustDecision,
    skills: Arc<SkillRegistry>,
    profiles: Arc<std::collections::BTreeMap<String, ox_core::config::AgentProfile>>,
    session_mode: Arc<std::sync::RwLock<ox_core::permissions::SessionMode>>,
    permission_handler: Arc<dyn PermissionHandler>,
    model_resolver: Arc<dyn ModelResolver>,
    session_store: Option<Arc<std::sync::Mutex<ox_core::session::SessionStore>>>,
    host_callback: Arc<WorkspaceHostCallback>,
    clients: Vec<Arc<PluginClient>>,
    cached_sections: std::collections::HashMap<String, Vec<PromptSection>>,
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
        if let Some(sections) = refreshed_prompt_sections {
            self.cached_sections
                .insert(plugin_name.to_owned(), sections);
        } else if let Some(client) = self
            .clients
            .iter()
            .find(|client| client.manifest().name == plugin_name)
            && !client
                .negotiated_protocol()
                .capabilities
                .dynamic_prompt_sections
        {
            self.cached_sections.insert(
                plugin_name.to_owned(),
                client.manifest().prompt_sections.clone(),
            );
        }

        let prompt_sections: Vec<PromptSection> = self
            .clients
            .iter()
            .flat_map(|client| {
                self.cached_sections
                    .get(&client.manifest().name)
                    .cloned()
                    .unwrap_or_else(|| client.manifest().prompt_sections.clone())
            })
            .collect();

        let hook_runner =
            HookRunner::new(self.extension_hooks.clone()).with_plugins(self.clients.clone());
        let live_wire = Arc::clone(agent.wire());
        let (tools, spawner) = build_tool_registry(
            &self.clients,
            &self.skills,
            self.active_profile.as_ref(),
            SubagentWiring {
                wire: &live_wire,
                wire_model: &agent.config().model,
                max_turns: agent.config().max_turns,
                max_stop_blocks: agent.config().max_stop_blocks,
                trusted: Some(self.trust == TrustDecision::Allowed),
                hooks: &hook_runner,
                model_resolver: Arc::clone(&self.model_resolver),
                profiles: Arc::clone(&self.profiles),
                permission_handler: Some(Arc::clone(&self.permission_handler)),
                session_mode: Some(Arc::clone(&self.session_mode)),
                mailbox: None,
                session_store: self.session_store.clone(),
                team: None,
            },
        );
        self.host_callback.set_tools_for_session(
            &self.session_id,
            hook_runner.clone(),
            Arc::clone(&tools),
            spawner,
        );

        let (system, system_breakdown, system_refresher) =
            build_system_prompt_and_refresher(SystemPromptInputs {
                workdir: self.workdir.clone(),
                trust: self.trust,
                model: Some(agent.config().model.clone()),
                instruction_files: self.instruction_files.clone(),
                explicit_system: self.explicit_system.clone().or_else(|| {
                    self.active_profile
                        .as_ref()
                        .and_then(|profile| profile.system_prompt.clone())
                }),
                skills: Arc::clone(&self.skills),
                plugin_sections: prompt_sections,
                prompt_dirs: self.prompt_dirs.clone(),
            });

        let catalog_model = agent
            .attachment_resolver()
            .map(|resolver| resolver.model().clone());
        let attachment_resolver =
            build_attachment_resolver(self.attachments.clone(), catalog_model, &self.clients);

        agent.set_tools(tools);
        agent.set_hooks(hook_runner);
        agent.set_plugins(
            (!self.clients.is_empty())
                .then(|| Arc::new(PluginManager::from_clients(self.clients.clone()))),
        );
        agent.set_attachment_resolver(attachment_resolver);
        agent.set_system_prompt(system, system_breakdown, Some(system_refresher));
    }
}

pub(crate) struct PluginApplyInputs<'a> {
    pub(crate) host_callback: &'a Arc<WorkspaceHostCallback>,
    pub(crate) skills: &'a Arc<SkillRegistry>,
    pub(crate) explicit_system: Option<&'a str>,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
    pub(crate) permission_handler: Option<Arc<dyn PermissionHandler>>,
    pub(crate) mailbox: Option<Arc<AgentMailbox>>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) team: Option<Arc<TeamHandle>>,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ResolveWorkspaceOptions {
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
        default_config_path: Option<PathBuf>,
        options: ResolveWorkspaceOptions,
    ) -> Result<Self> {
        let workdir = resolve_workdir(workspace.cwd.clone())?;
        let trust = resolve_workspace_trust(&workdir, workspace.trust, options.interactive);
        let project_root = (trust == TrustDecision::Allowed).then_some(workdir.as_path());
        let mut lookup = workspace.provider.to_lookup(project_root);
        if options.clear_reasoning_effort {
            lookup.reasoning_effort_arg = None;
        }
        lookup.default_config_path = default_config_path;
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
        let prompt_sections =
            collect_plugin_prompt_sections(&clients, &self.workdir, self.trust).await;
        let attachment_resolver = build_attachment_resolver(
            self.runtime.extensions.attachments.clone(),
            self.runtime.model.catalog_model.clone(),
            &clients,
        );
        Ok(WorkspacePlugins {
            host_callback,
            hook_runner,
            clients,
            prompt_sections,
            attachment_resolver,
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
        let attachment_resolver = build_attachment_resolver(
            self.runtime.extensions.attachments.clone(),
            self.runtime.model.catalog_model.clone(),
            &[],
        );
        WorkspacePlugins {
            host_callback,
            hook_runner,
            clients: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_resolver,
        }
    }

    pub(crate) async fn assemble_agent(
        &self,
        mut inputs: AssembleAgentInputs,
    ) -> Result<AssembledAgent> {
        let channels = std::mem::take(&mut inputs.channels);
        let plugins = self
            .start_plugins(channels, inputs.model_resolver.clone())
            .await?;
        Ok(self.assemble_agent_with_plugins(inputs, plugins))
    }

    pub(crate) fn assemble_agent_without_plugins(
        &self,
        mut inputs: AssembleAgentInputs,
    ) -> AssembledAgent {
        let channels = std::mem::take(&mut inputs.channels);
        let plugins = self.empty_plugins(channels, inputs.model_resolver.clone());
        self.assemble_agent_with_plugins(inputs, plugins)
    }

    fn assemble_agent_with_plugins(
        &self,
        mut inputs: AssembleAgentInputs,
        plugins: WorkspacePlugins,
    ) -> AssembledAgent {
        let default_mode = ox_core::permissions::SessionMode::default_for_classifier(
            plugins.hook_runner.has_permission_classifier(),
        );
        inputs.agent_cfg.session_mode = default_mode;
        *write_unpoisoned(&plugins.host_callback.session_mode_handle()) = default_mode;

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
        let (tools, spawner) = build_tool_registry(
            &plugins.clients,
            &inputs.skills,
            self.runtime.active_profile.as_ref(),
            SubagentWiring {
                wire: &self.wire,
                wire_model: &inputs.agent_cfg.model,
                max_turns: inputs.agent_cfg.max_turns,
                max_stop_blocks: inputs.agent_cfg.max_stop_blocks,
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

        let mut agent = self.build_agent(BuildAgentInputs {
            workdir: self.workdir.clone(),
            trust: self.trust,
            agent_cfg: inputs.agent_cfg,
            tools,
            skills: inputs.skills,
            plugins: &plugins,
            prompt_sections: plugins.prompt_sections.clone(),
        });
        agent = agent
            .with_shared_session_id(plugins.host_callback.session_id_handle())
            .with_session_mode_handle(plugins.host_callback.session_mode_handle());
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
    ) -> PreparedWorkspacePlugins {
        let (spawned, failed) = spawn_plugins_best_effort(
            &self.runtime.extensions.plugins,
            host_callback,
            lifecycle_tx,
        )
        .await;
        let mut clients = Vec::with_capacity(spawned.len());
        let mut config_names = Vec::with_capacity(spawned.len());
        let mut plugin_prompt_sections = BTreeMap::new();
        for (config_name, client) in spawned {
            let manifest_name = client.manifest().name.clone();
            let sections = collect_plugin_prompt_sections(
                std::slice::from_ref(&client),
                &self.workdir,
                self.trust,
            )
            .await;
            plugin_prompt_sections.insert(manifest_name.clone(), sections);
            config_names.push((manifest_name, config_name));
            clients.push(client);
        }
        PreparedWorkspacePlugins {
            clients,
            config_names,
            failed,
            plugin_prompt_sections,
        }
    }

    pub(crate) async fn prepare_single_plugin(
        &self,
        target: &str,
        config_name_override: Option<&str>,
        host_callback: Arc<WorkspaceHostCallback>,
        lifecycle_tx: Option<&mpsc::UnboundedSender<PluginLifecycleEvent>>,
    ) -> Result<PreparedSinglePlugin> {
        let Some(plugin_cfg) = find_plugin_config(
            &self.runtime.extensions.plugins,
            target,
            config_name_override,
        ) else {
            bail!("plugin `{target}` is not configured");
        };
        let config_name = plugin_cfg.name.clone();
        match spawn_single_plugin(plugin_cfg, &host_callback, lifecycle_tx).await {
            Ok(client) => {
                let prompt_sections = collect_plugin_prompt_sections(
                    std::slice::from_ref(&client),
                    &self.workdir,
                    self.trust,
                )
                .await;
                Ok(PreparedSinglePlugin {
                    config_name,
                    client: Ok(client),
                    prompt_sections,
                })
            }

            Err(err) => Ok(PreparedSinglePlugin {
                config_name,
                client: Err(err.to_string()),
                prompt_sections: Vec::new(),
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
            ..
        } = prepared;
        let prompt_sections = clients
            .iter()
            .flat_map(|client| {
                plugin_prompt_sections
                    .get(&client.manifest().name)
                    .into_iter()
                    .flatten()
                    .cloned()
            })
            .collect();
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
        let hook_runner =
            HookRunner::new(self.runtime.extensions.hooks.clone()).with_plugins(clients.to_vec());

        let live_wire = Arc::clone(agent.wire());
        let profiles = Arc::new(self.runtime.subagent.profiles.clone());
        let model_resolver = inputs.model_resolver.unwrap_or_else(|| {
            self.runtime
                .build_model_resolver_for_agent(agent, &self.wire)
        });
        let (tools, spawner) = build_tool_registry(
            clients,
            inputs.skills,
            self.runtime.active_profile.as_ref(),
            SubagentWiring {
                wire: &live_wire,
                wire_model: &agent.config().model,
                max_turns: agent.config().max_turns,
                max_stop_blocks: agent.config().max_stop_blocks,
                trusted: Some(self.trust == TrustDecision::Allowed),
                hooks: &hook_runner,
                model_resolver: Arc::clone(&model_resolver),
                profiles,
                permission_handler: inputs.permission_handler,
                session_mode: Some(inputs.host_callback.session_mode_handle()),
                mailbox: inputs.mailbox,
                session_store: inputs.session_store,
                team: inputs.team.clone(),
            },
        );
        inputs
            .host_callback
            .update_reloaded_runtime(ReloadedRuntimeUpdate {
                hooks: hook_runner.clone(),
                tools: Arc::clone(&tools),
                base_spawner: spawner,
                team: inputs.team,
                trusted: Some(self.trust == TrustDecision::Allowed),
                wire: live_wire,
                model: agent.config().model.clone(),
                model_resolver: Some(model_resolver),
            });

        let (system, system_breakdown, system_refresher) =
            build_system_prompt_and_refresher(SystemPromptInputs {
                workdir: self.workdir.clone(),
                trust: self.trust,
                model: Some(agent.config().model.clone()),
                instruction_files: self.runtime.extensions.instruction_files.clone(),
                explicit_system: inputs
                    .explicit_system
                    .or_else(|| {
                        self.runtime
                            .active_profile
                            .as_ref()
                            .and_then(|profile| profile.system_prompt.as_deref())
                    })
                    .map(str::to_owned),
                skills: Arc::clone(inputs.skills),
                plugin_sections: prompt_sections,
                prompt_dirs: self.runtime.extensions.prompt_dirs.clone(),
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
        let attachment_resolver = build_attachment_resolver(
            self.runtime.extensions.attachments.clone(),
            catalog_model,
            clients,
        );

        agent.set_tools(tools);
        agent.set_hooks(hook_runner);
        agent.set_plugins(
            (!clients.is_empty()).then(|| Arc::new(PluginManager::from_clients(clients.to_vec()))),
        );
        agent.set_attachment_resolver(attachment_resolver);
        agent.set_system_prompt(system, system_breakdown, Some(system_refresher));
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
            skills: inputs.skills,
            profiles: inputs.profiles,
            session_mode: inputs.session_mode,
            permission_handler: inputs.permission_handler,
            model_resolver: inputs.model_resolver,
            session_store: inputs.session_store,
            host_callback: inputs.host_callback,
            clients: inputs.clients,
            cached_sections: inputs.cached_sections,
            extension_hooks: self.runtime.extensions.hooks.clone(),
            instruction_files: self.runtime.extensions.instruction_files.clone(),
            prompt_dirs: self.runtime.extensions.prompt_dirs.clone(),
            attachments: self.runtime.extensions.attachments.clone(),
            active_profile: self.runtime.active_profile.clone(),
            explicit_system: inputs.explicit_system,
        }
    }

    pub(crate) fn build_agent(&self, inputs: BuildAgentInputs<'_>) -> Agent {
        let BuildAgentInputs {
            workdir,
            trust,
            mut agent_cfg,
            tools,
            skills,
            plugins,
            prompt_sections,
        } = inputs;
        let (system, system_breakdown, system_refresher) =
            build_system_prompt_and_refresher(SystemPromptInputs {
                workdir: workdir.clone(),
                trust,
                model: Some(agent_cfg.model.clone()),
                instruction_files: self.runtime.extensions.instruction_files.clone(),
                explicit_system: agent_cfg.system.clone(),
                skills: Arc::clone(&skills),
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
            .with_skills(skills)
            .with_workspace_trust(trust == TrustDecision::Allowed)
            .with_system_refresher(system_refresher),
            &plugins.clients,
        );
        if let Some(resolver) = plugins.attachment_resolver.clone() {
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
        "Trust workspace {} to load project-local AGENTS.md, skills, profiles, models, guard, MCP configs, and prompt overrides? [y/N] ",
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
