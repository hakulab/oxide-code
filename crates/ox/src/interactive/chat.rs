//! Interactive TUI chat entrypoint, wiring, and live plugin reloading.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use ox_core::agent::{Agent, PermissionHandler, steering_channel};
use ox_core::hooks::HookEvent;
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::permissions::SessionMode as PermissionSessionMode;
use ox_core::plugin::{
    PluginClient, PluginConfig, PluginHint, PluginLifecycleEvent, PluginTaskEvent,
};
use ox_core::prompt::PromptSection;
use ox_core::session::{INTERACTIVE_PLACEHOLDER_TITLE, SessionStore, generate_session_id};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{ConfigModelResolver, ModelResolver, TeamEvent, TeamHandle};
use ox_core::trust::TrustDecision;
use ox_sys::sync::lock_unpoisoned;
use ox_tui::{
    App, HintStore, HistoryStore, PluginReloadOutcome, PluginReloader, PreparedPlugins,
    SinglePluginReloadOutcome,
};
use tokio::sync::mpsc;

use super::WorkspaceDoctorRunner;
use super::tui_config::parse_tui_config;
use crate::ChatArgs;
use crate::doctor::DoctorArgs;
use crate::runtime::{ModelRuntime, resolve_default_config_path};
use crate::sessions::{SessionContext, SessionMode, open_optional_session_store, prepare_session};
use crate::workspace::{
    AssembleAgentInputs, PluginApplyInputs, PluginChannels, PreparedSinglePlugin,
    PreparedWorkspacePlugins, ResolveWorkspaceOptions, WorkspaceHostCallback, WorkspaceRuntime,
    discover_skills, resolve_initial_session_mode, shutdown_plugins, start_peer_session_handle,
};

pub(super) type ActivePlugins = Arc<Mutex<Vec<Arc<PluginClient>>>>;

pub(crate) async fn run_chat(chat: ChatArgs) -> Result<()> {
    let (agent, app, active_plugins) =
        Box::pin(build_chat_agent(chat, resolve_default_config_path(), true)).await?;
    let team = app.team().cloned();
    let result = Box::pin(ox_tui::run_tui(agent, app)).await;
    let latest_plugins = std::mem::take(&mut *lock_unpoisoned(&active_plugins));
    shutdown_team_and_plugins(team.as_ref(), &latest_plugins).await;
    result
}

async fn shutdown_team_and_plugins(team: Option<&Arc<TeamHandle>>, plugins: &[Arc<PluginClient>]) {
    if let Some(team) = team {
        _ = team.shutdown_all().await;
    }
    shutdown_plugins(plugins).await;
}

struct ChatStartupSessionMode {
    initial_mode: PermissionSessionMode,
    explicit: bool,
    requested_mode: Option<PermissionSessionMode>,
    auto_unavailable_warning: bool,
}

impl ChatStartupSessionMode {
    fn apply(self, app: App) -> App {
        let app = app.with_user_selected_session_mode(self.explicit);
        if let Some(mode) = self.requested_mode {
            app.with_requested_session_mode(mode)
        } else if self.auto_unavailable_warning {
            app.with_auto_mode_unavailable_notice()
        } else {
            app
        }
    }
}

fn resolve_chat_startup_session_mode(
    ws: &WorkspaceRuntime,
    cli_mode: Option<PermissionSessionMode>,
    has_plugins: bool,
) -> Result<ChatStartupSessionMode> {
    let has_command_classifier = ws
        .runtime
        .extensions
        .hooks
        .iter()
        .any(|hook| hook.event == HookEvent::PermissionRequest);
    if has_plugins
        && !has_command_classifier
        && matches!(
            cli_mode.or(ws.runtime.extensions.session_mode),
            Some(PermissionSessionMode::Auto)
        )
    {
        return Ok(ChatStartupSessionMode {
            initial_mode: PermissionSessionMode::Manual,
            explicit: false,
            requested_mode: Some(PermissionSessionMode::Auto),
            auto_unavailable_warning: false,
        });
    }
    let resolved = resolve_initial_session_mode(
        cli_mode,
        ws.runtime.extensions.session_mode,
        has_command_classifier,
    )?;
    Ok(ChatStartupSessionMode {
        initial_mode: resolved.mode,
        explicit: resolved.explicit,
        requested_mode: None,
        auto_unavailable_warning: resolved.warning.is_some(),
    })
}

pub(super) async fn build_chat_agent(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
    interactive: bool,
) -> Result<(Agent, App, ActivePlugins)> {
    let config_path = chat.workspace.provider.config.clone();
    let cli_mode = chat.workspace.mode;
    let session_mode = chat.session.to_mode()?;
    let (mut ws, skills, doctor_args) =
        resolve_chat_workspace(&chat, default_config_path.clone(), interactive).await?;
    let has_plugins = has_enabled_plugins(&ws);
    let startup_mode = resolve_chat_startup_session_mode(&ws, cli_mode, has_plugins)?;
    let hint_store = HintStore::open_default();
    let history_store = HistoryStore::open_default();
    let (permission_handler, permission_rx) = ox_tui::permission_channel();
    let permission_cache = permission_handler.session_cache();
    let permission_handler: Arc<dyn PermissionHandler> = permission_handler;
    let explicit_system = chat.workspace.provider.system;
    let agent_cfg = ws
        .runtime
        .agent_config(explicit_system.clone(), chat.workspace.max_turns);
    let session_store =
        open_optional_session_store(session_mode.as_ref(), chat.session.storage.session_db)?;
    let (plugin_channels, lifecycle_tx, team_event_tx, mut receivers) = init_chat_channels();
    let (mailbox, mailbox_notify) = init_root_mailbox();
    let config_model_resolver = ws
        .runtime
        .build_config_model_resolver(Arc::clone(&ws.wire), agent_cfg.reasoning_effort);
    let shared_model_resolver: Arc<dyn ModelResolver> = config_model_resolver.clone();
    let assembled = ws.assemble_agent_without_plugins(
        AssembleAgentInputs {
            agent_cfg,
            skills: Arc::clone(&skills),
            channels: plugin_channels,
            model_resolver: Some(Arc::clone(&shared_model_resolver)),
            permission_handler: Some(Arc::clone(&permission_handler)),
            mailbox: Some(Arc::clone(&mailbox)),
            session_store: session_store.clone(),
            team_event_tx: Some(team_event_tx),
        },
        Some(startup_mode.initial_mode),
    );
    let active_plugins: ActivePlugins = Arc::new(Mutex::new(assembled.plugins.clone()));
    if assembled.team.is_none() {
        receivers.team_event = None;
    }
    let setup = build_chat_app(
        &mut ws,
        config_model_resolver,
        assembled.plugins.clone(),
        receivers,
        &skills,
        hint_store,
        history_store,
    )
    .and_then(|app| {
        let app = configure_chat_app_runtime(
            app,
            &assembled.agent,
            assembled.team.as_ref(),
            permission_rx,
            permission_cache,
            Arc::clone(&mailbox),
            mailbox_notify,
        );
        attach_chat_session(
            startup_mode.apply(app),
            assembled.agent,
            session_store.clone(),
            session_mode.as_ref(),
            &ws.runtime.model.wire_model,
            &ws.workdir,
        )
    });
    let (app, agent, session_title) = match setup {
        Ok(attached) => attached,
        Err(err) => {
            shutdown_team_and_plugins(assembled.team.as_ref(), &assembled.plugins).await;
            return Err(err);
        }
    };
    let app = finalize_chat_app(app, &mailbox, &ws, session_title)
        .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
        .with_plugin_reloader(Arc::new(WorkspacePluginReloader {
            ws: Mutex::new(Arc::new(ws)),
            config_path,
            default_config_path,
            host_callback: assembled.host_callback,
            skills,
            explicit_system,
            model_resolver: shared_model_resolver,
            permission_handler: Some(permission_handler),
            mailbox: Some(mailbox),
            session_store,
            team: assembled.team,
            lifecycle_tx: Some(lifecycle_tx),
            active_plugins: Arc::clone(&active_plugins),
            manifest_to_config: Mutex::default(),
            plugin_prompt_sections: Mutex::default(),
        }))
        .with_startup_plugin_load(has_plugins);
    Ok((agent, app, active_plugins))
}

async fn resolve_chat_workspace(
    chat: &ChatArgs,
    default_config_path: Option<PathBuf>,
    interactive: bool,
) -> Result<(WorkspaceRuntime, Arc<SkillRegistry>, DoctorArgs)> {
    let ws = WorkspaceRuntime::resolve(
        &chat.workspace,
        default_config_path,
        ResolveWorkspaceOptions {
            interactive,
            clear_reasoning_effort: false,
        },
    )
    .await?;
    let skills = discover_skills(
        &ws.workdir,
        ws.trust,
        ws.runtime.extensions.user_skills_dir.as_deref(),
        &ws.runtime.extensions.package_skill_dirs,
    );
    let doctor_args = build_chat_doctor_args(chat, &ws);
    Ok((ws, skills, doctor_args))
}

fn configure_chat_app_runtime(
    app: App,
    agent: &Agent,
    team: Option<&Arc<TeamHandle>>,
    permission_rx: ox_tui::PermissionRequestReceiver,
    permission_cache: Arc<ox_core::permissions::SessionPermissionCache>,
    mailbox: Arc<AgentMailbox>,
    mailbox_notify: Arc<tokio::sync::Notify>,
) -> App {
    let mut app = app
        .with_permission_classifier(agent.hooks().has_permission_classifier())
        .with_session_mode(agent.session_mode())
        .with_permission_receiver(permission_rx)
        .with_permission_cache(permission_cache)
        .with_mailbox(mailbox, mailbox_notify);
    if let Some(team) = team {
        app = app.with_team(Arc::clone(team));
    }
    app
}

fn init_chat_channels() -> (
    PluginChannels,
    mpsc::UnboundedSender<PluginLifecycleEvent>,
    mpsc::UnboundedSender<TeamEvent>,
    ChatReceivers,
) {
    let (hint_tx, hint_rx) = mpsc::unbounded_channel();
    let (lifecycle_tx, lifecycle_rx) = mpsc::unbounded_channel();
    let (task_event_tx, task_event_rx) = mpsc::unbounded_channel();
    let (team_event_tx, team_event_rx) = mpsc::unbounded_channel();
    (
        PluginChannels {
            hint: Some(hint_tx),
            lifecycle: None,
            task_event: Some(task_event_tx),
        },
        lifecycle_tx,
        team_event_tx,
        ChatReceivers {
            hint: hint_rx,
            lifecycle: lifecycle_rx,
            task_event: task_event_rx,
            team_event: Some(team_event_rx),
        },
    )
}

fn build_chat_doctor_args(chat: &ChatArgs, ws: &WorkspaceRuntime) -> DoctorArgs {
    DoctorArgs {
        config: chat.workspace.provider.config.clone(),
        cwd: Some(ws.workdir.clone()),
        trust: ws.trust == TrustDecision::Allowed,
        session_db: chat.session.storage.session_db.clone(),
        stats_db: None,
        json: false,
    }
}

fn has_enabled_plugins(ws: &WorkspaceRuntime) -> bool {
    ws.runtime
        .extensions
        .plugins
        .iter()
        .any(PluginConfig::is_enabled)
}

fn finalize_chat_app(
    app: App,
    mailbox: &Arc<AgentMailbox>,
    ws: &WorkspaceRuntime,
    session_title: Option<String>,
) -> App {
    attach_peer_session_handle(app, mailbox, &ws.workdir, session_title)
}

fn attach_peer_session_handle(
    app: App,
    mailbox: &Arc<AgentMailbox>,
    workdir: &Path,
    session_title: Option<String>,
) -> App {
    let peer_session_id = app
        .session_id()
        .map_or_else(generate_session_id, str::to_owned);
    if let Some(handle) = start_peer_session_handle(
        Arc::clone(mailbox),
        peer_session_id,
        workdir.to_path_buf(),
        session_title,
    ) {
        app.with_peer_handle(handle)
    } else {
        app
    }
}

fn init_root_mailbox() -> (Arc<AgentMailbox>, Arc<tokio::sync::Notify>) {
    let mailbox = Arc::new(AgentMailbox::new());
    let (initial_steering_tx, _initial_steering_rx) = steering_channel();
    let notify = mailbox.register(ROOT_PEER_ID, initial_steering_tx);
    (mailbox, notify)
}

struct ChatReceivers {
    hint: mpsc::UnboundedReceiver<(String, PluginHint)>,
    lifecycle: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    task_event: mpsc::UnboundedReceiver<PluginTaskEvent>,
    team_event: Option<mpsc::UnboundedReceiver<TeamEvent>>,
}

fn build_chat_app(
    ws: &mut WorkspaceRuntime,
    model_resolver: Arc<ConfigModelResolver>,
    plugins: Vec<Arc<PluginClient>>,
    receivers: ChatReceivers,
    skills: &Arc<SkillRegistry>,
    hint_store: Option<HintStore>,
    history_store: Option<HistoryStore>,
) -> Result<App> {
    let parsed_tui = parse_tui_config(std::mem::take(&mut ws.runtime.tui))?;
    let model = &ws.runtime.model;
    let mut app = apply_optional_app_metadata(
        App::new(&model.wire_model)
            .with_provider(model.provider.wire.as_str())
            .with_model_resolver(model_resolver)
            .with_theme(parsed_tui.theme)
            .with_theme_name(parsed_tui.theme_name)
            .with_themes_dir(parsed_tui.themes_dir)
            .with_themes_dir_config_local(parsed_tui.themes_dir_is_config_local)
            .with_tui_config(parsed_tui.tui_config)
            .with_tui_layers(parsed_tui.tui_preset, parsed_tui.user_tui)
            .with_keymap(parsed_tui.keymap)
            .with_cwd(ws.workdir.display().to_string())
            .with_workspace_trust(ws.trust == TrustDecision::Allowed)
            .with_sandbox_enabled(ws.runtime.extensions.sandbox.enabled)
            .with_statusline(parsed_tui.statusline)
            .with_plugins(plugins)
            .with_plugin_hint_receiver(receivers.hint)
            .with_plugin_lifecycle_receiver(receivers.lifecycle)
            .with_plugin_task_event_receiver(receivers.task_event)
            .with_skills(skills)
            .with_attachment_max_bytes(ws.runtime.extensions.attachments.max_bytes),
        hint_store,
        history_store,
        model,
    );
    if let Some(rx) = receivers.team_event {
        app = app.with_team_event_receiver(rx);
    }
    Ok(app)
}

fn apply_optional_app_metadata(
    mut app: App,
    hint_store: Option<HintStore>,
    history_store: Option<HistoryStore>,
    model: &ModelRuntime,
) -> App {
    if let Some(hint_store) = hint_store {
        app = app.with_hint_store(hint_store);
    }
    if let Some(history_store) = history_store {
        app = app.with_history_store(history_store);
    }
    if let Some(key) = model.config_key.clone() {
        app = app.with_active_model_key(key);
    }
    if let Some(name) = model.display_name.clone() {
        app = app.with_model_display_name(name);
    }
    if let Some(window) = model.context_window {
        app = app.with_context_window(window);
    }
    if let Some(pricing) = model.pricing {
        app = app.with_model_pricing(pricing);
    }
    if let Some(effort) = model.reasoning_effort {
        app = app.with_reasoning_effort(effort);
    }
    app
}

pub(super) fn attach_chat_session(
    mut app: App,
    mut agent: Agent,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_mode: Option<&SessionMode>,
    wire_model: &str,
    workdir: &Path,
) -> Result<(App, Agent, Option<String>)> {
    let (Some(store), Some(session_mode)) = (session_store, session_mode) else {
        return Ok((app, agent, None));
    };
    if matches!(session_mode, SessionMode::New) {
        app = app.with_session_store(store);
        return Ok((app, agent, None));
    }
    if matches!(session_mode, SessionMode::Pick) {
        app = app.with_session_store(store);
        app.open_resume_from_store();
        return Ok((app, agent, None));
    }
    let session_ctx = SessionContext {
        model: wire_model,
        workdir,
        prompt: INTERACTIVE_PLACEHOLDER_TITLE,
    };
    let active = {
        let guard = lock_unpoisoned(&store);
        prepare_session(&guard, session_mode, &session_ctx, std::io::sink())?
    };
    if !active.prior_messages.is_empty() {
        app =
            app.with_messages_and_compaction(active.prior_messages, active.has_compaction_summary);
    }
    app = app.with_session_id(active.id.clone());
    agent = agent.with_session(store, active.id);
    Ok((app, agent, Some(active.title)))
}

struct WorkspacePluginReloader {
    ws: Mutex<Arc<WorkspaceRuntime>>,
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    host_callback: Arc<WorkspaceHostCallback>,
    skills: Arc<SkillRegistry>,
    explicit_system: Option<String>,
    model_resolver: Arc<dyn ModelResolver>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    mailbox: Option<Arc<AgentMailbox>>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    team: Option<Arc<TeamHandle>>,
    lifecycle_tx: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    active_plugins: ActivePlugins,
    manifest_to_config: Mutex<BTreeMap<String, String>>,
    plugin_prompt_sections: Mutex<BTreeMap<String, Vec<PromptSection>>>,
}

impl WorkspacePluginReloader {
    fn current_ws(&self) -> Arc<WorkspaceRuntime> {
        Arc::clone(&lock_unpoisoned(&self.ws))
    }

    fn swap_reloaded_extensions(
        &self,
        reloaded: Option<crate::runtime::WorkspaceExtensions>,
    ) -> Arc<WorkspaceRuntime> {
        let mut ws = lock_unpoisoned(&self.ws);
        if let Some(extensions) = reloaded {
            Arc::make_mut(&mut ws).runtime.extensions = extensions;
        }
        Arc::clone(&ws)
    }

    fn apply_inputs(&self) -> PluginApplyInputs<'_> {
        PluginApplyInputs {
            host_callback: &self.host_callback,
            skills: &self.skills,
            explicit_system: self.explicit_system.as_deref(),
            model_resolver: Some(Arc::clone(&self.model_resolver)),
            permission_handler: self.permission_handler.clone(),
            mailbox: self.mailbox.clone(),
            session_store: self.session_store.clone(),
            team: self.team.clone(),
        }
    }

    fn collect_cached_prompt_sections(&self, clients: &[Arc<PluginClient>]) -> Vec<PromptSection> {
        let sections = lock_unpoisoned(&self.plugin_prompt_sections);
        clients
            .iter()
            .flat_map(|client| {
                sections
                    .get(&client.manifest().name)
                    .into_iter()
                    .flatten()
                    .cloned()
            })
            .collect()
    }
}

#[async_trait]
impl PluginReloader for WorkspacePluginReloader {
    async fn prepare(&self, reload_config: bool) -> Result<PreparedPlugins> {
        let ws = self.current_ws();
        let reloaded_extensions = if reload_config {
            Some(
                ws.reload_extensions(
                    self.config_path.as_deref(),
                    self.default_config_path.as_deref(),
                )
                .await?,
            )
        } else {
            None
        };
        let prepared = ws
            .prepare_plugins(
                Arc::clone(&self.host_callback),
                self.lifecycle_tx.as_ref(),
                reloaded_extensions,
            )
            .await;
        Ok(PreparedPlugins::new(prepared))
    }

    fn apply(&self, agent: &mut Agent, prepared: PreparedPlugins) -> PluginReloadOutcome {
        let Ok(mut prepared) = prepared.downcast::<PreparedWorkspacePlugins>() else {
            return PluginReloadOutcome {
                plugins: Vec::new(),
                failed: vec![(
                    "plugins".to_owned(),
                    "internal error: mismatched prepared plugins payload".to_owned(),
                )],
            };
        };
        let ws = self.swap_reloaded_extensions(prepared.reloaded_extensions.take());
        let old_plugins = std::mem::take(&mut *lock_unpoisoned(&self.active_plugins));
        if !old_plugins.is_empty() {
            self.host_callback.fail_all_tasks("plugin reloaded");
            tokio::spawn(async move {
                shutdown_plugins(&old_plugins).await;
            });
        }
        {
            let mut map = lock_unpoisoned(&self.manifest_to_config);
            map.clear();
            for (manifest_name, config_name) in &prepared.config_names {
                map.insert(manifest_name.clone(), config_name.clone());
            }
        }
        lock_unpoisoned(&self.plugin_prompt_sections).clone_from(&prepared.plugin_prompt_sections);
        let (plugins, failed) = ws.apply_prepared_plugins(agent, prepared, self.apply_inputs());
        lock_unpoisoned(&self.active_plugins).clone_from(&plugins);
        PluginReloadOutcome { plugins, failed }
    }

    async fn prepare_one(&self, name: &str) -> Result<PreparedPlugins> {
        let ws = self.current_ws();
        let reloaded_extensions = Some(
            ws.reload_extensions(
                self.config_path.as_deref(),
                self.default_config_path.as_deref(),
            )
            .await?,
        );
        let config_override = lock_unpoisoned(&self.manifest_to_config).get(name).cloned();
        let prepared = ws
            .prepare_single_plugin(
                name,
                config_override.as_deref(),
                Arc::clone(&self.host_callback),
                self.lifecycle_tx.as_ref(),
                reloaded_extensions,
            )
            .await?;
        Ok(PreparedPlugins::new(prepared))
    }

    fn apply_one(
        &self,
        agent: &mut Agent,
        name: &str,
        prepared: PreparedPlugins,
    ) -> SinglePluginReloadOutcome {
        let Ok(mut prepared) = prepared.downcast::<PreparedSinglePlugin>() else {
            return SinglePluginReloadOutcome::Single {
                client: None,
                error: Some("internal error: mismatched prepared single plugin payload".to_owned()),
            };
        };
        let ws = self.swap_reloaded_extensions(prepared.reloaded_extensions.take());

        self.host_callback
            .fail_plugin_tasks(name, "plugin reloaded");

        let (old_client, clients, outcome) = match prepared.client {
            Ok(new_client) => {
                let new_name = new_client.manifest().name.clone();
                if new_name != name {
                    self.host_callback
                        .fail_plugin_tasks(&new_name, "plugin reloaded");
                }
                lock_unpoisoned(&self.manifest_to_config)
                    .insert(new_name.clone(), prepared.config_name);
                {
                    let mut sections = lock_unpoisoned(&self.plugin_prompt_sections);
                    _ = sections.remove(name);
                    sections.insert(new_name.clone(), prepared.prompt_sections);
                }
                let (old_client, clients) = {
                    let mut guard = lock_unpoisoned(&self.active_plugins);
                    let mut replaced = None;
                    if let Some(slot) = guard.iter_mut().find(|existing| {
                        let manifest = existing.manifest();
                        let existing_name = manifest.name.as_str();
                        existing_name == name || existing_name == new_name
                    }) {
                        replaced = Some(std::mem::replace(slot, Arc::clone(&new_client)));
                    } else {
                        guard.push(Arc::clone(&new_client));
                    }
                    (replaced, guard.clone())
                };
                (
                    old_client,
                    clients,
                    SinglePluginReloadOutcome::Single {
                        client: Some(new_client),
                        error: None,
                    },
                )
            }

            Err(err) => {
                _ = lock_unpoisoned(&self.plugin_prompt_sections).remove(name);
                let (removed, clients) = {
                    let mut guard = lock_unpoisoned(&self.active_plugins);
                    let removed = guard
                        .iter()
                        .position(|existing| existing.manifest().name == name)
                        .map(|idx| guard.remove(idx));
                    (removed, guard.clone())
                };
                (
                    removed,
                    clients,
                    SinglePluginReloadOutcome::Single {
                        client: None,
                        error: Some(err),
                    },
                )
            }
        };

        if let Some(old) = old_client {
            tokio::spawn(async move {
                _ = old.shutdown().await;
            });
        }
        let prompt_sections = self.collect_cached_prompt_sections(&clients);
        ws.rebuild_agent_plugins(agent, &clients, prompt_sections, self.apply_inputs());
        outcome
    }

    fn apply_service_restart(
        &self,
        agent: &mut Agent,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
        let clients = lock_unpoisoned(&self.active_plugins).clone();
        if let Some(sections) = refreshed_prompt_sections {
            lock_unpoisoned(&self.plugin_prompt_sections).insert(plugin_name.to_owned(), sections);
        } else if let Some(client) = clients
            .iter()
            .find(|client| client.manifest().name == plugin_name)
            && !client
                .negotiated_protocol()
                .capabilities
                .dynamic_prompt_sections
        {
            lock_unpoisoned(&self.plugin_prompt_sections).insert(
                plugin_name.to_owned(),
                client.manifest().prompt_sections.clone(),
            );
        }
        let prompt_sections = self.collect_cached_prompt_sections(&clients);
        self.current_ws().rebuild_agent_plugins(
            agent,
            &clients,
            prompt_sections,
            self.apply_inputs(),
        );
    }
}
