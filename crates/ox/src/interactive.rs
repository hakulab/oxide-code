//! Interactive TUI chat and ACP stdio server entrypoints.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use ox_acp::{AcpServerConfig, AcpSession, AcpSessionRequest};
use ox_core::agent::{Agent, PermissionHandler, steering_channel};
use ox_core::catalog::ModelCatalog;
use ox_core::client::ReasoningEffort;
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::plugin::{
    PluginClient, PluginConfig, PluginHint, PluginLifecycleEvent, PluginTaskEvent,
};
use ox_core::prompt::PromptSection;
use ox_core::session::{SessionLease, SessionStore, generate_session_id};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{
    ConfigModelResolver, ModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle,
};
use ox_core::trust::TrustDecision;
use ox_tui::{
    App, DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner, HintStore, Keymap,
    ModePolicySummary, PluginReloadOutcome, PluginReloader, PreparedPlugins,
    SinglePluginReloadOutcome, StatusLineConfig, Theme, TuiConfig, default_themes_dir,
    load_builtin_tui_preset, load_tui_preset_file, parse_keybindings_table, resolve_tui_config,
};
use tokio::sync::mpsc;

use crate::doctor::{CheckStatus, DoctorArgs, collect_report};
use crate::runtime::{
    ModelRuntime, RawTuiConfig, load_session_model_catalog, resolve_default_config_path,
    resolve_reasoning_effort, resolve_workdir,
};
use crate::sessions::{
    SessionContext, SessionMode, open_optional_session_store, open_shared_session_store,
    prepare_session,
};
use crate::workspace::{
    AssembleAgentInputs, BuildAgentInputs, PluginApplyInputs, PluginChannels, PreparedSinglePlugin,
    PreparedWorkspacePlugins, ResolveWorkspaceOptions, SessionContextUpdate, SubagentWiring,
    WorkspaceHostCallback, WorkspacePlugins, WorkspaceRuntime, build_attachment_resolver,
    build_tool_registry, collect_plugin_prompt_sections, discover_skills, resolve_workspace_trust,
    shutdown_plugins, start_peer_session_handle,
};
use crate::{AcpArgs, ChatArgs, lock_unpoisoned};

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

struct AcpSessionFactory {
    ws: WorkspaceRuntime,
    plugins: WorkspacePlugins,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_db: Option<PathBuf>,
    explicit_config: Option<PathBuf>,
    explicit_system: Option<String>,
    cli_reasoning_effort: Option<ReasoningEffort>,
    max_turns: Option<usize>,
    trust_flag: bool,
}

impl AcpSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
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
        let profiles = self.ws.runtime.subagent.profiles_for_workdir(project_root);
        let catalog = load_session_model_catalog(project_root, &self.ws.runtime.subagent.models)?;
        let reasoning_effort = self.resolve_session_reasoning_effort(&catalog);
        let default_target = self.resolve_session_default_target(&catalog, reasoning_effort);
        let config_model_resolver = self.ws.runtime.build_config_model_resolver_with_profiles(
            Arc::clone(&self.ws.wire),
            default_target.clone(),
            profiles.clone(),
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
        let prompt_sections =
            collect_plugin_prompt_sections(&self.plugins.clients, &workdir, trust_decision).await;
        let permission_handler = req.permission_handler;
        let (tools, spawner) = build_tool_registry(
            &self.plugins.clients,
            &skills,
            self.ws.runtime.active_profile.as_ref(),
            SubagentWiring {
                wire: &self.ws.wire,
                wire_model: &self.ws.runtime.model.wire_model,
                max_turns: agent_cfg.max_turns,
                max_stop_blocks: agent_cfg.max_stop_blocks,
                trusted: Some(is_trusted),
                hooks: &self.plugins.hook_runner,
                model_resolver: Arc::clone(&model_resolver),
                profiles: Arc::new(profiles),
                permission_handler: Some(Arc::clone(&permission_handler)),
                session_mode: Some(Arc::clone(&session_mode)),
                mailbox: None,
                session_store: self.session_store.clone(),
                team: None,
            },
        );
        let session_context = SessionContextUpdate {
            workdir: workdir.clone(),
            trusted: Some(is_trusted),
            tools: Arc::clone(&tools),
            base_spawner: spawner,
            session_mode: Arc::clone(&session_mode),
            wire: Arc::clone(&self.ws.wire),
            model: self.ws.runtime.model.wire_model.clone(),
            model_resolver: Some(model_resolver),
        };
        let mut agent = self
            .ws
            .build_agent(BuildAgentInputs {
                workdir,
                trust: trust_decision,
                agent_cfg,
                tools,
                skills,
                plugins: &self.plugins,
                prompt_sections,
            })
            .with_session_mode_handle(session_mode)
            .with_permission_handler(Arc::clone(&permission_handler));
        agent.set_attachment_resolver(build_attachment_resolver(
            self.ws.runtime.extensions.attachments.clone(),
            default_target.catalog_model,
            &self.plugins.clients,
        ));
        Ok(self.wrap_acp_session(
            agent,
            config_model_resolver,
            session_context,
            permission_handler,
            is_trusted,
            req.session_id,
        ))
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

    fn wrap_acp_session(
        &self,
        mut agent: Agent,
        config_model_resolver: Arc<ConfigModelResolver>,
        session_context: SessionContextUpdate,
        permission_handler: Arc<dyn PermissionHandler>,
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
        let unregister_guard = AcpSessionUnregisterGuard {
            host_callback: Arc::clone(&self.plugins.host_callback),
            session_id: session_id.clone(),
        };
        let mut session = AcpSession::new(agent)
            .with_model_resolver(config_model_resolver)
            .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
            .with_on_model_change(move |target| {
                let _keep_guard = &unregister_guard;
                model_host_callback.set_model_for_session(
                    &session_id,
                    Arc::clone(&target.wire),
                    target.model.clone(),
                );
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

struct AcpSessionUnregisterGuard {
    host_callback: Arc<WorkspaceHostCallback>,
    session_id: String,
}

impl Drop for AcpSessionUnregisterGuard {
    fn drop(&mut self) {
        self.host_callback.unregister_session(&self.session_id);
    }
}

type ActivePlugins = Arc<Mutex<Vec<Arc<PluginClient>>>>;

pub(crate) async fn run_chat(chat: ChatArgs) -> Result<()> {
    let (agent, app, active_plugins, session_lease) =
        Box::pin(build_chat_agent(chat, resolve_default_config_path(), true)).await?;
    let team = app.team().cloned();
    let result = Box::pin(ox_tui::run_tui(agent, app)).await;
    let latest_plugins = std::mem::take(&mut *lock_unpoisoned(&active_plugins));
    shutdown_team_and_plugins(team.as_ref(), &latest_plugins).await;
    drop(session_lease);
    result
}

async fn shutdown_team_and_plugins(team: Option<&Arc<TeamHandle>>, plugins: &[Arc<PluginClient>]) {
    if let Some(team) = team {
        _ = team.shutdown_all().await;
    }
    shutdown_plugins(plugins).await;
}

async fn build_chat_agent(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
    interactive: bool,
) -> Result<(Agent, App, ActivePlugins, Option<SessionLease>)> {
    let (mut ws, skills, doctor_args) =
        resolve_chat_workspace(&chat, default_config_path, interactive).await?;
    let hint_store = HintStore::open_default();
    let (permission_handler, permission_rx) = ox_tui::permission_channel();
    let permission_cache = permission_handler.session_cache();
    let permission_handler: Arc<dyn PermissionHandler> = permission_handler;
    let explicit_system = chat.workspace.provider.system;
    let agent_cfg = ws
        .runtime
        .agent_config(explicit_system.clone(), chat.workspace.max_turns);
    let session_mode = chat.session.to_mode();
    let session_store =
        open_optional_session_store(session_mode.as_ref(), chat.session.storage.session_db)?;
    let (plugin_channels, lifecycle_tx, team_event_tx, mut receivers) = init_chat_channels();
    let (mailbox, mailbox_notify) = init_root_mailbox();
    let config_model_resolver = ws
        .runtime
        .build_config_model_resolver(Arc::clone(&ws.wire), agent_cfg.reasoning_effort);
    let shared_model_resolver: Arc<dyn ModelResolver> = config_model_resolver.clone();
    let assembled = ws.assemble_agent_without_plugins(AssembleAgentInputs {
        agent_cfg,
        skills: Arc::clone(&skills),
        channels: plugin_channels,
        model_resolver: Some(Arc::clone(&shared_model_resolver)),
        permission_handler: Some(Arc::clone(&permission_handler)),
        mailbox: Some(Arc::clone(&mailbox)),
        session_store: session_store.clone(),
        team_event_tx: Some(team_event_tx),
    });
    let active_plugins: ActivePlugins = Arc::new(Mutex::new(assembled.plugins.clone()));
    let has_plugins = has_enabled_plugins(&ws);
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
            app,
            assembled.agent,
            session_store.clone(),
            session_mode.as_ref(),
            &ws.runtime.model.wire_model,
            &ws.workdir,
        )
    });
    let (app, agent, session_title, session_lease) = match setup {
        Ok(attached) => attached,
        Err(err) => {
            shutdown_team_and_plugins(assembled.team.as_ref(), &assembled.plugins).await;
            return Err(err);
        }
    };
    let app = finalize_chat_app(app, &mailbox, &ws, session_title)
        .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
        .with_plugin_reloader(Arc::new(WorkspacePluginReloader {
            ws: Arc::new(ws),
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
    Ok((agent, app, active_plugins, session_lease))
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
    team: Option<&Arc<ox_core::subagent::TeamHandle>>,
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
    attach_peer_session_handle(app, mailbox, &ws.workdir, session_title).with_mode_policy(
        ModePolicySummary {
            hooks: Vec::new(),
            guard_rules: collect_guard_rule_summaries(ws),
        },
    )
}

fn collect_guard_rule_summaries(ws: &WorkspaceRuntime) -> Vec<String> {
    collect_guard_rule_summaries_from_plugins(&ws.runtime.extensions.plugins, &ws.workdir)
}

fn collect_guard_rule_summaries_from_plugins(
    plugins: &[PluginConfig],
    workdir: &Path,
) -> Vec<String> {
    let mut summaries = Vec::new();
    for plugin in plugins {
        if !plugin.is_enabled() || !is_guard_plugin(plugin) {
            continue;
        }
        let mut explicit_rules = Vec::new();
        let mut file_edits_enabled = false;
        let mut auto_classifier_enabled = false;

        let GuardConfigPaths { configs, overlays } =
            extract_guard_config_paths(&plugin.command, workdir);
        for path in configs {
            extract_guard_rules_from_file(
                &path,
                &mut explicit_rules,
                &mut file_edits_enabled,
                &mut auto_classifier_enabled,
                false,
            );
        }
        extract_guard_rules_from_json(
            &plugin.config,
            &mut explicit_rules,
            &mut file_edits_enabled,
            &mut auto_classifier_enabled,
            false,
        );
        for path in overlays {
            extract_guard_rules_from_file(
                &path,
                &mut explicit_rules,
                &mut file_edits_enabled,
                &mut auto_classifier_enabled,
                true,
            );
        }

        if file_edits_enabled {
            summaries.push("file-edits (PermissionRequest)".to_owned());
        }
        summaries.extend(explicit_rules);
        if auto_classifier_enabled {
            summaries.push("auto-classifier (PermissionRequest)".to_owned());
        }
    }
    summaries
}

fn is_guard_plugin(plugin: &PluginConfig) -> bool {
    if plugin.name == "guard" || plugin.name == "ox-plugin-guard" {
        return true;
    }
    plugin
        .command
        .first()
        .and_then(|bin| Path::new(bin).file_name())
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name == "ox-plugin-guard")
}

#[derive(Default)]
struct GuardConfigPaths {
    configs: Vec<PathBuf>,
    overlays: Vec<PathBuf>,
}

fn extract_guard_config_paths(command: &[String], workdir: &Path) -> GuardConfigPaths {
    let Some(args) = command.get(1..) else {
        return GuardConfigPaths::default();
    };
    let mut result = GuardConfigPaths::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (is_overlay, raw) = if arg == "--config" || arg == "-c" {
            (false, iter.next().map(String::as_str))
        } else if let Some(val) = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-c="))
        {
            (false, Some(val))
        } else if arg == "--overlay" || arg == "-o" {
            (true, iter.next().map(String::as_str))
        } else if let Some(val) = arg
            .strip_prefix("--overlay=")
            .or_else(|| arg.strip_prefix("-o="))
        {
            (true, Some(val))
        } else {
            (false, None)
        };
        if let Some(raw_path) = raw {
            let path = PathBuf::from(raw_path);
            let resolved = if path.is_relative() {
                workdir.join(path)
            } else {
                path
            };
            if is_overlay {
                result.overlays.push(resolved);
            } else {
                result.configs.push(resolved);
            }
        }
    }
    result
}

fn extract_guard_rules_from_file(
    path: &Path,
    out: &mut Vec<String>,
    file_edits_enabled: &mut bool,
    auto_classifier_enabled: &mut bool,
    is_overlay: bool,
) {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(table) = raw.parse::<toml::Table>()
        && let Ok(value) = serde_json::to_value(&table)
    {
        extract_guard_rules_from_json(
            &value,
            out,
            file_edits_enabled,
            auto_classifier_enabled,
            is_overlay,
        );
    }
}

fn extract_guard_rules_from_json(
    value: &serde_json::Value,
    out: &mut Vec<String>,
    file_edits_enabled: &mut bool,
    auto_classifier_enabled: &mut bool,
    is_overlay: bool,
) {
    if let Some(entries) = value.get("rules").and_then(serde_json::Value::as_array) {
        for (idx, entry) in entries.iter().enumerate() {
            let Some(rule) = entry.as_object() else {
                continue;
            };
            let label = rule
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or_else(|| format!("#{}", idx + 1), str::to_owned);
            let event = rule
                .get("event")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("hook");
            out.push(format!("{label} ({event})"));
        }
    }
    apply_guard_preset_toggle(value, "file_edits", file_edits_enabled, is_overlay);
    apply_guard_preset_toggle(
        value,
        "auto_classifier",
        auto_classifier_enabled,
        is_overlay,
    );
}

fn apply_guard_preset_toggle(
    value: &serde_json::Value,
    section: &str,
    target: &mut bool,
    is_overlay: bool,
) {
    if let Some(enabled) = value
        .get(section)
        .and_then(|table| table.get("enabled"))
        .and_then(serde_json::Value::as_bool)
    {
        *target = if is_overlay {
            *target || enabled
        } else {
            enabled
        };
    }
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
            .with_statusline(parsed_tui.statusline)
            .with_plugins(plugins)
            .with_plugin_hint_receiver(receivers.hint)
            .with_plugin_lifecycle_receiver(receivers.lifecycle)
            .with_plugin_task_event_receiver(receivers.task_event)
            .with_skills(skills)
            .with_attachment_max_bytes(ws.runtime.extensions.attachments.max_bytes),
        hint_store,
        model,
    );
    if let Some(rx) = receivers.team_event {
        app = app.with_team_event_receiver(rx);
    }
    Ok(app)
}

struct ParsedTuiConfig {
    theme: Theme,
    theme_name: String,
    themes_dir: Option<PathBuf>,
    themes_dir_is_config_local: bool,
    tui_config: TuiConfig,
    tui_preset: Option<toml::Table>,
    user_tui: toml::Table,
    statusline: StatusLineConfig,
    keymap: Keymap,
}

fn parse_tui_config(mut raw: RawTuiConfig) -> Result<ParsedTuiConfig> {
    let location = raw
        .source_path
        .as_deref()
        .map_or_else(|| "configuration".to_owned(), |p| p.display().to_string());
    if let Some(other) = raw.tui.remove("preset") {
        bail!(
            "invalid `[tui]` configuration in {location}: `preset` must be a string, got {}",
            other.type_str()
        );
    }
    let theme = resolve_theme(raw.theme.as_deref())?;
    let theme_name = derive_theme_name(raw.theme.as_deref());
    let (themes_dir, themes_dir_is_config_local) = resolve_themes_dir(raw.source_path.as_deref());
    let preset = resolve_tui_preset(raw.preset.as_deref())?;
    let tui_config = resolve_tui_config(theme.tui_overrides(), preset.as_ref(), &raw.tui)
        .with_context(|| format!("invalid `[tui]` configuration in {location}"))?;
    let statusline = StatusLineConfig::from_toml_table(raw.statusline)
        .with_context(|| format!("invalid `[statusline]` configuration in {location}"))?;
    let keybindings = parse_keybindings_table(raw.keybindings)
        .with_context(|| format!("invalid `[keybindings]` configuration in {location}"))?;
    let keymap = Keymap::from_config(&keybindings)?;
    Ok(ParsedTuiConfig {
        theme,
        theme_name,
        themes_dir,
        themes_dir_is_config_local,
        tui_config,
        tui_preset: preset,
        user_tui: raw.tui,
        statusline,
        keymap,
    })
}

fn derive_theme_name(spec: Option<&str>) -> String {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) if Theme::by_name(spec).is_some() => spec.to_ascii_lowercase(),
        Some(spec) => Path::new(spec)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or(spec)
            .to_owned(),
        None => Theme::builtin_names()[0].to_owned(),
    }
}

fn resolve_themes_dir(source_path: Option<&Path>) -> (Option<PathBuf>, bool) {
    let default_dir = default_themes_dir();
    if let Some(dir) = source_path
        .and_then(|path| {
            if path.is_dir() {
                Some(path)
            } else {
                path.parent()
            }
        })
        .map(|base| base.join("themes"))
    {
        if dir.is_dir() {
            return (Some(dir), true);
        }
        let is_config_local = default_dir.as_deref() == Some(dir.as_path());
        return (default_dir, is_config_local);
    }
    (default_dir, true)
}

struct WorkspaceDoctorRunner {
    args: DoctorArgs,
}

impl WorkspaceDoctorRunner {
    const fn new(args: DoctorArgs) -> Self {
        Self { args }
    }
}

#[async_trait]
impl DoctorRunner for WorkspaceDoctorRunner {
    async fn run(&self) -> Result<DoctorReport, String> {
        let report = collect_report(&self.args)
            .await
            .map_err(|err| format!("{err:#}"))?;
        let checks = report
            .checks
            .into_iter()
            .map(|check| DoctorCheck {
                name: check.name,
                status: match check.status {
                    CheckStatus::Pass => DoctorCheckStatus::Pass,
                    CheckStatus::Warn => DoctorCheckStatus::Warn,
                    CheckStatus::Fail => DoctorCheckStatus::Fail,
                },
                summary: check.summary,
                details: check.details,
            })
            .collect();
        Ok(DoctorReport { checks })
    }
}

fn resolve_theme(theme: Option<&str>) -> Result<Theme> {
    match theme {
        Some(spec) => {
            if let Some(builtin) = Theme::by_name(spec) {
                Ok(builtin)
            } else {
                Theme::load_file(spec).with_context(|| format!("failed to load theme `{spec}`"))
            }
        }

        None => Ok(Theme::default()),
    }
}

fn resolve_tui_preset(preset: Option<&str>) -> Result<Option<toml::Table>> {
    match preset {
        Some(spec) => {
            if let Some(builtin) = load_builtin_tui_preset(spec) {
                Ok(Some(builtin))
            } else {
                load_tui_preset_file(spec)
                    .map(Some)
                    .with_context(|| format!("failed to load TUI preset `{spec}`"))
            }
        }

        None => Ok(None),
    }
}

fn apply_optional_app_metadata(
    mut app: App,
    hint_store: Option<HintStore>,
    model: &ModelRuntime,
) -> App {
    if let Some(hint_store) = hint_store {
        app = app.with_hint_store(hint_store);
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

fn attach_chat_session(
    mut app: App,
    mut agent: Agent,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_mode: Option<&SessionMode>,
    wire_model: &str,
    workdir: &Path,
) -> Result<(App, Agent, Option<String>, Option<SessionLease>)> {
    let (Some(store), Some(session_mode)) = (session_store, session_mode) else {
        return Ok((app, agent, None, None));
    };
    let session_ctx = SessionContext {
        model: wire_model,
        workdir,
        prompt: "Interactive session",
    };
    let (active, lease) = {
        let guard = lock_unpoisoned(&store);
        let active = prepare_session(&guard, session_mode, &session_ctx, std::io::sink())?;
        let lease = guard
            .acquire_lease(&active.id)
            .with_context(|| format!("failed to acquire lease for session {}", active.id))?;
        (active, lease)
    };
    if !active.prior_messages.is_empty() {
        app =
            app.with_messages_and_compaction(active.prior_messages, active.has_compaction_summary);
    }
    app = app.with_session_id(active.id.clone());
    agent = agent.with_session(store, active.id);
    Ok((app, agent, Some(active.title), lease))
}

struct WorkspacePluginReloader {
    ws: Arc<WorkspaceRuntime>,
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
    async fn prepare(&self) -> Result<PreparedPlugins> {
        let prepared = self
            .ws
            .prepare_plugins(Arc::clone(&self.host_callback), self.lifecycle_tx.as_ref())
            .await;
        Ok(PreparedPlugins::new(prepared))
    }

    fn apply(&self, agent: &mut Agent, prepared: PreparedPlugins) -> PluginReloadOutcome {
        let Ok(prepared) = prepared.downcast::<PreparedWorkspacePlugins>() else {
            return PluginReloadOutcome {
                plugins: Vec::new(),
                failed: vec![(
                    "plugins".to_owned(),
                    "internal error: mismatched prepared plugins payload".to_owned(),
                )],
                guard_rules: None,
            };
        };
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
        let (plugins, failed) =
            self.ws
                .apply_prepared_plugins(agent, prepared, self.apply_inputs());
        lock_unpoisoned(&self.active_plugins).clone_from(&plugins);
        PluginReloadOutcome {
            plugins,
            failed,
            guard_rules: Some(collect_guard_rule_summaries(&self.ws)),
        }
    }

    async fn prepare_one(&self, name: &str) -> Result<PreparedPlugins> {
        let config_override = lock_unpoisoned(&self.manifest_to_config).get(name).cloned();
        let prepared = self
            .ws
            .prepare_single_plugin(
                name,
                config_override.as_deref(),
                Arc::clone(&self.host_callback),
                self.lifecycle_tx.as_ref(),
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
        let Ok(prepared) = prepared.downcast::<PreparedSinglePlugin>() else {
            return SinglePluginReloadOutcome::Single {
                client: None,
                error: Some("internal error: mismatched prepared single plugin payload".to_owned()),
            };
        };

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
        self.ws
            .rebuild_agent_plugins(agent, &clients, prompt_sections, self.apply_inputs());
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
        self.ws
            .rebuild_agent_plugins(agent, &clients, prompt_sections, self.apply_inputs());
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use indoc::{formatdoc, indoc};
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{ReasoningEffort, Wire};
    use ox_core::config::{ProviderConfig, ProviderWire};
    use ox_core::hooks::HookRunner;
    use ox_core::message::Message;
    use ox_core::plugin::{
        HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HostCallback as _, HostCompleteResult,
        HostInvokeToolResult,
    };
    use ox_core::session::SessionStore;
    use ox_core::subagent::{INVOKE_SUBAGENT_TOOL_NAME, ModelResolver as _};
    use ox_core::test_support::{
        AgentTestBuilder, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, text_turn,
    };
    use ox_core::trust::TrustDecision;
    use ox_tui::{
        App, DoctorCheckStatus, DoctorRunner as _, PreparedPlugins, SinglePluginReloadOutcome,
        Theme,
    };
    use tempfile::{NamedTempFile, TempDir};

    use super::{
        AcpSessionFactory, WorkspaceDoctorRunner, attach_chat_session, build_chat_agent,
        resolve_theme, resolve_themes_dir, resolve_tui_preset,
    };
    use crate::doctor::DoctorArgs;
    use crate::runtime::{
        ModelRuntime, RawTuiConfig, ResolvedRuntime, SubagentRuntimeConfig, WorkspaceExtensions,
    };
    use crate::test_support::{DISABLE_OFFICIAL_PLUGINS_TOML, mock_plugin_script};
    use crate::workspace::{
        WorkspaceHostCallback, WorkspacePlugins, WorkspaceRuntime, shutdown_plugins,
    };
    use crate::{ChatArgs, ProviderArgs, SessionArgs, WorkspaceArgs};

    #[tokio::test]
    async fn acp_session_factory_gates_project_overrides_on_cwd_trust() {
        let default_dir = TempDir::new().expect("default dir");
        let session_dir = TempDir::new().expect("session dir");
        let pkg_dir = TempDir::new().expect("package dir");
        let prompts_dir = session_dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(
            prompts_dir.join("instructions.md"),
            indoc! {"
                {{default}}

                TRUSTED_ACP_OVERRIDE
            "},
        )
        .expect("write prompt override");
        std::fs::write(session_dir.path().join("AGENTS.md"), "PROJECT_ACP_AGENTS")
            .expect("write project AGENTS.md");
        std::fs::write(pkg_dir.path().join("AGENTS.md"), "PKG_ACP_AGENTS")
            .expect("write package AGENTS.md");

        for (trust_flag, expect_project) in [(false, false), (true, true)] {
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
            let mut runtime = test_resolved_runtime();
            runtime
                .extensions
                .instruction_files
                .push(pkg_dir.path().join("AGENTS.md"));
            let factory = AcpSessionFactory {
                ws: WorkspaceRuntime {
                    workdir: default_dir.path().to_path_buf(),
                    trust: TrustDecision::Untrusted,
                    runtime,
                    wire: Arc::clone(&wire_dyn),
                },
                plugins: WorkspacePlugins {
                    host_callback: Arc::new(WorkspaceHostCallback::new(
                        default_dir.path().to_path_buf(),
                        wire_dyn,
                        TEST_MODEL.to_owned(),
                        None,
                        None,
                    )),
                    hook_runner: HookRunner::new(Vec::new()),
                    clients: Vec::new(),
                    prompt_sections: Vec::new(),
                    attachment_resolver: None,
                },
                session_store: None,
                session_db: None,
                explicit_config: None,
                explicit_system: Some("BASE_ACP_PROMPT".to_owned()),
                cli_reasoning_effort: None,
                max_turns: None,
                trust_flag,
            };

            let mut client = AcpTestClient::spawn(factory);
            let session_id = client.new_session(1, session_dir.path()).await;
            client.prompt(2, &session_id, "hi").await;
            client.finish().await;

            let requests = wire.recorded_requests();
            assert_eq!(requests.len(), 1);
            let system = requests[0].system.as_deref().expect("system prompt");
            assert!(
                system.contains("PKG_ACP_AGENTS"),
                "package AGENTS.md should load regardless of workspace trust"
            );
            assert!(
                system.contains("BASE_ACP_PROMPT"),
                "explicit system prompt should be preserved"
            );
            assert_eq!(
                system.contains("PROJECT_ACP_AGENTS"),
                expect_project,
                "project AGENTS.md trust_flag={trust_flag}"
            );
            assert_eq!(
                system.contains("TRUSTED_ACP_OVERRIDE"),
                expect_project,
                "project prompt override trust_flag={trust_flag}"
            );
        }
    }

    #[tokio::test]
    async fn acp_session_factory_rejects_background_subagents() {
        let dir = TempDir::new().expect("temp dir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir.path().to_path_buf(),
                trust: TrustDecision::Untrusted,
                runtime: test_resolved_runtime(),
                wire,
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&host_callback),
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: None,
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: false,
        };

        let _session = factory
            .create_session(ox_acp::AcpSessionRequest {
                session_id: "test-session".to_owned(),
                cwd: None,
                permission_handler: Arc::new(AllowAllPermissionHandler),
            })
            .await
            .expect("create_session should succeed");

        let val = host_callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                serde_json::json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": {
                        "prompt": "run in background",
                        "background": true,
                    },
                    "session_id": "test-session",
                }),
            )
            .await
            .expect("host/invoke_tool should return structured tool error");
        let res: HostInvokeToolResult =
            serde_json::from_value(val).expect("deserialize invoke_tool result");
        assert!(res.is_error);
        assert!(
            res.content
                .contains("background subagents are not supported in this runtime")
        );
    }

    #[tokio::test]
    async fn acp_session_factory_syncs_host_callback_across_alternating_sessions() {
        let dir_a = TempDir::new().expect("dir a");
        let dir_b = TempDir::new().expect("dir b");
        let skill_dir = dir_a.path().join(".ox").join("skills").join("only-a");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: only-a
                description: Skill only in session A
                ---
                Body.
            "},
        )
        .expect("write SKILL.md");

        let wire = Arc::new(ScriptedWire::from_turns([
            text_turn("a1"),
            text_turn("b1"),
            text_turn("a2"),
        ]));
        let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir_a.path().to_path_buf(),
            Arc::clone(&wire_dyn),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let allow_load_skill = HookRunner::new(vec![ox_core::hooks::HookConfig {
            event: ox_core::hooks::HookEvent::PermissionRequest,
            matchers: vec!["load_skill".to_owned()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: ox_core::hooks::HookErrorPolicy::default(),
        }]);
        host_callback.set_hooks(allow_load_skill.clone());
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir_a.path().to_path_buf(),
                trust: TrustDecision::Allowed,
                runtime: test_resolved_runtime(),
                wire: wire_dyn,
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&host_callback),
                hook_runner: allow_load_skill,
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: None,
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: true,
        };

        let mut client = AcpTestClient::spawn(factory);
        let session_a = client.new_session(1, dir_a.path()).await;
        let session_b = client.new_session(2, dir_b.path()).await;

        for (id, sid, expect_skill) in [
            (3, session_a.as_str(), true),
            (4, session_b.as_str(), false),
            (5, session_a.as_str(), true),
        ] {
            client.prompt(id, sid, "hi").await;
            let res = host_callback
                .handle_request(
                    HOST_METHOD_INVOKE_TOOL,
                    serde_json::json!({
                        "name": "load_skill",
                        "arguments": { "name": "only-a" },
                        "session_id": sid,
                    }),
                )
                .await;
            let loaded_only_a = match res {
                Ok(val) => {
                    let tool_res: HostInvokeToolResult =
                        serde_json::from_value(val).expect("deserialize invoke_tool result");
                    !tool_res.is_error && tool_res.content.contains("Body.")
                }
                Err(_) => false,
            };
            assert_eq!(loaded_only_a, expect_skill, "turn {id} ({sid})");
        }

        client.finish().await;
    }

    #[tokio::test]
    async fn acp_session_factory_persists_sessions_loadable_by_chat_resume() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let store = Arc::new(std::sync::Mutex::new(
            SessionStore::open(&db_path).expect("open session store"),
        ));
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("hello from acp")]));
        let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire_dyn),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir.path().to_path_buf(),
                trust: TrustDecision::Untrusted,
                runtime: test_resolved_runtime(),
                wire: wire_dyn,
            },
            plugins: WorkspacePlugins {
                host_callback,
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: Some(Arc::clone(&store)),
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: false,
        };

        let mut client = AcpTestClient::spawn(factory);
        let session_id = client.new_session(1, dir.path()).await;
        client.prompt(2, &session_id, "hi from acp").await;
        client.finish().await;

        let resume_mode = SessionArgs {
            session: Some(session_id.clone()),
            storage: crate::SessionStorageArgs {
                session_db: Some(db_path),
                ..Default::default()
            },
            ..Default::default()
        }
        .to_mode();
        let (app, agent, _, _lease) = attach_chat_session(
            App::new(TEST_MODEL),
            AgentTestBuilder::new(dir.path()).build(),
            Some(store),
            resume_mode.as_ref(),
            TEST_MODEL,
            dir.path(),
        )
        .expect("chat should resume ACP-created session");

        assert_eq!(app.session_id(), Some(session_id.as_str()));
        assert_eq!(agent.session().map(|(_, id)| id), Some(session_id.as_str()));
        assert_eq!(
            app.messages(),
            &[
                Message::user("hi from acp"),
                Message::assistant("hello from acp")
            ]
        );
    }

    #[tokio::test]
    async fn acp_session_factory_isolates_session_mode_across_sessions_and_prompts() {
        let dir_a = TempDir::new().expect("dir a");
        let dir_b = TempDir::new().expect("dir b");
        let db_dir = TempDir::new().expect("db dir");
        let store = Arc::new(std::sync::Mutex::new(
            SessionStore::open(db_dir.path().join("sessions.db")).expect("open store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session("loaded-session", "Loaded", TEST_MODEL, "/tmp")
            .expect("create persisted session");

        let wire = Arc::new(ScriptedWire::from_turns([
            text_turn("reply-a"),
            text_turn("reply-b"),
            text_turn("reply-loaded"),
        ]));
        let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir_a.path().to_path_buf(),
            Arc::clone(&wire_dyn),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir_a.path().to_path_buf(),
                trust: TrustDecision::Allowed,
                runtime: test_resolved_runtime(),
                wire: wire_dyn,
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&host_callback),
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: Some(store),
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: true,
        };

        let read_mode = |cb: &WorkspaceHostCallback, sid: &str| {
            *cb.session_mode_handle_for(sid)
                .expect("registered session")
                .read()
                .unwrap()
        };
        let mut client = AcpTestClient::spawn(factory);
        let session_a = client.new_session(1, dir_a.path()).await;
        let mode_a_handle = host_callback
            .session_mode_handle_for(&session_a)
            .expect("session A registered");
        *mode_a_handle.write().unwrap() = ox_core::permissions::SessionMode::Plan;

        let session_b = client.new_session(2, dir_b.path()).await;
        assert_eq!(
            *mode_a_handle.read().unwrap(),
            ox_core::permissions::SessionMode::Plan,
            "creating session B must not wipe session A's Plan mode"
        );
        assert_eq!(
            read_mode(&host_callback, &session_b),
            ox_core::permissions::SessionMode::Manual,
            "session B should start in default Manual mode"
        );

        client.load_session(3, "loaded-session", dir_b.path()).await;
        assert_eq!(
            *mode_a_handle.read().unwrap(),
            ox_core::permissions::SessionMode::Plan,
            "loading another session must not wipe session A's Plan mode"
        );

        client.prompt(4, &session_a, "from A").await;
        assert_eq!(
            read_mode(&host_callback, &session_a),
            ox_core::permissions::SessionMode::Plan,
            "prompting session A must keep session A's Plan mode on host_callback"
        );

        client.prompt(5, &session_b, "from B").await;
        assert_eq!(
            read_mode(&host_callback, &session_b),
            ox_core::permissions::SessionMode::Manual,
            "prompting session B must use session B's Manual mode without leaking Plan mode"
        );

        client.prompt(6, "loaded-session", "from loaded").await;
        assert_eq!(
            read_mode(&host_callback, "loaded-session"),
            ox_core::permissions::SessionMode::Manual,
            "loaded session should maintain its own independent mode"
        );
        assert_eq!(
            *mode_a_handle.read().unwrap(),
            ox_core::permissions::SessionMode::Plan,
            "session A's mode must remain Plan throughout"
        );

        client.finish().await;
    }

    #[tokio::test]
    async fn acp_set_config_option_updates_host_callback_live_model_and_mode_handles() {
        let dir_a = tempfile::TempDir::new().expect("dir_a");
        let dir_b = tempfile::TempDir::new().expect("dir_b");
        let wire = Arc::new(ScriptedWire::from_turns([
            text_turn("host complete reply"),
            text_turn("reply from A"),
            text_turn("reply from B"),
        ]));
        let wire_dyn: Arc<dyn Wire> = wire.clone();
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir_a.path().to_path_buf(),
            Arc::clone(&wire_dyn),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let runtime = test_multi_model_runtime();

        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir_a.path().to_path_buf(),
                trust: TrustDecision::Allowed,
                runtime,
                wire: wire_dyn,
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&host_callback),
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: None,
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: true,
        };

        let mut client = AcpTestClient::spawn(factory);
        let session_a = client.new_session(1, dir_a.path()).await;
        let manual = ox_core::permissions::SessionMode::Manual;
        let plan = ox_core::permissions::SessionMode::Plan;
        assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL, manual);

        client
            .set_config_option(2, &session_a, "model", "alt")
            .await;
        client
            .set_config_option(3, &session_a, "mode", "plan")
            .await;
        assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL_ALT, plan);

        let complete_res = ox_core::plugin::HostCallback::handle_request(
            host_callback.as_ref(),
            "host/complete",
            serde_json::json!({
                "prompt": "check switched model",
                "reasoning_effort": "low",
                "session_id": session_a,
            }),
        )
        .await
        .expect("host/complete after model switch");
        assert_eq!(complete_res["content"], "host complete reply");

        let session_b = client.new_session(4, dir_b.path()).await;
        assert_acp_session_callback_state(&host_callback, &session_b, TEST_MODEL, manual);
        assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL_ALT, plan);

        client.prompt(5, &session_a, "from A").await;
        client.prompt(6, &session_b, "from B").await;
        assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL_ALT, plan);
        assert_acp_session_callback_state(&host_callback, &session_b, TEST_MODEL, manual);

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].model, TEST_MODEL_ALT);
        assert_eq!(recorded[1].model, TEST_MODEL_ALT);
        assert_eq!(recorded[2].model, TEST_MODEL);

        client.finish().await;
    }

    fn assert_acp_session_callback_state(
        host_callback: &WorkspaceHostCallback,
        sid: &str,
        model: &str,
        mode: ox_core::permissions::SessionMode,
    ) {
        assert_eq!(host_callback.session_model(sid).as_deref(), Some(model));
        let current_mode = *host_callback
            .session_mode_handle_for(sid)
            .expect("registered session")
            .read()
            .unwrap();
        assert_eq!(current_mode, mode);
    }

    struct AllowAllPermissionHandler;

    #[async_trait::async_trait]
    impl ox_core::agent::PermissionHandler for AllowAllPermissionHandler {
        async fn check(
            &self,
            _request: &ox_core::agent::PermissionRequest<'_>,
        ) -> ox_core::hooks::PermissionDecision {
            ox_core::hooks::PermissionDecision::Allow
        }
    }

    struct AcpTestClient {
        tx: tokio::io::DuplexStream,
        rx: tokio::io::BufReader<tokio::io::DuplexStream>,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
    }

    impl AcpTestClient {
        fn spawn(factory: AcpSessionFactory) -> Self {
            let factory = Arc::new(factory);
            let (tx, server_rx) = tokio::io::duplex(16 * 1024);
            let (server_tx, client_rx) = tokio::io::duplex(16 * 1024);
            let mut config = ox_acp::AcpServerConfig::new(1024);
            if let Some(store) = &factory.session_store {
                config = config.with_session_store(Arc::clone(store));
            }
            let server = tokio::spawn(async move {
                ox_acp::serve_stdio(server_rx, server_tx, config, move |req| {
                    let factory = Arc::clone(&factory);
                    async move { factory.create_session(req).await }
                })
                .await
            });
            Self {
                tx,
                rx: tokio::io::BufReader::new(client_rx),
                server,
            }
        }

        async fn new_session(&mut self, id: u64, cwd: &Path) -> String {
            ox_jsonrpc::write_message(
                &mut self.tx,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/new",
                    "params": { "cwd": cwd },
                }),
            )
            .await
            .expect("send session/new");
            let line = ox_jsonrpc::read_line(&mut self.rx)
                .await
                .expect("read")
                .expect("response");
            let session_id = serde_json::from_str::<serde_json::Value>(&line).expect("json")
                ["result"]["sessionId"]
                .as_str()
                .expect("sessionId")
                .to_owned();
            let update_line = ox_jsonrpc::read_line(&mut self.rx)
                .await
                .expect("read")
                .expect("available_commands_update");
            let update: serde_json::Value = serde_json::from_str(&update_line).expect("json");
            assert_eq!(
                update["params"]["update"]["sessionUpdate"],
                "available_commands_update"
            );
            session_id
        }

        async fn prompt(&mut self, id: u64, session_id: &str, text: &str) {
            ox_jsonrpc::write_message(
                &mut self.tx,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/prompt",
                    "params": { "sessionId": session_id, "prompt": text },
                }),
            )
            .await
            .expect("send prompt");
            while let Some(line) = ox_jsonrpc::read_line(&mut self.rx).await.expect("read") {
                let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
                if msg.get("id") == Some(&serde_json::json!(id)) {
                    break;
                }
            }
        }

        async fn set_config_option(
            &mut self,
            id: u64,
            session_id: &str,
            config_id: &str,
            value: &str,
        ) {
            ox_jsonrpc::write_message(
                &mut self.tx,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/set_config_option",
                    "params": {
                        "sessionId": session_id,
                        "configId": config_id,
                        "value": value,
                    },
                }),
            )
            .await
            .expect("send session/set_config_option");
            while let Some(line) = ox_jsonrpc::read_line(&mut self.rx).await.expect("read") {
                let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
                if msg.get("id") == Some(&serde_json::json!(id)) {
                    assert!(
                        msg.get("error").is_none(),
                        "session/set_config_option failed: {msg}"
                    );
                    break;
                }
            }
        }

        async fn load_session(&mut self, id: u64, session_id: &str, cwd: &Path) {
            ox_jsonrpc::write_message(
                &mut self.tx,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/load",
                    "params": { "sessionId": session_id, "cwd": cwd },
                }),
            )
            .await
            .expect("send session/load");
            while let Some(line) = ox_jsonrpc::read_line(&mut self.rx).await.expect("read") {
                let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
                if msg.get("id") == Some(&serde_json::json!(id)) {
                    assert!(msg.get("error").is_none(), "session/load failed: {msg}");
                    break;
                }
            }
        }

        async fn finish(self) {
            drop(self.tx);
            self.server.await.expect("join server").expect("server ok");
        }
    }

    #[tokio::test]
    async fn build_chat_agent_resolves_builtin_and_configured_models() {
        let builtin_model = ModelCatalog::builtin()
            .models()
            .next()
            .expect("builtin catalog should not be empty")
            .id
            .clone();
        let (_agent, app, plugins, _lease) = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        model: Some(builtin_model.clone()),
                        system: Some("be concise".into()),
                        api_key: Some("test-key".into()),
                        reasoning_effort: Some(ReasoningEffort::Low),
                        ..ProviderArgs::default()
                    },
                    cwd: None,
                    max_turns: None,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent should succeed");
        assert_eq!(app.model(), builtin_model);
        assert_eq!(app.theme(), &Theme::default());
        assert!(app.context_window().is_some());
        assert!(plugins.lock().expect("lock plugins").is_empty());

        let cfg_file = NamedTempFile::new().expect("create temp config");
        let cfg_toml = formatdoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
        "#};
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");
        let project_dir = tempfile::tempdir().expect("create temp project dir");
        let ox_dir = project_dir.path().join(".ox");
        tokio::fs::create_dir_all(&ox_dir)
            .await
            .expect("create .ox dir");
        tokio::fs::write(
            ox_dir.join("models.toml"),
            formatdoc! {r#"
                [[models]]
                id = "{TEST_MODEL}"
                provider_wire = "google"
                context_window = 128000
                max_output_tokens = 16384
                supports_reasoning = true
                pricing = {{ input = 2.5, output = 10.0, cache_read = 0.25, cache_write = 3.0 }}
            "#},
        )
        .await
        .expect("write project models.toml");
        let (_agent, app, plugins, _lease) = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        reasoning_effort: Some(ReasoningEffort::High),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(project_dir.path().to_path_buf()),
                    max_turns: None,
                    trust: true,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with config should succeed");
        assert_eq!(app.model(), TEST_MODEL);
        assert_eq!(
            app.theme(),
            &Theme::by_name("catppuccin-mocha").expect("builtin theme")
        );
        assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::High));
        assert_eq!(
            app.model_pricing(),
            Some(ox_core::catalog::ModelPricing {
                input: 2.5,
                output: 10.0,
                cache_read: 0.25,
                cache_write: 3.0,
            })
        );
        assert!(plugins.lock().expect("lock plugins").is_empty());
    }

    #[tokio::test]
    async fn build_chat_agent_rejects_invalid_tui_sections() {
        let base = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
        "#};

        for (expected_msg, section) in [
            (
                "`preset` must be a string",
                indoc! {"
                    [tui]
                    preset = 123
                "},
            ),
            (
                "invalid `[tui]` configuration",
                indoc! {"
                    [tui]
                    unknown_field = true
                "},
            ),
            (
                "invalid `[statusline]` configuration",
                indoc! {r#"
                    [statusline]
                    enabled = "yes"
                "#},
            ),
            (
                "invalid `[keybindings]` configuration",
                indoc! {"
                    [keybindings]
                    quit = 123
                "},
            ),
        ] {
            let cfg_file = NamedTempFile::new().expect("create temp config");
            tokio::fs::write(cfg_file.path(), format!("{base}\n{section}"))
                .await
                .expect("write config");
            let err = build_chat_agent(
                ChatArgs {
                    workspace: WorkspaceArgs {
                        provider: ProviderArgs {
                            config: Some(cfg_file.path().to_path_buf()),
                            ..ProviderArgs::default()
                        },
                        cwd: None,
                        max_turns: None,
                        trust: false,
                    },
                    session: ephemeral_session_args(),
                },
                None,
                false,
            )
            .await
            .err()
            .expect(expected_msg);
            assert!(
                err.to_string().contains(expected_msg),
                "expected `{expected_msg}`, got `{err:#}`"
            );
        }
    }

    #[tokio::test]
    async fn build_chat_agent_rejects_missing_model() {
        let err = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs::default(),
                    cwd: None,
                    max_turns: None,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .err()
        .expect("missing model should fail");
        assert!(err.to_string().contains("pass --model"));
    }

    #[tokio::test]
    async fn build_chat_agent_defers_plugin_startup_until_reloader_prepare_and_apply() {
        let dir = TempDir::new().expect("create temp dir");
        let prompt_marker = dir.path().join("prompt-queried");
        let shutdown_marker = dir.path().join("plugin-shutdown");
        let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;

        let (mut agent, mut app, plugins, _lease) = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(dir.path().to_path_buf()),
                    max_turns: None,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with plugins should succeed");

        assert!(
            plugins.lock().expect("lock plugins").is_empty(),
            "build_chat_agent must not block spawning plugins before entering TUI"
        );
        assert!(
            !prompt_marker.exists(),
            "plugins must not be spawned until background prepare() runs"
        );
        assert!(app.needs_startup_plugin_load());

        let reloader = app
            .take_plugin_reloader()
            .expect("chat app should attach WorkspacePluginReloader");
        let prepared = reloader.prepare().await.expect("prepare plugins");
        assert!(
            prompt_marker.exists(),
            "prepare() should spawn plugins and query prompt/sections"
        );
        let outcome = reloader.apply(&mut agent, prepared);
        assert!(outcome.failed.is_empty(), "failures: {:?}", outcome.failed);

        let clients = plugins.lock().expect("lock plugins").clone();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].manifest().name, "chat-plugin");

        shutdown_plugins(&clients).await;
        assert!(
            shutdown_marker.exists(),
            "shutdown_plugins should cleanly shut down chat plugins"
        );
    }

    #[tokio::test]
    async fn build_chat_agent_skips_plugin_spawn_when_session_attach_fails() {
        let dir = TempDir::new().expect("create temp dir");
        let prompt_marker = dir.path().join("prompt-queried");
        let shutdown_marker = dir.path().join("plugin-shutdown");
        let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;
        let db_path = dir.path().join("sessions.db");

        let err = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(dir.path().to_path_buf()),
                    max_turns: None,
                    trust: false,
                },
                session: SessionArgs {
                    session: Some("missing-session".to_owned()),
                    storage: crate::SessionStorageArgs {
                        session_db: Some(db_path),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
            None,
            false,
        )
        .await
        .err()
        .expect("resuming missing session should fail");

        assert!(
            err.to_string()
                .contains("session not found: missing-session")
        );
        assert!(
            !prompt_marker.exists(),
            "plugins must not be spawned when attach_chat_session fails"
        );
    }

    #[test]
    fn resolve_theme_loads_builtin_file_and_rejects_invalid() {
        assert_eq!(
            resolve_theme(None).expect("default theme"),
            Theme::default()
        );
        assert_eq!(
            resolve_theme(Some("catppuccin-mocha")).expect("builtin theme"),
            Theme::by_name("catppuccin-mocha").expect("builtin catppuccin-mocha")
        );

        let file = NamedTempFile::new().expect("create temp theme file");
        std::fs::write(
            file.path(),
            indoc! {r#"
                inherits = "catppuccin-latte"

                [chrome.border]
                fg = "cyan"
            "#},
        )
        .expect("write theme file");
        let loaded =
            resolve_theme(Some(file.path().to_str().expect("utf8 path"))).expect("file theme");
        assert_ne!(loaded, Theme::default());

        let err = resolve_theme(Some("/nonexistent/ox-theme.toml"))
            .expect_err("missing theme file must fail");
        assert!(err.to_string().contains("failed to load theme"));
    }

    #[test]
    fn resolve_tui_preset_loads_builtin_file_and_rejects_invalid() {
        assert_eq!(resolve_tui_preset(None).expect("none preset"), None);

        for name in ["default", "ascii", "nerd"] {
            let table = resolve_tui_preset(Some(name))
                .expect("built-in preset")
                .expect("built-in preset table");
            assert!(!table.is_empty(), "built-in preset `{name}`");
        }

        let file = NamedTempFile::new().expect("create temp preset file");
        std::fs::write(
            file.path(),
            indoc! {r#"
                inherits = "ascii"

                [input]
                prompt = "$ "
            "#},
        )
        .expect("write preset file");
        let file_preset = resolve_tui_preset(Some(file.path().to_str().expect("utf8 path")))
            .expect("file preset")
            .expect("file preset table");
        assert_eq!(
            file_preset
                .get("input")
                .and_then(|v| v.get("prompt"))
                .and_then(toml::Value::as_str),
            Some("$ ")
        );

        for invalid in ["nonexistent-preset", "/nonexistent/ox-tui.toml"] {
            let err = resolve_tui_preset(Some(invalid)).expect_err("invalid preset must fail");
            assert!(
                err.to_string().contains("failed to load TUI preset"),
                "invalid `{invalid}`: {err:#}"
            );
        }
    }

    #[test]
    fn attach_chat_session_loads_prior_history_into_app_and_agent() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open session store");
        store
            .create_session("session-42", "Chat resume", TEST_MODEL, "/tmp")
            .expect("create session");
        store
            .append_message("session-42", &Message::user("prior prompt"))
            .expect("append user message");
        store
            .append_message("session-42", &Message::assistant("prior reply"))
            .expect("append assistant message");
        drop(store);

        let expected = vec![
            Message::user("prior prompt"),
            Message::assistant("prior reply"),
        ];
        let reopened = Arc::new(std::sync::Mutex::new(
            SessionStore::open(&db_path).expect("reopen session store"),
        ));
        let resume_mode = SessionArgs {
            session: Some("session-42".to_owned()),
            storage: crate::SessionStorageArgs {
                session_db: Some(db_path),
                ..Default::default()
            },
            ..Default::default()
        }
        .to_mode();
        let (app, agent, title, _lease) = attach_chat_session(
            App::new(TEST_MODEL),
            AgentTestBuilder::new(dir.path()).build(),
            Some(reopened),
            resume_mode.as_ref(),
            TEST_MODEL,
            dir.path(),
        )
        .expect("attach_chat_session should resume existing session");

        assert_eq!(app.session_id(), Some("session-42"));
        assert_eq!(title.as_deref(), Some("Chat resume"));
        assert_eq!(app.messages(), expected.as_slice());
        assert_eq!(agent.session().map(|(_, id)| id), Some("session-42"));

        let (ephemeral_app, ephemeral_agent, ephemeral_title, ephemeral_lease) =
            attach_chat_session(
                App::new(TEST_MODEL),
                AgentTestBuilder::new(dir.path()).build(),
                None,
                ephemeral_session_args().to_mode().as_ref(),
                TEST_MODEL,
                dir.path(),
            )
            .expect("ephemeral attach_chat_session should succeed");
        assert!(ephemeral_lease.is_none());
        assert_eq!(ephemeral_app.session_id(), None);
        assert_eq!(ephemeral_title, None);
        assert_eq!(ephemeral_app.messages(), []);
        assert!(ephemeral_agent.session().is_none());
    }

    #[tokio::test]
    async fn workspace_plugin_reloader_restarts_plugins_and_updates_active_list() {
        let dir = TempDir::new().expect("create temp dir");
        let prompt_marker = dir.path().join("prompt-queried");
        let shutdown_marker = dir.path().join("plugin-shutdown");
        let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;

        let (mut agent, mut app, active_plugins, _lease) = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(dir.path().to_path_buf()),
                    max_turns: None,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with plugins should succeed");

        let reloader = app
            .take_plugin_reloader()
            .expect("chat app should attach WorkspacePluginReloader");
        assert!(!shutdown_marker.exists());

        let initial_prepared = reloader.prepare().await.expect("prepare initial plugins");
        let initial = reloader.apply(&mut agent, initial_prepared);
        assert!(initial.failed.is_empty(), "failures: {:?}", initial.failed);
        assert_eq!(initial.plugins.len(), 1);
        assert!(!shutdown_marker.exists());

        let reload_prepared = reloader.prepare().await.expect("prepare reloaded plugins");
        let outcome = reloader.apply(&mut agent, reload_prepared);
        assert!(outcome.failed.is_empty(), "failures: {:?}", outcome.failed);
        assert_eq!(outcome.plugins.len(), 1);
        assert_eq!(outcome.plugins[0].manifest().name, "chat-plugin");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !shutdown_marker.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            shutdown_marker.exists(),
            "reload should shut down the previous plugin instance in the background"
        );

        let latest = active_plugins.lock().expect("lock active plugins").clone();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].manifest().name, "chat-plugin");
        shutdown_plugins(&latest).await;
    }

    async fn write_two_plugin_chat_config(
        dir: &std::path::Path,
        cfg_path: &std::path::Path,
    ) -> (std::path::PathBuf, std::path::PathBuf, ChatArgs) {
        let prompt_a = dir.join("prompt-a");
        let shutdown_a = dir.join("shutdown-a");
        let prompt_b = dir.join("prompt-b");
        let shutdown_b = dir.join("shutdown-b");
        let script_path = mock_plugin_script();
        let script_display = script_path.display();
        let cfg_toml = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "plugin-a"
            command = ["sh", "{script_display}", "chat_prompt_shutdown", "{pa}", "{sa}", "--plugin-name", "plugin-a"]
            timeout_ms = 5000

            [[plugins]]
            name = "plugin-b"
            command = ["sh", "{script_display}", "chat_prompt_shutdown", "{pb}", "{sb}", "--plugin-name", "plugin-b"]
            timeout_ms = 5000

            {DISABLE_OFFICIAL_PLUGINS_TOML}"#,
            pa = prompt_a.display(),
            sa = shutdown_a.display(),
            pb = prompt_b.display(),
            sb = shutdown_b.display(),
        };
        tokio::fs::write(cfg_path, cfg_toml)
            .await
            .expect("write config");
        let chat = ChatArgs {
            workspace: WorkspaceArgs {
                cwd: Some(dir.to_path_buf()),
                trust: true,
                max_turns: None,
                provider: ProviderArgs {
                    config: Some(cfg_path.to_path_buf()),
                    ..Default::default()
                },
            },
            session: ephemeral_session_args(),
        };
        (shutdown_a, shutdown_b, chat)
    }

    #[tokio::test]
    async fn workspace_plugin_reloader_prepare_one_and_apply_one_replaces_only_target_plugin() {
        let dir = TempDir::new().expect("temp dir");
        let cfg_file = NamedTempFile::new().expect("create temp config");
        let (shutdown_a, shutdown_b, chat) =
            write_two_plugin_chat_config(dir.path(), cfg_file.path()).await;
        let (mut agent, mut app, active_plugins, _lease) = build_chat_agent(chat, None, false)
            .await
            .expect("build_chat_agent");
        let reloader = app.take_plugin_reloader().expect("plugin reloader");

        let prepared_all = reloader.prepare().await.expect("prepare all");
        let initial = reloader.apply(&mut agent, prepared_all);
        assert_eq!(initial.plugins.len(), 2);
        assert_eq!(initial.failed, Vec::<(String, String)>::new());

        let prepared_one = reloader.prepare_one("plugin-a").await.expect("prepare_one");
        let single = reloader.apply_one(&mut agent, "plugin-a", prepared_one);
        assert!(matches!(
            single,
            SinglePluginReloadOutcome::Single {
                client: Some(_),
                error: None,
            }
        ));

        for _ in 0..40 {
            if shutdown_a.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            shutdown_a.exists(),
            "reloading plugin-a must shut down the replaced plugin-a instance"
        );
        assert!(
            !shutdown_b.exists(),
            "reloading plugin-a must not shut down plugin-b"
        );

        reloader.apply_service_restart(&mut agent, "plugin-a", None);
        let system = agent.config().system.as_deref().unwrap_or("");
        assert!(
            system.contains("Chat plugin prompt (plugin-a)"),
            "service restart must preserve plugin-a cached dynamic prompt sections: {system}"
        );
        assert!(
            system.contains("Chat plugin prompt (plugin-b)"),
            "service restart must preserve plugin-b cached dynamic prompt sections: {system}"
        );

        reloader.apply_service_restart(
            &mut agent,
            "plugin-a",
            Some(vec![ox_core::prompt::PromptSection {
                name: "plugin-a-dynamic".to_owned(),
                content: "Refreshed dynamic prompt after service restart".to_owned(),
            }]),
        );
        let refreshed_system = agent.config().system.as_deref().unwrap_or("");
        assert!(
            refreshed_system.contains("Refreshed dynamic prompt after service restart"),
            "service restart with refreshed dynamic sections must update system prompt: {refreshed_system}"
        );
        assert!(
            !refreshed_system.contains("Chat plugin prompt (plugin-a)"),
            "stale plugin-a dynamic prompt section must be replaced: {refreshed_system}"
        );
        assert!(
            refreshed_system.contains("Chat plugin prompt (plugin-b)"),
            "service restart for plugin-a must preserve plugin-b prompt sections: {refreshed_system}"
        );
        assert!(reloader.prepare_one("nonexistent-plugin").await.is_err());

        let bad_payload = reloader.apply_one(&mut agent, "plugin-a", PreparedPlugins::new(()));
        assert!(matches!(
            bad_payload,
            SinglePluginReloadOutcome::Single {
                client: None,
                error: Some(_),
            }
        ));

        let latest = active_plugins.lock().expect("lock active plugins").clone();
        assert_eq!(latest.len(), 2);
        shutdown_plugins(&latest).await;
        assert!(shutdown_a.exists());
        assert!(shutdown_b.exists());
    }

    #[tokio::test]
    async fn rebuild_agent_plugins_preserves_live_wire_and_catalog_model_after_model_switch() {
        let dir = TempDir::new().expect("tempdir");
        let wire_a = Arc::new(ScriptedWire::from_turns([]));
        let wire_b = Arc::new(ScriptedWire::from_turns([
            text_turn("subagent-on-wire-b"),
            text_turn("complete-on-wire-b"),
        ]));

        let model_a = test_catalog_model(TEST_MODEL, ProviderWire::OpenAi, false);
        let model_b = test_catalog_model(TEST_MODEL_ALT, ProviderWire::Anthropic, true);

        let mut runtime = test_resolved_runtime();
        runtime.model.catalog_model = Some(model_a.clone());
        let ws = WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime,
            wire: Arc::clone(&wire_a) as Arc<dyn Wire>,
        };

        let resolver_a = Arc::new(ox_core::attachments::AttachmentResolver::new(
            ox_core::config::AttachmentsConfig::default(),
            model_a,
        ));
        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire_a) as Arc<dyn Wire>)
            .build()
            .with_attachment_resolver(resolver_a);

        let target_b = ox_core::subagent::ResolvedModelTarget {
            wire: Arc::clone(&wire_b) as Arc<dyn Wire>,
            model: TEST_MODEL_ALT.to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            reasoning_effort: None,
            catalog_model: None,
        };
        agent.apply_model_target(&target_b, Some(&model_b));

        let skills = Arc::new(ox_core::skills::SkillRegistry::new());
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire_a) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        ws.rebuild_agent_plugins(
            &mut agent,
            &[],
            Vec::new(),
            empty_plugin_apply_inputs(&skills, &host_callback),
        );

        assert_eq!(
            agent
                .attachment_resolver()
                .map(|resolver| resolver.model().id.as_str()),
            Some(TEST_MODEL_ALT),
            "plugin rebuild must keep the live catalog model rather than startup model"
        );

        let invoke_tool = agent
            .tools()
            .get(INVOKE_SUBAGENT_TOOL_NAME)
            .expect("invoke_subagent tool must be registered");
        let output = invoke_tool
            .execute(
                &ox_core::tools::ToolContext::new(dir.path().to_path_buf()),
                serde_json::json!({ "prompt": "check wire" }),
            )
            .await
            .expect("subagent tool execution should return output");
        assert!(
            !output.is_error,
            "subagent invocation failed: {}",
            output.content
        );
        assert_eq!(output.content, "subagent-on-wire-b");
        assert_eq!(wire_a.recorded_requests().len(), 0);
        let requests_b = wire_b.recorded_requests();
        assert_eq!(requests_b.len(), 1);
        assert_eq!(requests_b[0].model, TEST_MODEL_ALT);

        let complete_val = host_callback
            .handle_request(HOST_METHOD_COMPLETE, serde_json::json!({ "prompt": "hi" }))
            .await
            .expect("host/complete after rebuild");
        let complete_res: HostCompleteResult = serde_json::from_value(complete_val).unwrap();
        assert_eq!(complete_res.content, "complete-on-wire-b");
        assert_eq!(wire_b.recorded_requests()[1].model, TEST_MODEL_ALT);

        let custom_target = ox_core::subagent::ResolvedModelTarget {
            model: "custom-uncataloged".to_owned(),
            ..target_b
        };
        agent.apply_model_target(&custom_target, None);
        ws.rebuild_agent_plugins(
            &mut agent,
            &[],
            Vec::new(),
            empty_plugin_apply_inputs(&skills, &host_callback),
        );
        assert!(
            agent.attachment_resolver().is_none(),
            "plugin rebuild on a non-catalog model must not restore the startup catalog model"
        );
    }

    #[test]
    fn rebuild_agent_plugins_preserves_active_profile_system_prompt() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));

        let mut runtime = test_resolved_runtime();
        runtime.active_profile = Some(ox_core::config::AgentProfile {
            system_prompt: Some("You are a strict auditor.".to_owned()),
            ..ox_core::config::AgentProfile::default()
        });
        let ws = WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime,
            wire: Arc::clone(&wire),
        };
        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire))
            .build();
        let skills = Arc::new(ox_core::skills::SkillRegistry::new());
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            wire,
            TEST_MODEL.to_owned(),
            None,
            None,
        ));

        ws.rebuild_agent_plugins(
            &mut agent,
            &[],
            Vec::new(),
            empty_plugin_apply_inputs(&skills, &host_callback),
        );
        let rebuilt = agent.config().system.as_deref().unwrap_or_default();
        assert!(
            rebuilt.contains("You are a strict auditor."),
            "rebuild without explicit_system must preserve active_profile.system_prompt, got: {rebuilt}"
        );

        let mut explicit_inputs = empty_plugin_apply_inputs(&skills, &host_callback);
        explicit_inputs.explicit_system = Some("Explicit CLI prompt.");
        ws.rebuild_agent_plugins(&mut agent, &[], Vec::new(), explicit_inputs);
        let overridden = agent.config().system.as_deref().unwrap_or_default();
        assert!(
            overridden.contains("Explicit CLI prompt."),
            "explicit_system should override active_profile.system_prompt, got: {overridden}"
        );
        assert!(
            !overridden.contains("You are a strict auditor."),
            "active_profile.system_prompt must not leak when explicit_system is set: {overridden}"
        );
    }

    #[tokio::test]
    async fn rebuild_agent_plugins_does_not_route_startup_provider_to_switched_wire() {
        let dir = TempDir::new().expect("tempdir");
        let wire_a: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let wire_b: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));

        let mut runtime = test_resolved_runtime();
        runtime.subagent.active_provider = Some("openai".to_owned());
        let openai_provider = ProviderConfig {
            wire: ProviderWire::OpenAi,
            base_url: Some("http://127.0.0.1:9".to_owned()),
            api_key: Some("openai-key".to_owned()),
            ..runtime.model.provider.clone()
        };
        runtime
            .subagent
            .providers
            .insert("openai".to_owned(), openai_provider);
        runtime.subagent.models.insert(
            "fast".to_owned(),
            ox_core::config::ModelConfig {
                provider: "openai".to_owned(),
                model: TEST_MODEL.to_owned(),
                extends: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
            },
        );

        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire_a))
            .build();
        let before_switch = runtime.build_model_resolver_for_agent(&agent, &wire_a);
        let startup_target = before_switch
            .resolve(None, Some("fast"), None)
            .expect("resolve startup provider before switch");
        assert!(
            Arc::ptr_eq(&startup_target.wire, &wire_a),
            "before switching providers, startup provider should reuse startup wire"
        );

        let target_b = ox_core::subagent::ResolvedModelTarget {
            wire: Arc::clone(&wire_b),
            model: TEST_MODEL_ALT.to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            reasoning_effort: None,
            catalog_model: None,
        };
        agent.apply_model_target(&target_b, None);

        let after_switch = runtime.build_model_resolver_for_agent(&agent, &wire_a);
        let inherited = after_switch
            .resolve(None, None, None)
            .expect("resolve inherited target after switch");
        assert!(
            Arc::ptr_eq(&inherited.wire, &wire_b),
            "inherited subagent target should use live switched wire"
        );
        assert_eq!(inherited.model, TEST_MODEL_ALT);

        let back_to_startup = after_switch
            .resolve(None, Some("fast"), None)
            .expect("resolve original startup provider model after switch");
        assert_eq!(back_to_startup.model, TEST_MODEL);
        assert!(
            !Arc::ptr_eq(&back_to_startup.wire, &wire_b),
            "subagent targeting original startup provider must not reuse provider B's live wire"
        );
    }

    fn test_catalog_model(
        id: &str,
        wire: ProviderWire,
        vision: bool,
    ) -> ox_core::catalog::CatalogModel {
        let mut input_modalities = vec![ox_core::catalog::InputModality::Text];
        if vision {
            input_modalities.push(ox_core::catalog::InputModality::Image);
        }
        ox_core::catalog::CatalogModel {
            id: id.to_owned(),
            name: None,
            wire,
            context_window: 128_000,
            max_output_tokens: 16_384,
            supports_reasoning: false,
            supported_efforts: Vec::new(),
            input_modalities,
            max_attachment_bytes: None,
            pricing: None,
        }
    }

    fn empty_plugin_apply_inputs<'a>(
        skills: &'a Arc<ox_core::skills::SkillRegistry>,
        host_callback: &'a Arc<WorkspaceHostCallback>,
    ) -> crate::workspace::PluginApplyInputs<'a> {
        crate::workspace::PluginApplyInputs {
            skills,
            host_callback,
            model_resolver: None,
            permission_handler: None,
            mailbox: None,
            session_store: None,
            team: None,
            explicit_system: None,
        }
    }

    fn ephemeral_session_args() -> SessionArgs {
        SessionArgs {
            storage: crate::SessionStorageArgs {
                no_session: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn test_multi_model_runtime() -> ResolvedRuntime {
        let mut runtime = test_resolved_runtime();
        runtime.model.config_key = Some("primary".to_owned());
        runtime.subagent.active_provider = Some("test-provider".to_owned());
        runtime
            .subagent
            .providers
            .insert("test-provider".to_owned(), runtime.model.provider.clone());
        runtime.subagent.models.insert(
            "primary".to_owned(),
            ox_core::config::ModelConfig {
                provider: "test-provider".to_owned(),
                model: TEST_MODEL.to_owned(),
                extends: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
            },
        );
        runtime.subagent.models.insert(
            "alt".to_owned(),
            ox_core::config::ModelConfig {
                provider: "test-provider".to_owned(),
                model: TEST_MODEL_ALT.to_owned(),
                extends: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
            },
        );
        runtime
    }

    fn test_resolved_runtime() -> ResolvedRuntime {
        ResolvedRuntime {
            model: ModelRuntime {
                config_key: None,
                provider: ProviderConfig {
                    wire: ProviderWire::OpenAi,
                    base_url: None,
                    api_key: Some("test-key".to_owned()),
                    api_key_file: None,
                    auth_command: None,
                    extra_headers: std::collections::BTreeMap::new(),
                    extra_ca_certs: Vec::new(),
                    no_proxy: false,
                    timeout_ms: None,
                    max_retries: None,
                    retry_base_delay_ms: None,
                },
                wire_model: TEST_MODEL.to_owned(),
                display_name: None,
                pricing: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                catalog_model: None,
            },
            active_profile: None,
            extensions: WorkspaceExtensions::default(),
            tui: RawTuiConfig::default(),
            subagent: SubagentRuntimeConfig::default(),
        }
    }

    async fn write_mock_plugin_config(
        prompt_marker: &Path,
        shutdown_marker: &Path,
    ) -> NamedTempFile {
        let script_path = mock_plugin_script();
        let cfg_file = NamedTempFile::new().expect("create temp config");
        let script_path_display = script_path.display();
        let prompt_path = prompt_marker.display();
        let shutdown_path = shutdown_marker.display();
        let cfg_toml = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "chat-plugin"
            command = ["sh", "{script_path_display}", "chat_prompt_shutdown", "{prompt_path}", "{shutdown_path}"]
            timeout_ms = 5000

            {DISABLE_OFFICIAL_PLUGINS_TOML}
        "#};
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");
        cfg_file
    }

    #[tokio::test]
    async fn build_chat_agent_attaches_model_resolver_and_keeps_config_toml_read_only() {
        let dir = TempDir::new().expect("create tempdir");
        let cfg_path = dir.path().join("config.toml");
        let original_toml = formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            base_url = "http://127.0.0.1:9"
            api_key = "openai-key"

            [providers.anthropic]
            wire = "anthropic"
            base_url = "http://127.0.0.1:9"
            api_key = "anthropic-key"

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"

            [models.smart]
            provider = "anthropic"
            model = "{TEST_MODEL_ALT}"
            reasoning_effort = "high"

            {DISABLE_OFFICIAL_PLUGINS_TOML}
        "#};
        tokio::fs::write(&cfg_path, &original_toml)
            .await
            .expect("write config.toml");

        let chat = ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    config: Some(cfg_path.clone()),
                    ..ProviderArgs::default()
                },
                cwd: Some(dir.path().to_path_buf()),
                max_turns: None,
                trust: false,
            },
            session: ephemeral_session_args(),
        };

        let (mut agent, mut app, _plugins, _lease) = build_chat_agent(chat, None, false)
            .await
            .expect("build_chat_agent should succeed");

        assert_eq!(app.active_model_key(), Some("fast"));
        let resolver = app
            .model_resolver()
            .expect("build_chat_agent must attach ConfigModelResolver to App");
        assert!(resolver.models().contains_key("fast"));
        assert!(resolver.models().contains_key("smart"));

        let switched = resolver
            .resolve(None, Some("smart"), None)
            .expect("cross-provider model switch should resolve");
        agent.apply_model_target(&switched, resolver.catalog().get(&switched.model));
        app.apply_model_switch(&switched, Some("smart".to_owned()));
        agent.set_reasoning_effort(Some(ReasoningEffort::Low));
        app.set_reasoning_effort(Some(ReasoningEffort::Low));

        assert_eq!(agent.config().model, TEST_MODEL_ALT);
        assert_eq!(agent.config().provider.as_deref(), Some("anthropic"));
        assert_eq!(app.model(), TEST_MODEL_ALT);
        assert_eq!(app.active_model_key(), Some("smart"));
        assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::Low));

        let after_toml = tokio::fs::read_to_string(&cfg_path)
            .await
            .expect("read config.toml after switch");
        assert_eq!(after_toml, original_toml);
    }

    #[tokio::test]
    async fn workspace_doctor_runner_collects_checks_from_shared_doctor_module() {
        let dir = TempDir::new().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        tokio::fs::write(
            &cfg_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                base_url = "http://127.0.0.1:9"
                api_key = "openai-key"

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"

                {DISABLE_OFFICIAL_PLUGINS_TOML}
            "#},
        )
        .await
        .expect("write config.toml");

        let runner = WorkspaceDoctorRunner::new(DoctorArgs {
            config: Some(cfg_path),
            cwd: Some(dir.path().to_path_buf()),
            trust: false,
            session_db: Some(dir.path().join("sessions.db")),
            stats_db: Some(dir.path().join("stats.db")),
            json: false,
        });

        let report = runner
            .run()
            .await
            .expect("WorkspaceDoctorRunner should collect report");
        assert!(
            report.checks.iter().any(|c| c.name == "environment"),
            "expected environment check"
        );
        let config_check = report
            .checks
            .iter()
            .find(|c| c.name == "config")
            .expect("expected config check");
        assert_eq!(config_check.status, DoctorCheckStatus::Pass);
    }

    #[test]
    fn collect_guard_rule_summaries_layers_repeatable_configs_and_deduplicates_presets() {
        let dir = TempDir::new().expect("tempdir");
        let global_cfg = dir.path().join("global.toml");
        let project_cfg = dir.path().join("project.toml");

        std::fs::write(
            &global_cfg,
            indoc! {r#"
                [file_edits]
                enabled = true

                [auto_classifier]
                enabled = true

                [[rules]]
                name = "global-stop"
                event = "Stop"
                prompt = "Check."
            "#},
        )
        .expect("write global.toml");

        std::fs::write(
            &project_cfg,
            indoc! {r#"
                [file_edits]
                allow_paths_append = ["../shared"]

                [auto_classifier]
                enabled = true

                [[rules]]
                name = "project-bash"
                event = "PreToolUse"
                prompt = "Check."
            "#},
        )
        .expect("write project.toml");

        let extra_overlay_cfg = dir.path().join("extra-overlay.toml");
        std::fs::write(
            &extra_overlay_cfg,
            indoc! {r#"
                [[rules]]
                name = "overlay-stop"
                event = "Stop"
                prompt = "Check."
            "#},
        )
        .expect("write extra-overlay.toml");

        let plugin = ox_core::plugin::PluginConfig {
            name: "guard".to_owned(),
            command: vec![
                "ox-plugin-guard".to_owned(),
                "--config".to_owned(),
                global_cfg.to_string_lossy().into_owned(),
                "--overlay".to_owned(),
                "project.toml".to_owned(),
                "-o=extra-overlay.toml".to_owned(),
            ],
            enabled: Some(true),
            timeout_ms: Some(0),
            startup_timeout_ms: None,
            env: std::collections::BTreeMap::new(),
            config: serde_json::json!({
                "rules": [{
                    "name": "inline-check",
                    "event": "PostToolUse",
                    "prompt": "Check."
                }]
            }),
        };

        let summaries = super::collect_guard_rule_summaries_from_plugins(&[plugin], dir.path());
        assert_eq!(
            summaries,
            vec![
                "file-edits (PermissionRequest)",
                "global-stop (Stop)",
                "inline-check (PostToolUse)",
                "project-bash (PreToolUse)",
                "overlay-stop (Stop)",
                "auto-classifier (PermissionRequest)",
            ]
        );
    }

    #[test]
    fn collect_guard_rule_summaries_overlays_are_monotonic_for_presets() {
        let dir = TempDir::new().expect("tempdir");
        let global_enabled = dir.path().join("global-enabled.toml");
        let global_disabled = dir.path().join("global-disabled.toml");
        let overlay_disable = dir.path().join("overlay-disable.toml");
        let overlay_enable = dir.path().join("overlay-enable.toml");

        std::fs::write(
            &global_enabled,
            indoc! {"
                [file_edits]
                enabled = true

                [auto_classifier]
                enabled = true
            "},
        )
        .expect("write global-enabled.toml");
        std::fs::write(
            &global_disabled,
            indoc! {"
                [auto_classifier]
                enabled = false
            "},
        )
        .expect("write global-disabled.toml");
        std::fs::write(
            &overlay_disable,
            indoc! {"
                [file_edits]
                enabled = false

                [auto_classifier]
                enabled = false
            "},
        )
        .expect("write overlay-disable.toml");
        std::fs::write(
            &overlay_enable,
            indoc! {"
                [auto_classifier]
                enabled = true
            "},
        )
        .expect("write overlay-enable.toml");

        let make_plugin =
            |config: &std::path::Path, overlay: &std::path::Path| ox_core::plugin::PluginConfig {
                name: "guard".to_owned(),
                command: vec![
                    "ox-plugin-guard".to_owned(),
                    "--config".to_owned(),
                    config.to_string_lossy().into_owned(),
                    "--overlay".to_owned(),
                    overlay.to_string_lossy().into_owned(),
                ],
                enabled: Some(true),
                timeout_ms: Some(0),
                startup_timeout_ms: None,
                env: std::collections::BTreeMap::new(),
                config: serde_json::Value::Null,
            };

        let non_weakening = super::collect_guard_rule_summaries_from_plugins(
            &[make_plugin(&global_enabled, &overlay_disable)],
            dir.path(),
        );
        assert_eq!(
            non_weakening,
            vec![
                "file-edits (PermissionRequest)",
                "auto-classifier (PermissionRequest)",
            ],
            "overlay must not turn off globally enabled presets in summary"
        );

        let opt_in = super::collect_guard_rule_summaries_from_plugins(
            &[make_plugin(&global_disabled, &overlay_enable)],
            dir.path(),
        );
        assert_eq!(
            opt_in,
            vec!["auto-classifier (PermissionRequest)"],
            "overlay may enable auto_classifier when global left it disabled"
        );
    }

    #[test]
    fn resolve_themes_dir_probes_directory_and_file_sources() {
        let dir = TempDir::new().expect("tempdir");
        let config_dir = dir.path().join("ox");
        let themes_dir = config_dir.join("themes");
        std::fs::create_dir_all(&themes_dir).expect("create themes dir");
        let config_file = config_dir.join("config.toml");
        std::fs::write(&config_file, "").expect("write config.toml");

        assert_eq!(
            resolve_themes_dir(Some(&config_dir)),
            (Some(themes_dir.clone()), true),
            "directory source_path must probe <dir>/themes rather than <dir>/../themes"
        );
        assert_eq!(
            resolve_themes_dir(Some(&config_file)),
            (Some(themes_dir), true),
            "file source_path must probe <parent>/themes"
        );

        let empty_dir = dir.path().join("empty-ox");
        std::fs::create_dir_all(&empty_dir).expect("create empty config dir");
        let (fallback, is_local) = resolve_themes_dir(Some(&empty_dir));
        assert_eq!(fallback, ox_tui::default_themes_dir());
        assert!(!is_local);
    }

    #[tokio::test]
    async fn acp_session_factory_doctor_ignores_directory_source_path() {
        let dir = TempDir::new().expect("workdir");
        let config_dir = TempDir::new().expect("config dir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let mut runtime = test_resolved_runtime();
        runtime.tui.source_path = Some(config_dir.path().to_path_buf());
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir.path().to_path_buf(),
                trust: TrustDecision::Untrusted,
                runtime,
                wire: Arc::clone(&wire),
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::new(WorkspaceHostCallback::new(
                    dir.path().to_path_buf(),
                    wire,
                    TEST_MODEL.to_owned(),
                    None,
                    None,
                )),
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: None,
            session_db: Some(dir.path().join("sessions.db")),
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: false,
        };

        let mut client = AcpTestClient::spawn(factory);
        let session_id = client.new_session(1, dir.path()).await;
        ox_jsonrpc::write_message(
            &mut client.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "/doctor" }],
                },
            }),
        )
        .await
        .expect("send /doctor prompt");

        let mut reply_text = String::new();
        loop {
            let line = ox_jsonrpc::read_line(&mut client.rx)
                .await
                .expect("read")
                .expect("frame");
            let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
            if msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && let Some(text) = msg["params"]["update"]["content"]["text"].as_str()
            {
                reply_text.push_str(text);
            }
            if msg.get("id") == Some(&serde_json::json!(2)) {
                assert_eq!(msg["result"]["stopReason"], "end_turn");
                break;
            }
        }
        client.finish().await;

        assert!(
            reply_text.contains("environment"),
            "ACP /doctor should return a report instead of a directory-read error: {reply_text}"
        );
        assert!(
            !reply_text.contains("Is a directory"),
            "ACP /doctor must not pass ConfigSource::Dir as explicit config file: {reply_text}"
        );
    }

    #[tokio::test]
    async fn shared_model_resolver_propagates_model_switch_to_host_complete_and_reloader() {
        let dir = TempDir::new().expect("tempdir");
        let wire_a = Arc::new(ScriptedWire::from_turns([]));
        let wire_b = Arc::new(ScriptedWire::from_turns([
            text_turn("complete-after-switch"),
            text_turn("complete-after-reload"),
        ]));
        let ws = WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime: test_multi_model_runtime(),
            wire: Arc::clone(&wire_a) as Arc<dyn Wire>,
        };
        let config_resolver = ws
            .runtime
            .build_config_model_resolver(Arc::clone(&ws.wire), ws.runtime.model.reasoning_effort);
        let shared_resolver: Arc<dyn ox_core::subagent::ModelResolver> = config_resolver.clone();
        let skills = Arc::new(ox_core::skills::SkillRegistry::new());
        let agent_cfg = ws.runtime.agent_config(None, None);
        let mut assembled =
            ws.assemble_agent_without_plugins(crate::workspace::AssembleAgentInputs {
                agent_cfg,
                skills: Arc::clone(&skills),
                channels: crate::workspace::PluginChannels::default(),
                model_resolver: Some(Arc::clone(&shared_resolver)),
                permission_handler: None,
                mailbox: None,
                session_store: None,
                team_event_tx: None,
            });

        let switched_target = ox_core::subagent::ResolvedModelTarget {
            wire: Arc::clone(&wire_b) as Arc<dyn Wire>,
            model: TEST_MODEL_ALT.to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            reasoning_effort: None,
            catalog_model: None,
        };
        config_resolver.set_default_target_with_key(switched_target, Some("alt".to_owned()));

        let res = assembled
            .host_callback
            .handle_request(
                HOST_METHOD_COMPLETE,
                serde_json::json!({
                    "prompt": "ping",
                }),
            )
            .await
            .expect("host/complete after model switch should succeed");
        let complete: HostCompleteResult =
            serde_json::from_value(res).expect("deserialize host/complete result");
        assert_eq!(complete.content, "complete-after-switch");

        ws.rebuild_agent_plugins(
            &mut assembled.agent,
            &[],
            Vec::new(),
            crate::workspace::PluginApplyInputs {
                host_callback: &assembled.host_callback,
                skills: &skills,
                explicit_system: None,
                model_resolver: Some(Arc::clone(&shared_resolver)),
                permission_handler: None,
                mailbox: None,
                session_store: None,
                team: None,
            },
        );
        let res_after_reload = assembled
            .host_callback
            .handle_request(
                HOST_METHOD_COMPLETE,
                serde_json::json!({
                    "prompt": "ping again",
                }),
            )
            .await
            .expect("host/complete after plugin reload should keep shared resolver");
        let complete_after_reload: HostCompleteResult =
            serde_json::from_value(res_after_reload).expect("deserialize host/complete result");
        assert_eq!(complete_after_reload.content, "complete-after-reload");

        let recorded = wire_b.recorded_requests();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].model, TEST_MODEL_ALT);
        assert_eq!(recorded[1].model, TEST_MODEL_ALT);
        assert_eq!(wire_a.recorded_requests().len(), 0);
    }

    #[tokio::test]
    async fn acp_concurrent_sessions_preserve_distinct_session_ids() {
        let dir = TempDir::new().expect("tempdir");
        let hook_log = dir.path().join("permission-hook.json");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let hook_runner = HookRunner::new(vec![ox_core::hooks::HookConfig {
            event: ox_core::hooks::HookEvent::PermissionRequest,
            matchers: vec!["bash".to_owned()],
            command: vec!["tee".into(), hook_log.display().to_string()],
            timeout_ms: Some(5_000),
            on_error: ox_core::hooks::HookErrorPolicy::default(),
        }]);
        host_callback.set_hooks(hook_runner.clone());
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: dir.path().to_path_buf(),
                trust: TrustDecision::Untrusted,
                runtime: test_resolved_runtime(),
                wire,
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::clone(&host_callback),
                hook_runner,
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: None,
            },
            session_store: None,
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: false,
        };

        let _session_a = factory
            .create_session(ox_acp::AcpSessionRequest {
                session_id: "session-a".to_owned(),
                cwd: None,
                permission_handler: Arc::new(AllowAllPermissionHandler),
            })
            .await
            .expect("create session-a");
        let _session_b = factory
            .create_session(ox_acp::AcpSessionRequest {
                session_id: "session-b".to_owned(),
                cwd: None,
                permission_handler: Arc::new(AllowAllPermissionHandler),
            })
            .await
            .expect("create session-b");

        for (requested, expected) in [
            (Some("session-a"), Some("session-a")),
            (Some("session-b"), Some("session-b")),
            (None, None),
        ] {
            let mut params = serde_json::json!({
                "tool_name": "bash",
                "arguments": { "command": "echo ok" },
            });
            if let Some(sid) = requested {
                params["session_id"] = serde_json::json!(sid);
            }
            _ = host_callback
                .handle_request(ox_core::plugin::HOST_METHOD_ASK_PERMISSION, params)
                .await
                .expect("host/ask_permission should succeed");

            let recorded: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&hook_log).expect("read hook log"))
                    .expect("parse hook payload json");
            assert_eq!(
                recorded
                    .get("session_id")
                    .and_then(serde_json::Value::as_str),
                expected,
                "host/ask_permission with requested={requested:?}"
            );
        }
    }

    fn text_only_startup_catalog_model() -> ox_core::catalog::CatalogModel {
        ox_core::catalog::CatalogModel {
            id: TEST_MODEL.to_owned(),
            name: None,
            wire: ox_core::config::ProviderWire::OpenAi,
            context_window: 64_000,
            max_output_tokens: 4_096,
            supports_reasoning: false,
            supported_efforts: Vec::new(),
            input_modalities: vec![ox_core::catalog::InputModality::Text],
            max_attachment_bytes: None,
            pricing: Some(ox_core::catalog::ModelPricing {
                input: 1.0,
                output: 2.0,
                cache_read: 0.1,
                cache_write: 0.5,
            }),
        }
    }

    fn build_startup_catalog_factory(startup_dir: &Path, wire: Arc<dyn Wire>) -> AcpSessionFactory {
        let host_callback = Arc::new(WorkspaceHostCallback::new(
            startup_dir.to_path_buf(),
            Arc::clone(&wire),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let startup_model = text_only_startup_catalog_model();
        let mut runtime = test_resolved_runtime();
        runtime.model.context_window = Some(64_000);
        runtime.model.max_output_tokens = Some(4_096);
        runtime.model.pricing = startup_model.pricing;
        runtime.model.catalog_model = Some(startup_model.clone());
        let startup_resolver = Arc::new(ox_core::attachments::AttachmentResolver::new(
            runtime.extensions.attachments.clone(),
            startup_model,
        ));
        AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: startup_dir.to_path_buf(),
                trust: TrustDecision::Allowed,
                runtime,
                wire,
            },
            plugins: WorkspacePlugins {
                host_callback,
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_resolver: Some(startup_resolver),
            },
            session_store: None,
            session_db: None,
            explicit_config: None,
            explicit_system: None,
            cli_reasoning_effort: None,
            max_turns: None,
            trust_flag: true,
        }
    }

    #[tokio::test]
    async fn acp_trusted_session_in_other_project_uses_project_catalog_metadata() {
        let startup_dir = TempDir::new().expect("startup tempdir");
        let project_dir = TempDir::new().expect("project tempdir");
        let project_ox = project_dir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create project .ox");
        std::fs::write(
            project_ox.join("models.toml"),
            formatdoc! {r#"
                [[models]]
                id = "{TEST_MODEL}"
                provider_wire = "openai"
                context_window = 256000
                max_output_tokens = 16384
                input_modalities = ["text", "image", "pdf"]
                max_attachment_bytes = 2097152
                pricing = {{ input = 4.0, output = 12.0, cache_read = 0.4, cache_write = 5.0 }}
            "#},
        )
        .expect("write project models.toml");

        let wire = Arc::new(ScriptedWire::from_turns([
            ox_core::test_support::text_turn_with_usage("ok", 1_000, 0),
        ]));
        let factory =
            build_startup_catalog_factory(startup_dir.path(), Arc::clone(&wire) as Arc<dyn Wire>);

        let mut client = AcpTestClient::spawn(factory);
        let session_id = client.new_session(1, project_dir.path()).await;
        ox_jsonrpc::write_message(
            &mut client.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [
                        { "type": "text", "text": "describe image" },
                        { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                    ],
                },
            }),
        )
        .await
        .expect("send prompt with image");

        let mut usage_update = None;
        while let Some(line) = ox_jsonrpc::read_line(&mut client.rx).await.expect("read") {
            let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
            if msg["params"]["update"]["sessionUpdate"] == "usage_update" {
                usage_update = Some(msg["params"]["update"].clone());
            }
            if msg.get("id") == Some(&serde_json::json!(2)) {
                assert_eq!(msg["result"]["stopReason"], "end_turn");
                break;
            }
        }

        let usage = usage_update.expect("usage_update notification");
        assert_eq!(usage["size"], serde_json::json!(256_000));
        assert_eq!(usage["cost"]["amount"], serde_json::json!(0.004));

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].max_output_tokens, Some(16_384));
        let has_image = recorded[0].messages.iter().any(|msg| {
            msg.content.iter().any(|block| {
                matches!(
                    block,
                    ox_core::message::ContentBlock::Attachment { media_type, .. }
                        if media_type == "image/png"
                )
            })
        });
        assert!(
            has_image,
            "project catalog image modality should pass through"
        );

        client.finish().await;
    }

    #[tokio::test]
    async fn acp_session_without_catalog_model_still_enforces_error_attachment_policy() {
        let startup_dir = TempDir::new().expect("startup tempdir");
        let project_dir = TempDir::new().expect("project tempdir");
        let wire = Arc::new(ScriptedWire::from_turns([]));
        let mut factory =
            build_startup_catalog_factory(startup_dir.path(), Arc::clone(&wire) as Arc<dyn Wire>);
        factory.ws.runtime.extensions.attachments.policy = ox_core::config::AttachmentPolicy::Error;

        let mut client = AcpTestClient::spawn(factory);
        let session_id = client.new_session(1, project_dir.path()).await;
        ox_jsonrpc::write_message(
            &mut client.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [
                        { "type": "text", "text": "describe image" },
                        { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                    ],
                },
            }),
        )
        .await
        .expect("send prompt with image");

        let mut prompt_resp = None;
        while let Some(line) = ox_jsonrpc::read_line(&mut client.rx).await.expect("read") {
            let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
            if msg.get("id") == Some(&serde_json::json!(2)) {
                prompt_resp = Some(msg);
                break;
            }
        }

        let resp = prompt_resp.expect("prompt error response");
        let err_msg = resp["error"]["message"]
            .as_str()
            .expect("error message should be present");
        assert!(
            err_msg.contains("rejected by attachment policy"),
            "expected attachment policy error, got: {err_msg}"
        );
        assert_eq!(wire.recorded_requests().len(), 0);

        client.finish().await;
    }
}
