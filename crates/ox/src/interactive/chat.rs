//! Interactive TUI chat entrypoint, wiring, and live plugin reloading.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use async_trait::async_trait;
use ox_core::agent::{Agent, CancellationToken, PermissionHandler, steering_channel};
use ox_core::config::{AgentProfile, Config, default_bundled_package_dirs};
use ox_core::hooks::HookEvent;
use ox_core::mailbox::{AgentMailbox, MailboxError, ROOT_PEER_ID};
use ox_core::permissions::SessionMode as PermissionSessionMode;
use ox_core::plugin::{
    EnqueueDelivery, HostEnqueuePromptParams, HostListCommandsParams, HostListCommandsResult,
    HostSelectParams, HostSelectResult, PluginClient, PluginConfig, PluginHint,
    PluginLifecycleEvent, PluginNoticeEvent, PluginTaskEvent, RpcError,
};
use ox_core::prompt::PromptSection;
use ox_core::session::{
    INTERACTIVE_PLACEHOLDER_TITLE, SessionStore, generate_session_id, with_session_store,
};
use ox_core::subagent::{ConfigModelResolver, ModelResolver, TeamEvent, TeamHandle};
use ox_core::trust::TrustDecision;
use ox_sys::sync::{lock_unpoisoned, read_unpoisoned};
use ox_tui::{
    App, DaemonSessionStartup, DaemonTuiOptions, HintStore, HistoryStore, PendingPluginUiRequest,
    PluginReloadOutcome, PluginReloader, PreparedPlugins, SinglePluginReloadOutcome, Theme,
    TrustPromptChoice, UiStateStore, WorkspaceTrustPrompt, prompt_workspace_trust_tui,
};
use tokio::sync::{mpsc, oneshot};

use super::WorkspaceDoctorRunner;
use super::tui_config::{ParsedTuiConfig, parse_tui_config, resolve_theme};
use crate::ChatArgs;
use crate::auth::{StandaloneAuthContext, WorkspaceAuthLoginExecutor};
use crate::daemon::{DaemonClientTargetRequest, DaemonOverrideMode, resolve_daemon_client_target};
use crate::doctor::DoctorArgs;
use crate::runtime::{
    ActiveProfile, ModelRuntime, WorkspaceExtensions, resolve_config_source,
    resolve_default_config_path, resolve_tui_from_loaded, resolve_workdir,
};
use crate::sessions::{SessionContext, SessionMode, open_optional_session_store, prepare_session};
use crate::workspace::{
    AssembleAgentInputs, EnqueuePromptFuture, EnqueuePromptHandler, HostListCommandsFuture,
    HostListCommandsHandler, HostSelectFuture, HostSelectHandler, InitialSessionMode,
    PluginApplyInputs, PluginChannels, PreparedSinglePlugin, PreparedWorkspacePlugins,
    ProcessPluginDiscoveryEnv, ResolveWorkspaceOptions, WorkspaceHostCallback, WorkspaceRuntime,
    collect_plugin_prompt_sections_by_plugin, flatten_plugin_prompt_sections,
    persist_workspace_trust, prepare_workspace_trust_prompt, resolve_effective_plugins_with_ctx,
    resolve_initial_session_mode, resolve_session_trust, shutdown_plugins,
    start_peer_session_handle, update_plugin_prompt_section_cache,
};

pub(super) type ActivePlugins = Arc<Mutex<Vec<Arc<PluginClient>>>>;

#[derive(Debug, Clone)]
pub(super) struct ChatBuildOptions {
    pub(super) bundled_package_dirs: Option<Vec<PathBuf>>,
    pub(super) register_peer_ipc: bool,
    pub(super) force_untrusted: bool,
    #[cfg(test)]
    pub(super) disable_cache_catalog: bool,
}

impl ChatBuildOptions {
    pub(super) const fn interactive(force_untrusted: bool) -> Self {
        Self {
            bundled_package_dirs: None,
            register_peer_ipc: true,
            force_untrusted,
            #[cfg(test)]
            disable_cache_catalog: false,
        }
    }

    #[cfg(test)]
    pub(super) fn isolated_for_test() -> Self {
        Self {
            bundled_package_dirs: Some(Vec::new()),
            register_peer_ipc: false,
            force_untrusted: false,
            disable_cache_catalog: true,
        }
    }
}

enum TrustPromptOutcome {
    Proceed,
    Untrusted,
    Quit,
}

pub(crate) async fn run_chat(chat: ChatArgs, config_from_cli: bool) -> Result<()> {
    let daemon_target = resolve_daemon_client_target(DaemonClientTargetRequest {
        flags: &chat.daemon,
        detach: false,
        workspace: &chat.workspace,
        storage: &chat.session.storage,
        config_from_cli,
        mode: DaemonOverrideMode::Chat,
    })
    .await?;
    let workdir = resolve_workdir(chat.workspace.cwd.clone())?;
    let untrusted = match confirm_interactive_workspace_trust(
        &workdir,
        chat.workspace.trust,
        chat.workspace.provider.config.as_deref(),
    )? {
        TrustPromptOutcome::Proceed => false,
        TrustPromptOutcome::Untrusted => true,
        TrustPromptOutcome::Quit => return Ok(()),
    };
    if let Some(target) = daemon_target {
        return Box::pin(run_chat_via_daemon(
            chat,
            workdir,
            target.socket_path,
            untrusted,
        ))
        .await;
    }

    let (agent, app, active_plugins) = Box::pin(build_chat_agent(
        chat,
        resolve_default_config_path(),
        ChatBuildOptions::interactive(untrusted),
    ))
    .await?;
    let team = app.team().cloned();
    let result = Box::pin(ox_tui::run_tui(agent, app)).await;
    let latest_plugins = std::mem::take(&mut *lock_unpoisoned(&active_plugins));
    shutdown_team_and_plugins(team.as_ref(), &latest_plugins).await;
    result
}

fn confirm_interactive_workspace_trust(
    workdir: &Path,
    trust_flag: bool,
    explicit_config: Option<&Path>,
) -> Result<TrustPromptOutcome> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(TrustPromptOutcome::Proceed);
    }

    let Some(detected_items) = prepare_workspace_trust_prompt(workdir, trust_flag) else {
        return Ok(TrustPromptOutcome::Proceed);
    };
    let prompt = WorkspaceTrustPrompt {
        workdir: workdir.to_path_buf(),
        detected_items,
    };
    let theme = resolve_trust_prompt_theme(explicit_config);
    match prompt_workspace_trust_tui(&prompt, &theme)? {
        TrustPromptChoice::Trust => {
            persist_workspace_trust(workdir)?;
            Ok(TrustPromptOutcome::Proceed)
        }

        TrustPromptChoice::Untrusted => Ok(TrustPromptOutcome::Untrusted),
        TrustPromptChoice::Quit => Ok(TrustPromptOutcome::Quit),
    }
}

fn resolve_trust_prompt_theme(explicit_config: Option<&Path>) -> Theme {
    let config_source = resolve_config_source(
        explicit_config.map(Path::to_path_buf),
        resolve_default_config_path(),
    );
    let source_path = config_source.as_ref().map(|src| src.path().to_path_buf());
    let Some(Ok(mut loaded)) = config_source.map(|src| src.load()) else {
        return Theme::default();
    };
    let raw_tui = resolve_tui_from_loaded(&mut loaded, source_path.as_deref());
    resolve_theme(raw_tui.theme.as_deref()).unwrap_or_default()
}

async fn run_chat_via_daemon(
    chat: ChatArgs,
    workdir: PathBuf,
    socket_path: PathBuf,
    untrusted: bool,
) -> Result<()> {
    let session_mode = chat.session.to_mode()?;
    let startup = match session_mode.as_ref() {
        Some(SessionMode::Resume(id)) => DaemonSessionStartup::Resume(id.clone()),
        Some(SessionMode::Continue) => DaemonSessionStartup::Continue,
        Some(SessionMode::Fork(id)) => DaemonSessionStartup::Fork(Some(id.clone())),
        Some(SessionMode::ForkLatest) => DaemonSessionStartup::Fork(None),
        Some(SessionMode::Pick) => DaemonSessionStartup::Pick,
        Some(SessionMode::New) | None => DaemonSessionStartup::New,
    };

    let client = ox_daemon::DaemonClient::connect_or_autostart(&socket_path, None, &[]).await?;
    let app = build_daemon_tui_app(
        chat.workspace.provider.config.as_deref(),
        &workdir,
        chat.session.storage.session_db.clone(),
        session_mode.is_some(),
        false,
        untrusted,
    )?;

    let options = DaemonTuiOptions {
        cwd: workdir,
        startup,
        initial_model: chat.workspace.provider.model,
        initial_effort: chat.workspace.provider.reasoning_effort,
        initial_mode: chat.workspace.mode,
        untrusted,
    };
    let exit = Box::pin(ox_tui::run_tui_daemon(client, options, app)).await?;
    if let Some(notice) = exit.detach_notice() {
        eprintln!("{notice}");
    }
    Ok(())
}

struct DaemonTuiDiscovery<'a> {
    default_config_path: Option<PathBuf>,
    trust: TrustDecision,
    plugin_env: &'a ProcessPluginDiscoveryEnv,
    bundled_package_dirs: Option<&'a [PathBuf]>,
}

/// Builds a lightweight [`App`] for daemon-backed TUI sessions (`ox --daemon` and TTY `ox attach`)
/// without instantiating `Agent`, `Wire`, or core plugins in the client process.
pub(crate) fn build_daemon_tui_app(
    explicit_config: Option<&Path>,
    workdir: &Path,
    session_db: Option<PathBuf>,
    load_session_store: bool,
    read_only: bool,
    untrusted: bool,
) -> Result<App> {
    let trust = resolve_session_trust(workdir, false, untrusted);
    let plugin_env = ProcessPluginDiscoveryEnv::from_process();
    build_daemon_tui_app_with(
        explicit_config,
        workdir,
        session_db,
        load_session_store,
        read_only,
        &DaemonTuiDiscovery {
            default_config_path: resolve_default_config_path(),
            trust,
            plugin_env: &plugin_env,
            bundled_package_dirs: None,
        },
    )
}

fn build_daemon_tui_app_with(
    explicit_config: Option<&Path>,
    workdir: &Path,
    session_db: Option<PathBuf>,
    load_session_store: bool,
    read_only: bool,
    discovery: &DaemonTuiDiscovery<'_>,
) -> Result<App> {
    let config_source = resolve_config_source(
        explicit_config.map(Path::to_path_buf),
        discovery.default_config_path.clone(),
    );
    let source_path = config_source.as_ref().map(|src| src.path().to_path_buf());
    let mut loaded = match config_source {
        Some(src) => match discovery.bundled_package_dirs {
            Some(dirs) => src.load_with_bundled(dirs)?,
            None => src.load()?,
        },
        None => match discovery.bundled_package_dirs {
            Some(dirs) => Config::load_bundled_only(dirs)?,
            None => Config::load_bundled_only(&default_bundled_package_dirs())?,
        },
    };
    let default_model = loaded.config.default_model.clone().unwrap_or_default();
    let raw_tui = resolve_tui_from_loaded(&mut loaded, source_path.as_deref());
    let extensions = WorkspaceExtensions::take_from(&mut loaded, source_path.as_deref())?;
    let parsed_tui = parse_tui_config(raw_tui)?;
    let plugin_ctx = discovery.plugin_env.context(
        workdir,
        discovery.trust,
        &extensions.referenced_auth_plugins,
    );
    let plugin_count =
        resolve_effective_plugins_with_ctx(&extensions.configured_plugins, &plugin_ctx).len();
    let (notice_tx, notice_rx) = mpsc::unbounded_channel();
    let active_model_key = (!default_model.is_empty()).then(|| default_model.clone());
    let mut app = App::new(default_model)
        .with_daemon_mode(true)
        .with_read_only(read_only)
        .with_workspace_trust(discovery.trust == TrustDecision::Allowed)
        .with_sandbox_enabled(extensions.sandbox.enabled)
        .with_plugin_count_override(plugin_count)
        .with_plugin_notice_receiver(notice_rx)
        .with_auth_login_executor(Arc::new(WorkspaceAuthLoginExecutor::for_daemon(
            explicit_config.map(Path::to_path_buf),
            discovery.default_config_path.clone(),
            workdir.to_path_buf(),
            notice_tx,
        )));
    if let Some(key) = active_model_key {
        app = app.with_active_model_key(key);
    }
    let mut app = apply_tui_config(app, parsed_tui, workdir, extensions.attachments.max_bytes);
    if let Some(hint_store) = HintStore::open_default() {
        app = app.with_hint_store(hint_store);
    }
    if let Some(history_store) = HistoryStore::open_default() {
        app = app.with_history_store(history_store);
    }
    if let Some(ui_state_store) = UiStateStore::open_default() {
        app = app.with_ui_state_store(ui_state_store);
    }
    let doctor_args = DoctorArgs {
        config: explicit_config.map(Path::to_path_buf),
        cwd: Some(workdir.to_path_buf()),
        trust: false,
        session_db: session_db.clone(),
        stats_db: None,
        json: false,
    };
    app = app.with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)));
    if load_session_store
        && let Ok(Some(store)) = open_optional_session_store(Some(&SessionMode::New), session_db)
    {
        app = app.with_session_store(store);
    }
    Ok(app)
}

async fn shutdown_team_and_plugins(team: Option<&Arc<TeamHandle>>, plugins: &[Arc<PluginClient>]) {
    if let Some(team) = team {
        _ = team.shutdown_all().await;
    }
    shutdown_plugins(plugins).await;
}

pub(super) async fn build_chat_agent(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
    options: ChatBuildOptions,
) -> Result<(Agent, App, ActivePlugins)> {
    let config_path = chat.workspace.provider.config.clone();
    let cli_mode = chat.workspace.mode;
    let session_mode = chat.session.to_mode()?;
    let (mut ws, doctor_args) =
        resolve_chat_workspace(&chat, default_config_path.clone(), &options).await?;
    let has_plugins = has_enabled_plugins(&ws);
    let startup_mode = resolve_chat_startup_session_mode(&ws, cli_mode, has_plugins)?;
    let (permission_handler, permission_cache, permission_rx) = init_chat_permissions();
    let explicit_system = chat.workspace.provider.system;
    let agent_cfg = ws
        .runtime
        .agent_config(explicit_system.clone(), chat.workspace.max_turns);
    let session_store =
        open_optional_session_store(session_mode.as_ref(), chat.session.storage.session_db)?;
    let (chat_channels, receivers) = init_chat_channels();
    let (mailbox, mailbox_notify) = init_root_mailbox();
    let config_model_resolver = ws
        .runtime
        .build_config_model_resolver(Arc::clone(&ws.wire), agent_cfg.reasoning_effort);
    let shared_model_resolver: Arc<dyn ModelResolver> = config_model_resolver.clone();
    let assembled = ws.assemble_agent_without_plugins(
        AssembleAgentInputs {
            agent_cfg,
            explicit_system: explicit_system.clone(),
            channels: chat_channels.plugins,
            model_resolver: Some(Arc::clone(&shared_model_resolver)),
            permission_handler: Some(Arc::clone(&permission_handler)),
            mailbox: Some(Arc::clone(&mailbox)),
            session_store: session_store.clone(),
            team_event_tx: Some(chat_channels.team_event),
        },
        startup_mode.mode(),
    );
    let notice_tx = chat_channels.notice.clone();
    assembled
        .host_callback
        .set_notice_sender(Some(chat_channels.notice));
    let active_plugins: ActivePlugins = Arc::new(Mutex::new(assembled.plugins.clone()));
    let setup = setup_chat_app_and_session(
        &mut ws,
        Arc::clone(&config_model_resolver),
        assembled.agent,
        assembled.team.as_ref(),
        &assembled.plugins,
        ChatRuntimeWiring {
            receivers,
            permission_rx,
            permission_cache,
            mailbox: Arc::clone(&mailbox),
            mailbox_notify,
            session_store: session_store.clone(),
            session_mode: session_mode.as_ref(),
            startup_mode,
        },
    )
    .await;
    let (app, agent, session_title) = match setup {
        Ok(attached) => attached,
        Err(err) => {
            shutdown_team_and_plugins(assembled.team.as_ref(), &assembled.plugins).await;
            return Err(err);
        }
    };
    wire_standalone_enqueue_prompt(&assembled.host_callback, &mailbox, &app);
    let plugin_ui_rx = wire_standalone_plugin_ui(&assembled.host_callback);
    let auth_executor = build_standalone_auth_executor(
        config_path.clone(),
        default_config_path.clone(),
        &ws,
        notice_tx,
        config_model_resolver,
        &active_plugins,
    );
    let app = finalize_chat_app(app, &mailbox, &ws, session_title, options.register_peer_ipc)
        .with_plugin_ui_receiver(plugin_ui_rx)
        .with_doctor_runner(Arc::new(WorkspaceDoctorRunner::new(doctor_args)))
        .with_auth_login_executor(auth_executor)
        .with_plugin_reloader(Arc::new(WorkspacePluginReloader {
            active_profile: Mutex::new(ws.runtime.active_profile.clone()),
            ws,
            config_path,
            default_config_path,
            host_callback: assembled.host_callback,
            explicit_system,
            cli_max_turns: chat.workspace.max_turns,
            model_resolver: shared_model_resolver,
            permission_handler: Some(permission_handler),
            mailbox: Some(mailbox),
            session_store,
            team: assembled.team,
            lifecycle_tx: Some(chat_channels.lifecycle),
            active_plugins: Arc::clone(&active_plugins),
            manifest_to_config: Mutex::default(),
            plugin_prompt_sections: Mutex::default(),
        }))
        .with_startup_plugin_load(has_plugins);
    Ok((agent, app, active_plugins))
}

struct ChatRuntimeWiring<'a> {
    receivers: ChatReceivers,
    permission_rx: ox_tui::PermissionRequestReceiver,
    permission_cache: Arc<ox_core::permissions::SessionPermissionCache>,
    mailbox: Arc<AgentMailbox>,
    mailbox_notify: Arc<tokio::sync::Notify>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_mode: Option<&'a SessionMode>,
    startup_mode: InitialSessionMode,
}

async fn setup_chat_app_and_session(
    ws: &mut WorkspaceRuntime,
    model_resolver: Arc<ConfigModelResolver>,
    agent: Agent,
    team: Option<&Arc<TeamHandle>>,
    plugins: &[Arc<PluginClient>],
    mut wiring: ChatRuntimeWiring<'_>,
) -> Result<(App, Agent, Option<String>)> {
    if team.is_none() {
        wiring.receivers.team_event = None;
    }
    let app = build_chat_app(
        ws,
        model_resolver,
        plugins.to_vec(),
        wiring.receivers,
        HintStore::open_default(),
        HistoryStore::open_default(),
    )?;
    let app = configure_chat_app_runtime(
        app,
        &agent,
        team,
        wiring.permission_rx,
        wiring.permission_cache,
        wiring.mailbox,
        wiring.mailbox_notify,
    );
    attach_chat_session(
        wiring.startup_mode.apply_to_app(app),
        agent,
        wiring.session_store,
        wiring.session_mode,
        &ws.runtime.model.wire_model,
        &ws.workdir,
    )
    .await
}

async fn resolve_chat_workspace(
    chat: &ChatArgs,
    default_config_path: Option<PathBuf>,
    options: &ChatBuildOptions,
) -> Result<(WorkspaceRuntime, DoctorArgs)> {
    let ws = WorkspaceRuntime::resolve(
        &chat.workspace,
        default_config_path,
        ResolveWorkspaceOptions {
            clear_reasoning_effort: false,
            bundled_package_dirs: options.bundled_package_dirs.clone(),
            force_untrusted: options.force_untrusted,
            #[cfg(test)]
            disable_cache_catalog: options.disable_cache_catalog,
        },
    )
    .await?;
    let doctor_args = build_chat_doctor_args(chat, &ws);
    Ok((ws, doctor_args))
}

fn resolve_chat_startup_session_mode(
    ws: &WorkspaceRuntime,
    cli_mode: Option<PermissionSessionMode>,
    has_plugins: bool,
) -> Result<InitialSessionMode> {
    let extensions = &ws.runtime.extensions;
    let command_classifier = extensions
        .hooks
        .iter()
        .any(|hook| hook.event == HookEvent::PermissionRequest);
    let available = (command_classifier || !has_plugins).then_some(command_classifier);
    resolve_initial_session_mode(cli_mode, extensions.session_mode, available)
}

impl InitialSessionMode {
    fn apply_to_app(self, app: App) -> App {
        match self {
            Self::Default(_) => app,
            Self::Selected(_) => app.with_user_selected_session_mode(),
            Self::PendingAuto => app.with_pending_auto_mode(),
            Self::AutoUnavailable => app.with_auto_mode_unavailable_notice(),
        }
    }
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

struct ChatSenders {
    plugins: PluginChannels,
    lifecycle: mpsc::UnboundedSender<PluginLifecycleEvent>,
    notice: mpsc::UnboundedSender<PluginNoticeEvent>,
    team_event: mpsc::UnboundedSender<TeamEvent>,
}

fn init_chat_channels() -> (ChatSenders, ChatReceivers) {
    let (hint_tx, hint_rx) = mpsc::unbounded_channel();
    let (lifecycle_tx, lifecycle_rx) = mpsc::unbounded_channel();
    let (task_event_tx, task_event_rx) = mpsc::unbounded_channel();
    let (notice_tx, notice_rx) = mpsc::unbounded_channel();
    let (team_event_tx, team_event_rx) = mpsc::unbounded_channel();
    (
        ChatSenders {
            plugins: PluginChannels {
                hint: Some(hint_tx),
                lifecycle: None,
                task_event: Some(task_event_tx),
            },
            lifecycle: lifecycle_tx,
            notice: notice_tx,
            team_event: team_event_tx,
        },
        ChatReceivers {
            hint: hint_rx,
            lifecycle: lifecycle_rx,
            task_event: task_event_rx,
            notice: notice_rx,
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

fn wire_standalone_enqueue_prompt(
    host_callback: &WorkspaceHostCallback,
    mailbox: &Arc<AgentMailbox>,
    app: &App,
) {
    host_callback.set_enqueue_prompt_handler(Some(standalone_enqueue_prompt_handler(
        host_callback.session_id_handle(),
        Arc::clone(mailbox),
        app.root_busy_flag(),
    )));
}

fn standalone_enqueue_prompt_handler(
    session_id_handle: Arc<RwLock<Option<String>>>,
    mailbox: Arc<AgentMailbox>,
    root_busy: Arc<AtomicBool>,
) -> EnqueuePromptHandler {
    Arc::new(
        move |params: HostEnqueuePromptParams| -> EnqueuePromptFuture {
            let session_id_handle = Arc::clone(&session_id_handle);
            let mailbox = Arc::clone(&mailbox);
            let root_busy = Arc::clone(&root_busy);
            Box::pin(async move {
                let active_session_id = read_unpoisoned(&session_id_handle).clone();
                if params.session_id != active_session_id {
                    return Ok(EnqueueDelivery::SessionNotFound);
                }

                let steer = root_busy.load(Ordering::Acquire) && params.steer_if_busy;
                if !steer && !params.wake_if_idle {
                    return Ok(EnqueueDelivery::SessionNotFound);
                }

                let source = params.source.unwrap_or_else(|| "plugin".to_owned());
                let delivery_result = if steer {
                    mailbox.send(source, ROOT_PEER_ID, params.prompt)
                } else {
                    mailbox.send_without_steering(source, ROOT_PEER_ID, params.prompt)
                };
                match delivery_result {
                    Ok(_) if steer => Ok(EnqueueDelivery::QueuedSteering),
                    Ok(_) => Ok(EnqueueDelivery::StartedTurn),
                    Err(MailboxError::UnknownPeer(_)) => Ok(EnqueueDelivery::SessionNotFound),
                    Err(err) => Err(err.to_string()),
                }
            })
        },
    )
}

fn wire_standalone_plugin_ui(
    host_callback: &WorkspaceHostCallback,
) -> mpsc::UnboundedReceiver<PendingPluginUiRequest> {
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    host_callback.set_select_handler(Some(standalone_host_select_handler(ui_tx.clone())));
    host_callback.set_list_commands_handler(Some(standalone_host_list_commands_handler(ui_tx)));
    ui_rx
}

fn build_standalone_auth_executor(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    ws: &WorkspaceRuntime,
    notice_tx: mpsc::UnboundedSender<PluginNoticeEvent>,
    model_resolver: Arc<ConfigModelResolver>,
    active_plugins: &ActivePlugins,
) -> Arc<WorkspaceAuthLoginExecutor> {
    Arc::new(WorkspaceAuthLoginExecutor::for_standalone(
        config_path,
        default_config_path,
        ws.workdir.clone(),
        notice_tx,
        StandaloneAuthContext {
            trust: ws.trust,
            model_resolver,
            active_plugins: Arc::clone(active_plugins),
        },
    ))
}

fn standalone_host_select_handler(
    ui_tx: mpsc::UnboundedSender<PendingPluginUiRequest>,
) -> HostSelectHandler {
    Arc::new(
        move |params: HostSelectParams, cancel: Option<CancellationToken>| -> HostSelectFuture {
            let ui_tx = ui_tx.clone();
            Box::pin(async move {
                if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    return Err(RpcError::request_cancelled("select cancelled"));
                }
                let (reply_tx, reply_rx) = oneshot::channel();
                if ui_tx
                    .send(PendingPluginUiRequest::Select { params, reply_tx })
                    .is_err()
                {
                    return Ok(HostSelectResult::unsupported());
                }
                match cancel {
                    Some(token) => tokio::select! {
                        () = token.cancelled() => Err(RpcError::request_cancelled("select cancelled")),
                        res = reply_rx => Ok(res.unwrap_or_else(|_| HostSelectResult::cancelled())),
                    },
                    None => Ok(reply_rx
                        .await
                        .unwrap_or_else(|_| HostSelectResult::cancelled())),
                }
            })
        },
    )
}

fn standalone_host_list_commands_handler(
    ui_tx: mpsc::UnboundedSender<PendingPluginUiRequest>,
) -> HostListCommandsHandler {
    Arc::new(
        move |_params: HostListCommandsParams| -> HostListCommandsFuture {
            let ui_tx = ui_tx.clone();
            Box::pin(async move {
                let (reply_tx, reply_rx) = oneshot::channel();
                if ui_tx
                    .send(PendingPluginUiRequest::ListCommands { reply_tx })
                    .is_err()
                {
                    return Ok(HostListCommandsResult::default());
                }
                Ok(reply_rx.await.unwrap_or_default())
            })
        },
    )
}

fn finalize_chat_app(
    app: App,
    mailbox: &Arc<AgentMailbox>,
    ws: &WorkspaceRuntime,
    session_title: Option<String>,
    enable_peer_ipc: bool,
) -> App {
    if enable_peer_ipc {
        attach_peer_session_handle(app, mailbox, &ws.workdir, session_title)
    } else {
        app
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

fn init_chat_permissions() -> (
    Arc<dyn PermissionHandler>,
    Arc<ox_core::permissions::SessionPermissionCache>,
    ox_tui::PermissionRequestReceiver,
) {
    let (handler, rx) = ox_tui::permission_channel();
    let cache = handler.session_cache();
    (handler, cache, rx)
}

fn init_root_mailbox() -> (Arc<AgentMailbox>, Arc<tokio::sync::Notify>) {
    let mailbox = Arc::new(AgentMailbox::new());
    let (initial_steering_tx, _initial_steering_rx) = steering_channel();
    let notify = mailbox.register(ROOT_PEER_ID, initial_steering_tx);
    (mailbox, notify)
}

fn apply_tui_config(
    app: App,
    parsed_tui: ParsedTuiConfig,
    workdir: &Path,
    max_attachment_bytes: usize,
) -> App {
    app.with_theme(parsed_tui.theme)
        .with_theme_name(parsed_tui.theme_name)
        .with_themes_dir(parsed_tui.themes_dir)
        .with_themes_dir_config_local(parsed_tui.themes_dir_is_config_local)
        .with_tui_config(parsed_tui.tui_config)
        .with_tui_layers(parsed_tui.tui_preset, parsed_tui.user_tui)
        .with_keymap(parsed_tui.keymap)
        .with_cwd(workdir.display().to_string())
        .with_statusline(parsed_tui.statusline)
        .with_attachment_max_bytes(max_attachment_bytes)
}

struct ChatReceivers {
    hint: mpsc::UnboundedReceiver<(String, PluginHint)>,
    lifecycle: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    task_event: mpsc::UnboundedReceiver<PluginTaskEvent>,
    notice: mpsc::UnboundedReceiver<PluginNoticeEvent>,
    team_event: Option<mpsc::UnboundedReceiver<TeamEvent>>,
}

fn build_chat_app(
    ws: &mut WorkspaceRuntime,
    model_resolver: Arc<ConfigModelResolver>,
    plugins: Vec<Arc<PluginClient>>,
    receivers: ChatReceivers,
    hint_store: Option<HintStore>,
    history_store: Option<HistoryStore>,
) -> Result<App> {
    let parsed_tui = parse_tui_config(std::mem::take(&mut ws.runtime.tui))?;
    let model = &ws.runtime.model;
    let mut app = apply_optional_app_metadata(
        apply_tui_config(
            App::new(&model.wire_model)
                .with_provider(model.provider.wire.as_str())
                .with_model_resolver(model_resolver),
            parsed_tui,
            &ws.workdir,
            ws.runtime.extensions.attachments.max_bytes,
        )
        .with_workspace_trust(ws.trust == TrustDecision::Allowed)
        .with_sandbox_enabled(ws.runtime.extensions.sandbox.enabled)
        .with_max_parallel_tool_calls(ws.runtime.extensions.max_parallel_tool_calls)
        .with_plugins(plugins)
        .with_plugin_hint_receiver(receivers.hint)
        .with_plugin_lifecycle_receiver(receivers.lifecycle)
        .with_plugin_task_event_receiver(receivers.task_event)
        .with_plugin_notice_receiver(receivers.notice),
        hint_store,
        history_store,
        model,
    );
    if let Some(rx) = receivers.team_event {
        app = app.with_team_event_receiver(rx);
    }
    if let Some(active) = &ws.runtime.active_profile {
        app = app.with_active_profile(active.name.clone());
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
    if let Some(ui_state_store) = UiStateStore::open_default() {
        app = app.with_ui_state_store(ui_state_store);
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

pub(super) type AttachChatSessionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(App, Agent, Option<String>)>> + Send + 'a>>;

pub(super) fn attach_chat_session<'a>(
    mut app: App,
    mut agent: Agent,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_mode: Option<&'a SessionMode>,
    wire_model: &'a str,
    workdir: &'a Path,
) -> AttachChatSessionFuture<'a> {
    Box::pin(async move {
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
        let mode = session_mode.clone();
        let model = wire_model.to_owned();
        let workdir = workdir.to_path_buf();
        let active = with_session_store(&store, move |guard| {
            let session_ctx = SessionContext {
                model: &model,
                workdir: &workdir,
                prompt: INTERACTIVE_PLACEHOLDER_TITLE,
            };
            prepare_session(guard, &mode, &session_ctx, std::io::sink())
        })
        .await?;
        if !active.prior_messages.is_empty() {
            app = app
                .with_messages_and_compaction(active.prior_messages, active.has_compaction_summary);
        }
        app.set_session_cost_micros(active.cost_micros);
        app = app.with_session_id(active.id.clone());
        agent = agent.with_session_async(store, active.id).await;
        Ok((app, agent, Some(active.title)))
    })
}

struct WorkspacePluginReloader {
    ws: WorkspaceRuntime,
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    host_callback: Arc<WorkspaceHostCallback>,
    explicit_system: Option<String>,
    cli_max_turns: Option<usize>,
    model_resolver: Arc<dyn ModelResolver>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    mailbox: Option<Arc<AgentMailbox>>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    team: Option<Arc<TeamHandle>>,
    lifecycle_tx: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    active_plugins: ActivePlugins,
    active_profile: Mutex<Option<ActiveProfile>>,
    manifest_to_config: Mutex<BTreeMap<String, String>>,
    plugin_prompt_sections: Mutex<BTreeMap<String, Vec<PromptSection>>>,
}

impl WorkspacePluginReloader {
    fn apply_inputs<'a>(
        &'a self,
        active_profile: Option<&'a AgentProfile>,
    ) -> PluginApplyInputs<'a> {
        PluginApplyInputs {
            host_callback: &self.host_callback,
            explicit_system: self.explicit_system.as_deref(),
            active_profile,
            model_resolver: Arc::clone(&self.model_resolver),
            permission_handler: self.permission_handler.clone(),
            mailbox: self.mailbox.clone(),
            session_store: self.session_store.clone(),
            team: self.team.clone(),
        }
    }

    fn current_pinned_context(&self) -> Vec<String> {
        lock_unpoisoned(&self.active_profile)
            .as_ref()
            .map(|active| active.profile.skills.clone())
            .unwrap_or_default()
    }

    fn collect_cached_prompt_sections(&self, clients: &[Arc<PluginClient>]) -> Vec<PromptSection> {
        let sections = lock_unpoisoned(&self.plugin_prompt_sections);
        flatten_plugin_prompt_sections(clients, &sections)
    }
}

#[async_trait]
impl PluginReloader for WorkspacePluginReloader {
    async fn prepare(&self, reload_config: bool) -> Result<PreparedPlugins> {
        let reloaded_extensions = if reload_config {
            Some(
                self.ws
                    .reload_extensions(
                        self.config_path.as_deref(),
                        self.default_config_path.as_deref(),
                    )
                    .await?,
            )
        } else {
            None
        };
        let pinned_context = self.current_pinned_context();
        let prepared = self
            .ws
            .prepare_plugins(
                Arc::clone(&self.host_callback),
                self.lifecycle_tx.as_ref(),
                reloaded_extensions,
                &pinned_context,
            )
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
            };
        };
        let old_plugins = std::mem::take(&mut *lock_unpoisoned(&self.active_plugins));
        if !old_plugins.is_empty() {
            for old in &old_plugins {
                self.host_callback.fail_client_tasks(old, "plugin reloaded");
            }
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
        let active_profile = lock_unpoisoned(&self.active_profile).clone();
        let (plugins, failed) = self.ws.apply_prepared_plugins(
            agent,
            prepared,
            self.apply_inputs(active_profile.as_ref().map(|active| &active.profile)),
        );
        lock_unpoisoned(&self.active_plugins).clone_from(&plugins);
        PluginReloadOutcome { plugins, failed }
    }

    async fn prepare_one(&self, name: &str) -> Result<PreparedPlugins> {
        let reloaded_extensions = self
            .ws
            .reload_extensions(
                self.config_path.as_deref(),
                self.default_config_path.as_deref(),
            )
            .await?;
        let config_override = lock_unpoisoned(&self.manifest_to_config).get(name).cloned();
        let pinned_context = self.current_pinned_context();
        let prepared = self
            .ws
            .prepare_single_plugin(
                name,
                config_override.as_deref(),
                Arc::clone(&self.host_callback),
                self.lifecycle_tx.as_ref(),
                &reloaded_extensions.plugins,
                &pinned_context,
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

        let (old_client, clients, outcome) = match prepared.client {
            Ok(new_client) => {
                let new_name = new_client.manifest().name.clone();
                lock_unpoisoned(&self.manifest_to_config)
                    .insert(new_name.clone(), prepared.config_name);
                {
                    let mut sections = lock_unpoisoned(&self.plugin_prompt_sections);
                    _ = sections.remove(name);
                    sections.insert(new_name.clone(), prepared.prompt_sections);
                }
                if !prepared.preloaded_context_tags.is_empty() {
                    let mut merged = agent.config().preloaded_context_tags.clone();
                    for tag in prepared.preloaded_context_tags {
                        if !merged.contains(&tag) {
                            merged.push(tag);
                        }
                    }
                    agent.set_preloaded_context_tags(merged);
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
            self.host_callback
                .fail_client_tasks(&old, "plugin reloaded");
            tokio::spawn(async move {
                _ = old.shutdown().await;
            });
        }
        let prompt_sections = self.collect_cached_prompt_sections(&clients);
        let active_profile = lock_unpoisoned(&self.active_profile).clone();
        self.ws.rebuild_agent_plugins(
            agent,
            &clients,
            prompt_sections,
            self.apply_inputs(active_profile.as_ref().map(|active| &active.profile)),
        );
        outcome
    }

    fn apply_service_restart(
        &self,
        agent: &mut Agent,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
        let clients = lock_unpoisoned(&self.active_plugins).clone();
        let prompt_sections = {
            let mut cache = lock_unpoisoned(&self.plugin_prompt_sections);
            update_plugin_prompt_section_cache(
                &mut cache,
                &clients,
                plugin_name,
                refreshed_prompt_sections,
            )
        };
        let active_profile = lock_unpoisoned(&self.active_profile).clone();
        self.ws.rebuild_agent_plugins(
            agent,
            &clients,
            prompt_sections,
            self.apply_inputs(active_profile.as_ref().map(|active| &active.profile)),
        );
    }

    async fn rewire_for_profile(
        &self,
        agent: &mut Agent,
        profile_name: Option<&str>,
        profile: Option<&AgentProfile>,
    ) -> std::result::Result<bool, String> {
        let resolved = profile_name.zip(profile).map(|(name, p)| ActiveProfile {
            name: name.to_owned(),
            profile: p.clone(),
        });
        if let Some(cli_max_turns) = self.cli_max_turns {
            agent.set_max_turns(Some(cli_max_turns));
        }

        let clients = lock_unpoisoned(&self.active_plugins).clone();
        if clients.is_empty() {
            agent.set_preloaded_context_tags(Vec::new());
        } else {
            let pinned_context = profile.map_or(&[][..], |p| p.skills.as_slice());
            let (sections_by_plugin, preloaded_context_tags) =
                collect_plugin_prompt_sections_by_plugin(
                    &clients,
                    &self.ws.workdir,
                    self.ws.trust,
                    pinned_context,
                )
                .await;
            *lock_unpoisoned(&self.plugin_prompt_sections) = sections_by_plugin;
            agent.set_preloaded_context_tags(preloaded_context_tags);
        }

        lock_unpoisoned(&self.active_profile).clone_from(&resolved);
        let prompt_sections = self.collect_cached_prompt_sections(&clients);
        self.ws
            .rebuild_agent_plugins(agent, &clients, prompt_sections, self.apply_inputs(profile));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, RwLock};

    use indoc::{formatdoc, indoc};
    use ox_core::agent::{Agent, AgentConfig, CancellationToken};
    use ox_core::client::{AuthPluginRegistry, Wire};
    use ox_core::config::{AgentProfile, Config};
    use ox_core::mailbox::ROOT_PEER_ID;
    use ox_core::plugin::{
        EnqueueDelivery, HostEnqueuePromptParams, HostListCommandsParams, HostListCommandsResult,
        HostSelectParams, HostSelectResult,
    };
    use ox_core::test_support::{ScriptedWire, TEST_MODEL};
    use ox_core::tools::{ToolContext, ToolRegistry};
    use ox_core::trust::TrustDecision;
    use ox_tui::{PendingPluginUiRequest, PluginReloader as _};
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use super::{
        DaemonTuiDiscovery, build_daemon_tui_app, build_daemon_tui_app_with, init_root_mailbox,
        standalone_enqueue_prompt_handler, standalone_host_list_commands_handler,
        standalone_host_select_handler,
    };
    use crate::test_support::write_executable;
    use crate::workspace::ProcessPluginDiscoveryEnv;

    #[test]
    fn build_daemon_tui_app_loads_config_and_sets_daemon_and_read_only_flags() {
        let dir = TempDir::new().expect("tempdir");
        let cfg_path = dir.path().join("ox.toml");
        std::fs::write(
            &cfg_path,
            formatdoc! {r#"
                default_model = "{TEST_MODEL}"
                theme = "catppuccin-mocha"

                [sandbox]
                enabled = true
            "#},
        )
        .expect("write config");

        let mut app = build_daemon_tui_app(Some(&cfg_path), dir.path(), None, false, true, false)
            .expect("build_daemon_tui_app");
        assert!(app.is_daemon_mode());
        assert!(app.active_session().is_read_only());
        assert!(app.sandbox_enabled());
        assert_eq!(app.model(), TEST_MODEL);
        assert_eq!(app.active_model_key(), Some(TEST_MODEL));
        assert!(app.auth_login_executor().is_some());
        assert!(app.take_doctor_runner().is_some());
        assert_eq!(app.cwd(), Some(dir.path().to_string_lossy().as_ref()));
    }

    #[test]
    fn build_daemon_tui_app_populates_plugin_counts_with_trust_gating() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let config_dir = dir.path().join("config");
        let exe_dir = dir.path().join("bin");
        let xdg_home = dir.path().join("xdg");
        std::fs::create_dir_all(workdir.join(".ox")).expect("create .ox dir");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::create_dir_all(&exe_dir).expect("create bin dir");
        std::fs::create_dir_all(&xdg_home).expect("create xdg dir");

        write_executable(&exe_dir, "ox-plugin-memory");
        write_executable(&exe_dir, "ox-plugin-tools");
        write_executable(&exe_dir, "ox-plugin-auth-openai");
        write_executable(&exe_dir, "ox-plugin-mcp");

        std::fs::write(
            workdir.join(".ox").join("mcp.toml"),
            indoc! {r#"
                [servers.local]
                command = ["mcp-local"]
            "#},
        )
        .expect("write project mcp.toml");

        let cfg_path = config_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            formatdoc! {r#"
                default_model = "{TEST_MODEL}"

                [providers.oauth_provider]
                wire = "openai"
                auth_plugin = "auth-openai"
            "#},
        )
        .expect("write config");

        let plugin_env = ProcessPluginDiscoveryEnv {
            exe_dir: Some(exe_dir),
            path_env: None,
            xdg_config_home: Some(xdg_home),
        };

        let trusted = build_daemon_tui_app_with(
            Some(&cfg_path),
            &workdir,
            None,
            false,
            false,
            &DaemonTuiDiscovery {
                default_config_path: None,
                trust: TrustDecision::Allowed,
                plugin_env: &plugin_env,
                bundled_package_dirs: Some(&[]),
            },
        )
        .expect("build trusted daemon app");
        assert_eq!(trusted.workspace_trusted(), Some(true));
        assert_eq!(trusted.plugin_count(), 4);

        let untrusted = build_daemon_tui_app_with(
            Some(&cfg_path),
            &workdir,
            None,
            false,
            false,
            &DaemonTuiDiscovery {
                default_config_path: None,
                trust: TrustDecision::Untrusted,
                plugin_env: &plugin_env,
                bundled_package_dirs: Some(&[]),
            },
        )
        .expect("build untrusted daemon app");
        assert_eq!(untrusted.workspace_trusted(), Some(false));
        assert_eq!(untrusted.plugin_count(), 3);
    }

    #[test]
    fn build_daemon_tui_app_loads_bundled_packages_when_no_user_config_exists() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let bundled_pkg = dir.path().join("bundled-pkg");
        let exe_dir = dir.path().join("bin");
        let xdg_home = dir.path().join("xdg");
        std::fs::create_dir_all(&workdir).expect("create repo dir");
        std::fs::create_dir_all(&bundled_pkg).expect("create bundled pkg dir");
        std::fs::create_dir_all(&exe_dir).expect("create bin dir");
        std::fs::create_dir_all(&xdg_home).expect("create xdg dir");

        write_executable(&exe_dir, "ox-plugin-tools");
        std::fs::write(bundled_pkg.join("package.toml"), r#"name = "bundled-pkg""#)
            .expect("write package.toml");

        let plugin_env = ProcessPluginDiscoveryEnv {
            exe_dir: Some(exe_dir),
            path_env: None,
            xdg_config_home: Some(xdg_home),
        };
        let app = build_daemon_tui_app_with(
            None,
            &workdir,
            None,
            false,
            false,
            &DaemonTuiDiscovery {
                default_config_path: None,
                trust: TrustDecision::Untrusted,
                plugin_env: &plugin_env,
                bundled_package_dirs: Some(std::slice::from_ref(&bundled_pkg)),
            },
        )
        .expect("build bundled-only daemon app");
        assert_eq!(app.plugin_count(), 1);
    }

    #[tokio::test]
    async fn standalone_enqueue_prompt_delivers_to_root_and_rejects_foreign_session() {
        let session_id = Arc::new(RwLock::new(Some("session-root".to_owned())));
        let (mailbox, notify) = init_root_mailbox();
        let root_busy = Arc::new(AtomicBool::new(false));
        let handler = standalone_enqueue_prompt_handler(
            Arc::clone(&session_id),
            Arc::clone(&mailbox),
            Arc::clone(&root_busy),
        );

        let notified = notify.notified();
        let started = handler(HostEnqueuePromptParams {
            prompt: "run daily check".to_owned(),
            session_id: Some("session-root".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: true,
            steer_if_busy: true,
        })
        .await
        .expect("idle wake call");
        assert_eq!(started, EnqueueDelivery::StartedTurn);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("mailbox notify woken");
        let delivered = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].from, "schedule");
        assert_eq!(delivered[0].body, "run daily check");

        root_busy.store(true, Ordering::Release);
        let steered = handler(HostEnqueuePromptParams {
            prompt: "follow-up check".to_owned(),
            session_id: Some("session-root".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: false,
            steer_if_busy: true,
        })
        .await
        .expect("busy steer call");
        assert_eq!(steered, EnqueueDelivery::QueuedSteering);
        let steering_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(steering_inbox.len(), 1);
        assert_eq!(steering_inbox[0].body, "follow-up check");

        root_busy.store(false, Ordering::Release);
        let no_wake = handler(HostEnqueuePromptParams {
            prompt: "idle no wake".to_owned(),
            session_id: Some("session-root".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: false,
            steer_if_busy: true,
        })
        .await
        .expect("no-wake call");
        assert_eq!(no_wake, EnqueueDelivery::SessionNotFound);
        assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);

        let foreign = handler(HostEnqueuePromptParams {
            prompt: "wrong session".to_owned(),
            session_id: Some("session-other".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: true,
            steer_if_busy: true,
        })
        .await
        .expect("foreign call");
        assert_eq!(foreign, EnqueueDelivery::SessionNotFound);
        assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);
    }

    #[tokio::test]
    async fn standalone_enqueue_prompt_honors_steer_if_busy_false_when_busy() {
        let session_id = Arc::new(RwLock::new(Some("session-root".to_owned())));
        let (mailbox, _notify) = init_root_mailbox();
        let (steering_tx, mut steering_rx) = ox_core::agent::steering_channel();
        mailbox.rebind_and_replay(ROOT_PEER_ID, steering_tx);
        let root_busy = Arc::new(AtomicBool::new(true));
        let handler = standalone_enqueue_prompt_handler(
            Arc::clone(&session_id),
            Arc::clone(&mailbox),
            Arc::clone(&root_busy),
        );

        let rejected = handler(HostEnqueuePromptParams {
            prompt: "drop when busy".to_owned(),
            session_id: Some("session-root".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: false,
            steer_if_busy: false,
        })
        .await
        .expect("busy no-steer no-wake call");
        assert_eq!(rejected, EnqueueDelivery::SessionNotFound);
        assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);
        assert!(steering_rx.try_recv().is_none());

        let queued_next_turn = handler(HostEnqueuePromptParams {
            prompt: "run on next turn".to_owned(),
            session_id: Some("session-root".to_owned()),
            source: Some("schedule".to_owned()),
            wake_if_idle: true,
            steer_if_busy: false,
        })
        .await
        .expect("busy no-steer wake call");
        assert_eq!(queued_next_turn, EnqueueDelivery::StartedTurn);
        assert!(
            steering_rx.try_recv().is_none(),
            "steer_if_busy=false must not inject into active turn steering channel"
        );
        let inbox = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].body, "run on next turn");
    }

    #[tokio::test]
    async fn workspace_plugin_reloader_rewires_profile_retains_across_reload_and_restores_none() {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("AGENTS.md"), "Workspace base rules.").unwrap();
        let (reloader, mut agent, writing) = reloader_profile_fixture(dir.path());

        let rewired = reloader
            .rewire_for_profile(&mut agent, Some("writing"), Some(&writing))
            .await
            .expect("rewire to writing");
        assert!(rewired);
        assert_eq!(agent.config().max_turns, Some(12));
        let writing_sys = agent.config().system.as_deref().unwrap_or_default();
        assert!(writing_sys.contains("Writing in"));
        assert!(!writing_sys.contains("Workspace base rules."));

        // Full `/plugin reload` (`prepare` + `apply`) preserves the runtime-switched profile.
        let prepared = reloader.prepare(false).await.expect("prepare reload");
        _ = reloader.apply(&mut agent, prepared);
        let after_reload_sys = agent.config().system.as_deref().unwrap_or_default();
        assert!(after_reload_sys.contains("Writing in"));
        assert!(!after_reload_sys.contains("Workspace base rules."));

        // Switching to `None` clears the profile (including the startup profile) and restores base
        // `AGENTS.md`, remaining cleared across a subsequent `/plugin reload`.
        let cleared = reloader
            .rewire_for_profile(&mut agent, None, None)
            .await
            .expect("rewire to none");
        assert!(cleared);
        let none_sys = agent.config().system.as_deref().unwrap_or_default();
        assert!(none_sys.contains("Workspace base rules."));
        assert!(!none_sys.contains("Writing in"));
        assert!(!none_sys.contains("Coding in"));

        let prepared_none = reloader
            .prepare(false)
            .await
            .expect("prepare reload after none");
        _ = reloader.apply(&mut agent, prepared_none);
        let after_none_reload_sys = agent.config().system.as_deref().unwrap_or_default();
        assert!(after_none_reload_sys.contains("Workspace base rules."));
        assert!(!after_none_reload_sys.contains("Writing in"));
        assert!(!after_none_reload_sys.contains("Coding in"));
    }

    fn reloader_profile_fixture(
        workdir: &std::path::Path,
    ) -> (super::WorkspacePluginReloader, Agent, AgentProfile) {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let coding = AgentProfile {
            system_prompt: Some("Coding in {{cwd}} with {{model}}.".to_owned()),
            skills: vec!["rust".to_owned()],
            max_turns: Some(8),
            ..AgentProfile::default()
        };
        let writing = AgentProfile {
            system_prompt: Some("Writing in {{cwd}} with {{model}}.".to_owned()),
            exclude_sections: vec!["instructions".to_owned()],
            skills: vec!["prose".to_owned()],
            read_only: true,
            ..AgentProfile::default()
        };
        let provider = Config::from_toml(indoc! {r#"
            [providers.primary]
            wire = "openai"
            api_key = "test-key"
        "#})
        .expect("parse provider")
        .providers
        .remove("primary")
        .expect("primary provider");

        let runtime = crate::runtime::ResolvedRuntime {
            model: crate::runtime::ModelRuntime {
                config_key: None,
                provider,
                wire_model: TEST_MODEL.to_owned(),
                display_name: None,
                pricing: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                catalog_model: None,
            },
            active_profile: Some(super::ActiveProfile {
                name: "coding".to_owned(),
                profile: coding.clone(),
            }),
            extensions: crate::runtime::WorkspaceExtensions::default(),
            tui: crate::runtime::RawTuiConfig::default(),
            acp: toml::Table::new(),
            subagent: crate::runtime::SubagentRuntimeConfig {
                profiles: BTreeMap::from([
                    ("coding".to_owned(), coding),
                    ("writing".to_owned(), writing.clone()),
                ]),
                ..crate::runtime::SubagentRuntimeConfig::default()
            },
            auth_registry: AuthPluginRegistry::new(),
        };
        let model_resolver = runtime.build_model_resolver(Arc::clone(&wire), None);
        let initial_active = runtime.active_profile.clone();
        let ws = crate::workspace::WorkspaceRuntime {
            workdir: workdir.to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime,
            wire: Arc::clone(&wire),
        };
        let host_callback = Arc::new(crate::workspace::WorkspaceHostCallback::new(
            workdir.to_path_buf(),
            Arc::clone(&wire),
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        let reloader = super::WorkspacePluginReloader {
            active_profile: Mutex::new(initial_active),
            ws,
            config_path: None,
            default_config_path: None,
            host_callback,
            explicit_system: None,
            cli_max_turns: Some(12),
            model_resolver,
            permission_handler: None,
            mailbox: None,
            session_store: None,
            team: None,
            lifecycle_tx: None,
            active_plugins: Arc::new(Mutex::new(Vec::new())),
            manifest_to_config: Mutex::default(),
            plugin_prompt_sections: Mutex::default(),
        };
        let agent = Agent::new(
            wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(workdir.to_path_buf()),
            AgentConfig::new(TEST_MODEL),
        );
        (reloader, agent, writing)
    }

    #[tokio::test]
    async fn standalone_host_select_and_list_commands_handlers_handle_cancel_closed_and_drop() {
        let sample_params = || HostSelectParams {
            title: "Pick".into(),
            placeholder: None,
            items: Vec::new(),
            allow_custom: false,
            session_id: None,
        };

        // Closed `ui_tx` returns `unsupported` for `host/select` and empty for
        // `host/list_commands`.
        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        drop(closed_rx);
        let closed_select = standalone_host_select_handler(closed_tx.clone());
        assert_eq!(
            closed_select(sample_params(), None)
                .await
                .expect("closed select"),
            HostSelectResult::unsupported()
        );
        let closed_list = standalone_host_list_commands_handler(closed_tx);
        assert_eq!(
            closed_list(HostListCommandsParams::default())
                .await
                .expect("closed list"),
            HostListCommandsResult::default()
        );

        // Pre-cancelled token returns `REQUEST_CANCELLED` without sending on `ui_tx`.
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let select_handler = standalone_host_select_handler(ui_tx.clone());
        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        let err = select_handler(sample_params(), Some(pre_cancel))
            .await
            .expect_err("pre-cancelled should error");
        assert_eq!(err.code, ox_core::plugin::REQUEST_CANCELLED);
        assert!(ui_rx.try_recv().is_err());

        // Mid-flight cancellation returns `REQUEST_CANCELLED` and closes the `reply_tx` channel.
        let mid_cancel = CancellationToken::new();
        let fut = select_handler(sample_params(), Some(mid_cancel.clone()));
        let task = tokio::spawn(fut);
        let PendingPluginUiRequest::Select { reply_tx, .. } =
            ui_rx.recv().await.expect("receive select request")
        else {
            panic!("expected Select request");
        };
        mid_cancel.cancel();
        let mid_err = task
            .await
            .expect("join select task")
            .expect_err("cancelled select should error");
        assert_eq!(mid_err.code, ox_core::plugin::REQUEST_CANCELLED);
        assert!(reply_tx.is_closed());

        // Dropping `reply_tx` resolves to `cancelled`.
        let task2 = tokio::spawn(select_handler(sample_params(), None));
        let PendingPluginUiRequest::Select { reply_tx, .. } =
            ui_rx.recv().await.expect("receive second select request")
        else {
            panic!("expected Select request");
        };
        drop(reply_tx);
        assert_eq!(
            task2
                .await
                .expect("join dropped select")
                .expect("dropped reply_tx"),
            HostSelectResult::cancelled()
        );
    }
}
