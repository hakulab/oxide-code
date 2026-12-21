//! Pure Elm / TEA-style state machine for the terminal UI.

mod diff_pane;
mod dispatch;
mod doctor_inspector;
mod events;
mod mouse;
mod plugin_inspector;
mod plugin_view;
mod resume;
mod rewind;
mod side_chat;
mod state;
mod tasks;
mod theme_picker;
mod types;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use ox_core::agent::{SteeringMessage, SteeringSender};
use ox_core::catalog::{ModelCatalog, ModelPricing};
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::context::accumulate_messages_into_snapshot;
use ox_core::hooks::PermissionDecision;
use ox_core::mailbox::{AgentMailbox, PeerSessionHandle};
use ox_core::message::{ContentBlock, Message};
use ox_core::permissions::{
    AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE, PermissionDecisionScope, SessionMode,
    SessionPermissionCache,
};
use ox_core::plugin::{
    PluginClient, PluginCommandContext, PluginHint, PluginLifecycleEvent, PluginTaskEvent,
    SessionContextSnapshot,
};
use ox_core::prompt::PromptTokenBreakdown;
use ox_core::session::{SessionStore, SessionSummary};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle};
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use ox_protocol::plugin::PluginServiceState;
use ratatui::text::Line;
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

pub use self::diff_pane::DiffPaneState;
use self::doctor_inspector::DoctorInspectorState;
pub(crate) use self::events::format_attachment_label;
use self::events::message_text;
pub use self::resume::ResumeRow;
pub(crate) use self::resume::with_session_store;
pub use self::side_chat::SideChatState;
use self::state::{
    ActivityState, ComposerState, SessionMeta, StatuslineState, TranscriptState, UsageState,
};
pub use self::state::{ScrollState, TopScrollState};
use self::tasks::BackgroundTaskStripState;
pub use self::tasks::{BackgroundTaskRecord, TaskKind, format_elapsed_compact};
use self::theme_picker::TuiOverrideLayers;
use self::types::{
    ActiveOverlay, CopiedCodeBlock, LastClick, OverlayKind, PendingChord, PendingQuit,
    QuitConfirmKey, ThemeRestore,
};
pub use self::types::{
    AppAction, AppStatus, CODE_BLOCK_COPIED_TTL, CodeBlockId, CodeBlockSurface,
    DEFAULT_CLEAR_KEEP_TURNS, FocusTarget, FullscreenMode, FullscreenNotice, ModePolicySummary,
    NormalFocus, PendingAttachment, PendingSubmit, PluginRestartStatus, PluginViewState,
    QUIT_CONFIRM_WINDOW, ResumePreviewTarget, ResumeState, RewindState, SidePane, TaskId,
    TaskPreviewState, TaskState, ToolCallStatus, TranscriptEntry,
};
pub(crate) use self::types::{PendingCompact, PluginLoadKind};
use crate::doctor::DoctorRunner;
use crate::hints::{ActiveHint, HintEngine, HintStore};
use crate::input::command::CommandRegistry;
use crate::input::inspector::{InspectorItem, InspectorStatus};
use crate::input::keymap::{CommandId, Keymap};
#[cfg(test)]
use crate::input::overlay::OverlayOutcome;
use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget};
use crate::input::trigger::ActiveTrigger;
use crate::notices::{Notice, NoticeAction, NoticeCenter, NoticeSeverity};
use crate::permissions::{PendingPermissionRequest, PermissionRequestReceiver};
use crate::render::hit_map::HitMap;
use crate::render::markdown::MarkdownCache;
use crate::render::statusline::{StatusLineConfig, StatusLineInput};
use crate::runner::PluginReloader;
use crate::style::config::TuiConfig;
use crate::style::theme::Theme;

const QUIT_PENDING_NOTICE_KEY: &str = "quit.pending";
pub(crate) const PLUGINS_LOADING_NOTICE_KEY: &str = "plugins.loading";
const PLUGIN_UNAVAILABLE_NOTICE_KEY: &str = "plugin.unavailable";
const PLUGIN_RESTARTING_NOTICE_PREFIX: &str = "plugin.restarting.";
const PLUGIN_SERVICE_NOTICE_PREFIX: &str = "plugin.service.";
pub(crate) const MODEL_SWITCH_NOTICE_KEY: &str = "session.model";
pub(crate) const EFFORT_SWITCH_NOTICE_KEY: &str = "session.effort";
pub(crate) const MODEL_NOTICE_TTL: Duration = Duration::from_secs(4);
const SESSION_SWITCH_NOTICE_TTL: Duration = Duration::from_secs(8);
const SESSION_MODE_NOTICE_KEY: &str = "session.mode";
pub(crate) const SESSION_ARCHIVE_NOTICE_KEY: &str = "session.archive";
pub(crate) const YOLO_MODE_NOTICE_KEY: &str = "session.mode.yolo";
pub(crate) const BUSY_COMMAND_NOTICE_KEY: &str = "command.busy";
const COMPACT_QUEUED_NOTICE_KEY: &str = "compact.queued";
const PERMISSION_PENDING_NOTICE_KEY: &str = "permission.pending";

static BUILTIN_CATALOG: LazyLock<ModelCatalog> = LazyLock::new(ModelCatalog::builtin);

pub(crate) fn builtin_catalog() -> &'static ModelCatalog {
    &BUILTIN_CATALOG
}

struct DebugModelResolver(Arc<ConfigModelResolver>);

impl fmt::Debug for DebugModelResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConfigModelResolver")
    }
}

struct DebugPluginReloader(Arc<dyn PluginReloader>);

impl fmt::Debug for DebugPluginReloader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PluginReloader")
    }
}

struct DebugDoctorRunner(Arc<dyn DoctorRunner>);

impl fmt::Debug for DebugDoctorRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DoctorRunner")
    }
}

struct DebugTeamHandle(Arc<TeamHandle>);

impl fmt::Debug for DebugTeamHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TeamHandle")
    }
}

#[derive(Debug)]
pub struct App {
    session: SessionMeta,
    transcript: TranscriptState,
    composer: ComposerState,
    statusline: StatuslineState,
    usage: UsageState,
    activity: ActivityState,
    theme: Theme,
    active_theme_name: String,
    themes_dir: Option<PathBuf>,
    themes_dir_is_config_local: bool,
    tui_config: TuiConfig,
    tui_layers: Option<TuiOverrideLayers>,
    keymap: Keymap,
    pending_chord: Option<PendingChord>,
    pending_quit: Option<PendingQuit>,
    commands: CommandRegistry,
    overlay: Option<ActiveOverlay>,
    fullscreen: Option<FullscreenMode>,
    fullscreen_notice: Option<FullscreenNotice>,
    copied_code_block: Option<CopiedCodeBlock>,
    side_chat: Option<SideChatState>,
    diff_pane: DiffPaneState,
    normal_focus: NormalFocus,
    plugin_view_generation: u64,
    #[cfg(test)]
    last_overlay_outcome: Option<OverlayOutcome>,
    tasks: BackgroundTaskStripState,
    notices: NoticeCenter,
    hint_engine: HintEngine,
    plugin_hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    plugin_task_event_rx: Option<mpsc::UnboundedReceiver<PluginTaskEvent>>,
    team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    restarting_plugins: Vec<PluginRestartStatus>,
    reloading_plugins: BTreeSet<String>,
    restarting_services: BTreeSet<(String, String)>,
    unavailable_plugins: BTreeSet<String>,
    unavailable_plugin_reasons: HashMap<String, String>,
    model_resolver: Option<DebugModelResolver>,
    plugin_reloader: Option<DebugPluginReloader>,
    doctor_runner: Option<DebugDoctorRunner>,
    doctor: DoctorInspectorState,
    startup_plugin_load: bool,
    plugin_load_kind: Option<PluginLoadKind>,
    pending_submit: Option<PendingSubmit>,
    pending_compact: Option<PendingCompact>,
    permission_rx: Option<PermissionRequestReceiver>,
    permission_cache: Arc<SessionPermissionCache>,
    mailbox: Option<Arc<AgentMailbox>>,
    mailbox_notify: Option<Arc<Notify>>,
    team: Option<DebugTeamHandle>,
    peer_handle: Option<Box<PeerSessionHandle>>,
    active_permission: Option<(u64, PendingPermissionRequest)>,
    queued_permissions: VecDeque<PendingPermissionRequest>,
    next_permission_id: u64,
    hit_map: RefCell<HitMap>,
    last_click: Option<LastClick>,
    should_quit: bool,
}

impl App {
    pub fn new(model: impl Into<String>) -> Self {
        let tui_config = TuiConfig::default();
        let hint_engine = HintEngine::new(tui_config.hints);
        Self {
            session: SessionMeta::new(model.into()),
            transcript: TranscriptState::default(),
            composer: ComposerState::default(),
            statusline: StatuslineState::default(),
            usage: UsageState::default(),
            activity: ActivityState::default(),
            theme: Theme::default(),
            active_theme_name: Theme::builtin_names()[0].to_owned(),
            themes_dir: None,
            themes_dir_is_config_local: true,
            tui_config,
            tui_layers: None,
            keymap: Keymap::default(),
            pending_chord: None,
            pending_quit: None,
            commands: CommandRegistry::with_builtins(),
            overlay: None,
            fullscreen: None,
            fullscreen_notice: None,
            copied_code_block: None,
            side_chat: None,
            diff_pane: DiffPaneState::default(),
            normal_focus: NormalFocus::Composer,
            plugin_view_generation: 0,
            #[cfg(test)]
            last_overlay_outcome: None,
            tasks: BackgroundTaskStripState::default(),
            notices: NoticeCenter::new(),
            hint_engine,
            plugin_hint_rx: None,
            plugin_lifecycle_rx: None,
            plugin_task_event_rx: None,
            team_event_rx: None,
            restarting_plugins: Vec::new(),
            reloading_plugins: BTreeSet::new(),
            restarting_services: BTreeSet::new(),
            unavailable_plugins: BTreeSet::new(),
            unavailable_plugin_reasons: HashMap::new(),
            model_resolver: None,
            plugin_reloader: None,
            doctor_runner: None,
            doctor: DoctorInspectorState::default(),
            startup_plugin_load: false,
            plugin_load_kind: None,
            pending_submit: None,
            pending_compact: None,
            permission_rx: None,
            permission_cache: Arc::new(SessionPermissionCache::new()),
            mailbox: None,
            mailbox_notify: None,
            team: None,
            peer_handle: None,
            active_permission: None,
            queued_permissions: VecDeque::new(),
            next_permission_id: 1,
            hit_map: RefCell::new(HitMap::default()),
            last_click: None,
            should_quit: false,
        }
    }

    #[must_use]
    pub fn with_model_display_name(mut self, name: impl Into<String>) -> Self {
        self.session.model_display_name = Some(name.into());
        self
    }

    #[must_use]
    pub fn with_active_model_key(mut self, key: impl Into<String>) -> Self {
        self.session.active_model_key = Some(key.into());
        self
    }

    #[must_use]
    pub fn with_model_resolver(mut self, resolver: Arc<ConfigModelResolver>) -> Self {
        self.model_resolver = Some(DebugModelResolver(resolver));
        self
    }

    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.session.provider = Some(provider.into());
        self
    }

    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session.session_id = Some(session_id.into());
        self
    }

    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.session.cwd = Some(cwd.into());
        self
    }

    #[must_use]
    pub const fn with_workspace_trust(mut self, trusted: bool) -> Self {
        self.session.workspace_trusted = Some(trusted);
        self
    }

    #[must_use]
    pub const fn workspace_trusted(&self) -> Option<bool> {
        self.session.workspace_trusted
    }

    #[must_use]
    pub const fn with_session_mode(mut self, mode: SessionMode) -> Self {
        self.session.session_mode = mode;
        self
    }

    #[must_use]
    pub const fn with_permission_classifier(mut self, available: bool) -> Self {
        self.session.has_permission_classifier = available;
        self
    }

    #[must_use]
    pub const fn has_permission_classifier(&self) -> bool {
        self.session.has_permission_classifier
    }

    pub const fn set_permission_classifier(&mut self, available: bool) {
        self.session.has_permission_classifier = available;
    }

    #[must_use]
    pub const fn user_selected_session_mode(&self) -> bool {
        self.session.user_selected_session_mode
    }

    pub(super) const fn mark_user_selected_session_mode(&mut self) {
        self.session.user_selected_session_mode = true;
    }

    #[must_use]
    pub const fn session_mode(&self) -> SessionMode {
        self.session.session_mode
    }

    /// Returns the mode to display in header/composer badges, suppressing the transient default
    /// `Manual` state during initial startup plugin loading unless the user explicitly selected it.
    #[must_use]
    pub(crate) const fn visible_session_mode(&self) -> Option<SessionMode> {
        let mode = self.session.session_mode;
        if matches!(mode, SessionMode::Manual)
            && matches!(self.plugin_load_kind, Some(PluginLoadKind::Startup))
            && !self.session.user_selected_session_mode
        {
            None
        } else {
            Some(mode)
        }
    }

    /// Updates the active [`SessionMode`] without emitting a session-only switch notice.
    pub fn set_session_mode_silent(&mut self, mode: SessionMode) {
        self.session.session_mode = mode;
        if mode != SessionMode::Yolo {
            self.remove_notice(YOLO_MODE_NOTICE_KEY);
        }
        self.sync_live_overlay();
    }

    /// Queues a `NoticeBar` warning explaining that `Auto` mode requires an active permission
    /// classifier.
    pub(super) fn notify_auto_mode_requires_classifier(&mut self) {
        let notice = Notice::new(
            SESSION_MODE_NOTICE_KEY,
            NoticeSeverity::Warn,
            AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE,
        )
        .queued_for(SESSION_SWITCH_NOTICE_TTL);
        self.upsert_notice(notice);
    }

    /// Updates the active [`SessionMode`] and queues a session-only mode-switch notice.
    pub fn set_session_mode(&mut self, mode: SessionMode) {
        self.session.session_mode = mode;
        if mode == SessionMode::Yolo {
            self.remove_notice(SESSION_MODE_NOTICE_KEY);
            self.notify_session_only_switch(
                YOLO_MODE_NOTICE_KEY,
                NoticeSeverity::Error,
                "YOLO mode active, all permission checks bypassed",
                None,
                Some("Shift+Tab or /mode"),
            );
        } else {
            self.remove_notice(YOLO_MODE_NOTICE_KEY);
            self.notify_session_only_switch(
                SESSION_MODE_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("Session mode: {}", mode.display_name()),
                None,
                None,
            );
        }
        self.sync_live_overlay();
    }

    /// Queues a `NoticeBar` toast reminding the user that a runtime switch applies to the current
    /// session only, optionally showing the `config.toml` key/value to persist it.
    pub(crate) fn notify_session_only_switch(
        &mut self,
        key: &'static str,
        severity: NoticeSeverity,
        summary: impl fmt::Display,
        persist_setting: Option<(&str, &str)>,
        action_hint: Option<&'static str>,
    ) {
        let message = match persist_setting {
            Some((config_key, value)) => {
                format!("{summary} (session only, set {config_key} = \"{value}\" in config.toml)")
            }
            None => format!("{summary} (session only)"),
        };
        let mut notice = Notice::new(key, severity, message).queued_for(SESSION_SWITCH_NOTICE_TTL);
        if let Some(hint) = action_hint {
            notice = notice.with_action_hint(hint);
        }
        self.upsert_notice(notice);
    }

    #[must_use]
    pub fn with_mode_policy(mut self, policy: ModePolicySummary) -> Self {
        self.session.mode_policy = policy;
        self
    }

    pub fn set_mode_policy(&mut self, policy: ModePolicySummary) {
        self.session.mode_policy = policy;
    }

    #[must_use]
    pub const fn mode_policy(&self) -> &ModePolicySummary {
        &self.session.mode_policy
    }

    #[must_use]
    pub fn with_session_store(mut self, store: Arc<Mutex<SessionStore>>) -> Self {
        self.session.session_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_hint_store(mut self, store: HintStore) -> Self {
        self.hint_engine.load_from_store(&store);
        self.session.hint_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<Arc<PluginClient>>) -> Self {
        self.replace_plugins(plugins);
        self
    }

    #[must_use]
    pub fn with_plugin_reloader(mut self, reloader: Arc<dyn PluginReloader>) -> Self {
        self.plugin_reloader = Some(DebugPluginReloader(reloader));
        self
    }

    #[must_use]
    pub fn with_doctor_runner(mut self, runner: Arc<dyn DoctorRunner>) -> Self {
        self.doctor_runner = Some(DebugDoctorRunner(runner));
        self
    }

    #[must_use]
    pub const fn with_startup_plugin_load(mut self, enabled: bool) -> Self {
        self.startup_plugin_load = enabled;
        self
    }

    #[must_use]
    pub const fn needs_startup_plugin_load(&self) -> bool {
        self.startup_plugin_load
    }

    pub(crate) const fn take_startup_plugin_load(&mut self) -> bool {
        let pending = self.startup_plugin_load;
        self.startup_plugin_load = false;
        pending
    }

    pub fn take_plugin_reloader(&mut self) -> Option<Arc<dyn PluginReloader>> {
        self.plugin_reloader.take().map(|slot| slot.0)
    }

    pub fn take_doctor_runner(&mut self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.take().map(|slot| slot.0)
    }

    #[must_use]
    pub const fn is_loading_plugins(&self) -> bool {
        self.plugin_load_kind.is_some()
    }

    pub(crate) const fn plugin_load_kind(&self) -> Option<PluginLoadKind> {
        self.plugin_load_kind
    }

    #[must_use]
    pub const fn pending_submit(&self) -> Option<&PendingSubmit> {
        self.pending_submit.as_ref()
    }

    pub(crate) fn begin_plugin_load(&mut self, kind: PluginLoadKind) {
        self.plugin_load_kind = Some(kind);
        self.sync_plugin_loading_notice();
        self.sync_plugin_inspector();
    }

    pub(crate) fn finish_plugin_load(&mut self) -> Option<PendingSubmit> {
        self.plugin_load_kind = None;
        self.sync_plugin_loading_notice();
        self.sync_plugin_inspector();
        (!self.is_busy())
            .then(|| self.pending_submit.take())
            .flatten()
    }

    pub(crate) fn queue_pending_submit(&mut self, text: String, attachments: Vec<ContentBlock>) {
        if let Some(existing) = self.pending_submit.as_mut() {
            if !text.is_empty() {
                if !existing.text.is_empty() {
                    existing.text.push_str("\n\n");
                }
                existing.text.push_str(&text);
            }
            existing.attachments.extend(attachments);
        } else {
            self.pending_submit = Some(PendingSubmit { text, attachments });
        }
        self.sync_plugin_loading_notice();
    }

    pub(crate) fn cancel_pending_submit(&mut self) -> bool {
        let Some(queued) = self.pending_submit.take() else {
            return false;
        };
        if self.composer.is_empty() {
            if !queued.text.is_empty() {
                self.composer.set_input(queued.text);
            }
            for block in queued.attachments {
                self.composer
                    .push_attachment(block, || "[attachment]".to_owned());
            }
        }
        self.sync_plugin_loading_notice();
        true
    }

    fn sync_plugin_loading_notice(&mut self) {
        let Some(kind) = self.plugin_load_kind else {
            self.remove_notice(PLUGINS_LOADING_NOTICE_KEY);
            return;
        };
        let verb = match kind {
            PluginLoadKind::Startup => "Loading plugins",
            PluginLoadKind::Reload => "Reloading plugins",
        };
        let notice = if self.pending_submit.is_some() {
            Notice::new(
                PLUGINS_LOADING_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("{verb} (message queued)..."),
            )
            .with_spinner(true)
            .with_action(NoticeAction::OpenPluginStatus)
            .with_action_hint("Esc to cancel")
        } else {
            Notice::new(
                PLUGINS_LOADING_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("{verb}..."),
            )
            .with_spinner(true)
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
        };
        self.upsert_notice(notice);
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn pending_compact(&self) -> Option<&PendingCompact> {
        self.pending_compact.as_ref()
    }

    pub(crate) fn push_notice(
        &mut self,
        key: &'static str,
        severity: NoticeSeverity,
        message: impl Into<String>,
    ) {
        self.upsert_notice(Notice::new(key, severity, message).queued());
    }

    pub(crate) fn queue_pending_compact(&mut self, focus: Option<String>) {
        let already_queued = self.pending_compact.is_some();
        self.pending_compact = Some(PendingCompact { focus });
        let message = if already_queued {
            "Updated queued /compact for after the current turn."
        } else {
            "Queued /compact for after the current turn."
        };
        self.upsert_notice(
            Notice::new(COMPACT_QUEUED_NOTICE_KEY, NoticeSeverity::Info, message)
                .with_action_hint("Esc to cancel"),
        );
    }

    pub(crate) fn take_pending_compact(&mut self) -> Option<PendingCompact> {
        let pending = self.pending_compact.take()?;
        self.remove_notice(COMPACT_QUEUED_NOTICE_KEY);
        Some(pending)
    }

    pub(crate) fn cancel_pending_compact(&mut self) -> bool {
        self.take_pending_compact().is_some()
    }

    pub(crate) fn clear_pending_compact(&mut self) {
        _ = self.take_pending_compact();
    }

    pub(crate) const fn reset_usage_context(&mut self) {
        self.usage.reset_context();
    }

    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.session.plugins
    }

    pub fn replace_plugins(&mut self, plugins: Vec<Arc<PluginClient>>) {
        self.restarting_plugins.clear();
        self.reloading_plugins.clear();
        self.restarting_services.clear();
        self.remove_notice_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
        self.unavailable_plugin_reasons.clear();
        self.unavailable_plugins = plugins
            .iter()
            .filter(|client| client.is_unavailable())
            .map(|client| client.manifest().name.clone())
            .collect();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.session.plugins = plugins;
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    fn reregister_plugin_commands_and_hints(&mut self, plugins: &[Arc<PluginClient>]) {
        let healthy: Vec<Arc<PluginClient>> = plugins
            .iter()
            .filter(|client| {
                !client.is_unavailable()
                    && !self.unavailable_plugins.contains(&client.manifest().name)
            })
            .cloned()
            .collect();
        self.commands.clear_plugin_commands();
        _ = self.commands.register_plugin_commands(&healthy);
        for client in &healthy {
            let manifest = client.manifest();
            for hint in &manifest.hints {
                if let Err(reason) = self.hint_engine.register_plugin_hint(&manifest.name, hint) {
                    tracing::warn!(
                        plugin = %manifest.name,
                        hint_id = %hint.id,
                        reason,
                        "ignoring invalid plugin manifest hint"
                    );
                }
            }
        }
    }

    #[must_use]
    pub fn with_plugin_hint_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<(String, PluginHint)>,
    ) -> Self {
        self.plugin_hint_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_lifecycle_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    ) -> Self {
        self.plugin_lifecycle_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_task_event_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginTaskEvent>,
    ) -> Self {
        self.plugin_task_event_rx = Some(rx);
        self
    }

    pub(crate) fn take_plugin_task_event_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginTaskEvent>> {
        self.plugin_task_event_rx.take()
    }

    #[must_use]
    pub fn with_permission_receiver(mut self, rx: PermissionRequestReceiver) -> Self {
        self.permission_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_permission_cache(mut self, cache: Arc<SessionPermissionCache>) -> Self {
        self.permission_cache = cache;
        self
    }

    pub fn clear_permission_cache(&self) {
        self.permission_cache.clear();
    }

    #[must_use]
    pub fn with_mailbox(mut self, mailbox: Arc<AgentMailbox>, notify: Arc<Notify>) -> Self {
        self.mailbox = Some(mailbox);
        self.mailbox_notify = Some(notify);
        self
    }

    #[must_use]
    pub fn mailbox(&self) -> Option<&Arc<AgentMailbox>> {
        self.mailbox.as_ref()
    }

    pub(crate) fn take_mailbox_notify(&mut self) -> Option<Arc<Notify>> {
        self.mailbox_notify.take()
    }

    #[must_use]
    pub fn with_team(mut self, team: Arc<TeamHandle>) -> Self {
        self.team = Some(DebugTeamHandle(team));
        self
    }

    #[must_use]
    pub fn with_team_event_receiver(mut self, rx: mpsc::UnboundedReceiver<TeamEvent>) -> Self {
        self.team_event_rx = Some(rx);
        self
    }

    pub(crate) fn take_team_event_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<TeamEvent>> {
        self.team_event_rx.take()
    }

    #[must_use]
    pub fn team(&self) -> Option<&Arc<TeamHandle>> {
        self.team.as_ref().map(|handle| &handle.0)
    }

    pub(crate) fn take_team(&mut self) -> Option<Arc<TeamHandle>> {
        self.team.take().map(|handle| handle.0)
    }

    #[must_use]
    pub fn with_peer_handle(mut self, handle: PeerSessionHandle) -> Self {
        self.peer_handle = Some(Box::new(handle));
        self
    }

    pub(crate) fn peer_handle_mut(&mut self) -> Option<&mut PeerSessionHandle> {
        self.peer_handle.as_deref_mut()
    }

    pub(crate) fn take_peer_handle(&mut self) -> Option<PeerSessionHandle> {
        self.peer_handle.take().map(|handle| *handle)
    }

    #[must_use]
    pub fn with_skills(mut self, skills: &Arc<SkillRegistry>) -> Self {
        self.commands.register_skills(skills);
        self.session.skills = Some(Arc::clone(skills));
        self
    }

    #[must_use]
    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.replace_transcript_from_messages(messages);
        self
    }

    #[must_use]
    pub fn with_messages_and_compaction(
        mut self,
        messages: Vec<Message>,
        has_compaction_summary: bool,
    ) -> Self {
        self.replace_transcript_from_messages_with_compaction(messages, has_compaction_summary);
        self
    }

    #[must_use]
    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    #[must_use]
    pub fn with_theme_name(mut self, name: impl Into<String>) -> Self {
        self.active_theme_name = name.into();
        self
    }

    #[must_use]
    pub fn with_themes_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.themes_dir = dir;
        self
    }

    #[must_use]
    pub const fn with_themes_dir_config_local(mut self, is_config_local: bool) -> Self {
        self.themes_dir_is_config_local = is_config_local;
        self
    }

    #[must_use]
    pub fn with_tui_config(mut self, tui_config: TuiConfig) -> Self {
        self.hint_engine.set_config(tui_config.hints);
        self.tui_config = tui_config;
        self
    }

    #[must_use]
    pub fn with_tui_layers(mut self, preset: Option<toml::Table>, user_tui: toml::Table) -> Self {
        self.tui_layers = Some(TuiOverrideLayers { preset, user_tui });
        self
    }

    #[must_use]
    pub fn with_keymap(mut self, keymap: Keymap) -> Self {
        self.keymap = keymap;
        self
    }

    #[must_use]
    pub const fn with_context_window(mut self, window: u64) -> Self {
        self.usage.context_window = Some(window);
        self
    }

    #[must_use]
    pub const fn with_model_pricing(mut self, pricing: ModelPricing) -> Self {
        self.usage.model_pricing = Some(pricing);
        self
    }

    #[must_use]
    pub const fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.session.reasoning_effort = Some(effort);
        self
    }

    #[must_use]
    pub const fn with_auto_compact_threshold_pct(mut self, pct: u8) -> Self {
        self.usage.auto_compact_threshold_pct = Some(pct);
        self
    }

    pub fn set_auto_compact_threshold_pct(&mut self, pct: Option<u8>) {
        self.usage.auto_compact_threshold_pct = pct;
        self.sync_live_overlay();
    }

    pub fn set_compaction_threshold_tokens(&mut self, tokens: Option<u64>) {
        self.usage.compaction_threshold_tokens = tokens;
        self.sync_live_overlay();
    }

    pub fn set_context_metadata(
        &mut self,
        system_tokens: u64,
        tool_schema_tokens: u64,
        tool_count: u64,
    ) {
        self.usage.system_tokens = system_tokens;
        self.usage.instructions_tokens = system_tokens;
        self.usage.skills_tokens = 0;
        self.usage.mcp_index_tokens = 0;
        self.usage.tool_schema_tokens = tool_schema_tokens;
        self.usage.tool_count = tool_count;
        self.sync_live_overlay();
    }

    pub fn set_prompt_breakdown(&mut self, breakdown: PromptTokenBreakdown) {
        self.usage.system_tokens = breakdown.total_tokens;
        self.usage.instructions_tokens = breakdown.instructions_tokens;
        self.usage.skills_tokens = breakdown.skills_tokens;
        self.usage.mcp_index_tokens = breakdown.mcp_index_tokens;
        self.sync_live_overlay();
    }

    #[must_use]
    pub fn with_statusline(mut self, statusline: StatusLineConfig) -> Self {
        self.statusline.config = statusline;
        self
    }

    #[must_use]
    pub const fn with_attachment_max_bytes(mut self, max_bytes: usize) -> Self {
        self.composer.attachment_max_bytes = max_bytes;
        self
    }

    #[must_use]
    pub const fn with_clear_keep_turns(mut self, turns: usize) -> Self {
        self.transcript.clear_keep_turns = turns;
        self
    }

    #[must_use]
    pub const fn with_mouse_capture(mut self, enabled: bool) -> Self {
        self.tui_config.input.mouse.capture = enabled;
        self
    }
}

impl App {
    pub fn model(&self) -> &str {
        &self.session.model
    }

    /// Returns the display name if set, falling back to [`Self::model`].
    pub fn model_display_name(&self) -> &str {
        self.session
            .model_display_name
            .as_deref()
            .unwrap_or(&self.session.model)
    }

    pub fn provider(&self) -> Option<&str> {
        self.session.provider.as_deref()
    }

    pub const fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.session.reasoning_effort
    }

    #[must_use]
    pub fn active_model_key(&self) -> Option<&str> {
        self.session.active_model_key.as_deref()
    }

    #[must_use]
    pub fn model_resolver(&self) -> Option<Arc<ConfigModelResolver>> {
        self.model_resolver.as_ref().map(|slot| Arc::clone(&slot.0))
    }

    /// Returns the attached resolver's [`ModelCatalog`], falling back to the built-in catalog.
    #[must_use]
    pub fn model_catalog(&self) -> &ModelCatalog {
        self.model_resolver
            .as_ref()
            .map_or(&*BUILTIN_CATALOG, |slot| slot.0.catalog())
    }

    pub fn apply_model_switch(
        &mut self,
        target: &ResolvedModelTarget,
        active_model_key: Option<String>,
    ) {
        self.session.model.clone_from(&target.model);
        self.session.active_model_key = active_model_key;
        self.session
            .model_display_name
            .clone_from(&target.display_name);
        self.session.provider.clone_from(&target.provider);
        self.session.reasoning_effort = target.reasoning_effort;
        self.usage.context_window = target.context_window;
        self.usage.model_pricing = target.pricing;
        self.sync_live_overlay();
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.session.reasoning_effort = effort;
        self.sync_live_overlay();
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.session_id.as_deref()
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session.session_id = Some(session_id.into());
    }

    pub fn cwd(&self) -> Option<&str> {
        self.session.cwd.as_deref()
    }

    pub fn session_store(&self) -> Option<&Arc<Mutex<SessionStore>>> {
        self.session.session_store.as_ref()
    }

    pub fn set_session_store(&mut self, store: Arc<Mutex<SessionStore>>) {
        self.session.session_store = Some(store);
    }

    pub fn take_plugin_hint_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<(String, PluginHint)>> {
        self.plugin_hint_rx.take()
    }

    pub fn take_plugin_lifecycle_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>> {
        self.plugin_lifecycle_rx.take()
    }

    #[must_use]
    pub fn active_plugin_restart(&self) -> Option<&PluginRestartStatus> {
        self.restarting_plugins.first()
    }

    pub(crate) fn restarting_plugins(&self) -> &[PluginRestartStatus] {
        &self.restarting_plugins
    }

    pub(crate) fn is_reloading_plugin(&self, plugin: &str) -> bool {
        self.reloading_plugins.contains(plugin)
    }

    pub(crate) fn is_restarting_service(&self, plugin: &str, service: &str) -> bool {
        self.restarting_services
            .iter()
            .any(|(p, s)| p == plugin && s == service)
    }

    pub(crate) fn has_restarting_service_for_plugin(&self, plugin: &str) -> bool {
        self.restarting_services.iter().any(|(p, _)| p == plugin)
    }

    pub(crate) fn has_active_single_restarts(&self) -> bool {
        !self.reloading_plugins.is_empty() || !self.restarting_services.is_empty()
    }

    pub(crate) fn begin_single_plugin_reload(&mut self, plugin: String) {
        _ = self.reloading_plugins.insert(plugin);
        self.sync_plugin_inspector();
    }

    pub(crate) fn begin_service_restart(&mut self, plugin: String, service: String) {
        _ = self.restarting_services.insert((plugin, service));
        self.sync_plugin_inspector();
    }

    pub(crate) fn finish_service_restart(&mut self, plugin: &str, service: &str) {
        self.restarting_services
            .retain(|(p, s)| !(p == plugin && s == service));
        self.sync_plugin_inspector();
    }

    /// Applies the outcome of reloading a single plugin in place without disturbing unrelated
    /// active or unavailable plugins.
    pub fn apply_single_plugin_reload(
        &mut self,
        target: &str,
        client: Option<Arc<PluginClient>>,
        error: Option<&str>,
        retain_existing_on_error: bool,
    ) {
        _ = self.reloading_plugins.remove(target);
        self.restarting_plugins
            .retain(|entry| entry.plugin != target);
        self.restarting_services.retain(|(p, _)| p != target);
        self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{target}"));

        if let Some(new_client) = client {
            let new_name = new_client.manifest().name.clone();
            if let Some(slot) = self.session.plugins.iter_mut().find(|existing| {
                let existing_name = existing.manifest().name.clone();
                existing_name == target || existing_name == new_name
            }) {
                *slot = new_client;
            } else {
                self.session.plugins.push(new_client);
            }
            _ = self.reloading_plugins.remove(&new_name);
            _ = self.unavailable_plugins.remove(target);
            _ = self.unavailable_plugins.remove(&new_name);
            _ = self.unavailable_plugin_reasons.remove(target);
            _ = self.unavailable_plugin_reasons.remove(&new_name);
        } else if error.is_some() && !retain_existing_on_error {
            self.session
                .plugins
                .retain(|existing| existing.manifest().name != target);
        }

        if let Some(err) = error {
            self.mark_plugin_unavailable_with_reason(target.to_owned(), err);
        }

        let plugins = self.session.plugins.clone();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    /// Refreshes plugin commands, service notices, and an open `/plugin` inspector after an
    /// out-of-process `service/restart` completes.
    pub fn refresh_plugin_after_service_restart(&mut self, plugin: &str, service: &str) {
        self.restarting_services
            .retain(|(p, s)| !(p == plugin && s == service));
        let plugins = self.session.plugins.clone();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }
    #[must_use]
    pub fn unavailable_plugin_count(&self) -> usize {
        self.unavailable_plugins.len()
    }

    #[must_use]
    pub const fn unavailable_plugins(&self) -> &BTreeSet<String> {
        &self.unavailable_plugins
    }

    pub(crate) fn unavailable_plugin_reason(&self, plugin: &str) -> Option<&str> {
        self.unavailable_plugin_reasons
            .get(plugin)
            .map(String::as_str)
    }

    /// Marks `plugin` as unavailable without appending a transcript notice.
    pub fn mark_plugin_unavailable(&mut self, plugin: impl Into<String>) {
        let name = plugin.into();
        self.restarting_plugins.retain(|entry| entry.plugin != name);
        self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{name}"));
        self.remove_notice_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{name}."));
        self.unavailable_plugins.insert(name);
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_inspector();
    }

    pub(crate) fn mark_plugin_unavailable_with_reason(
        &mut self,
        plugin: impl Into<String>,
        reason: &str,
    ) {
        let name = plugin.into();
        let trimmed = reason.trim();
        if !trimmed.is_empty() {
            self.unavailable_plugin_reasons
                .insert(name.clone(), trimmed.to_owned());
        }
        self.mark_plugin_unavailable(name);
    }

    pub fn clear_restarting_plugins(&mut self) {
        self.restarting_plugins.clear();
        self.remove_notice_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
        self.sync_plugin_inspector();
    }

    pub fn apply_plugin_lifecycle_event(&mut self, event: PluginLifecycleEvent) {
        match event {
            PluginLifecycleEvent::Restarting {
                plugin,
                attempt,
                max_attempts,
            } => {
                if let Some(existing) = self
                    .restarting_plugins
                    .iter_mut()
                    .find(|entry| entry.plugin == plugin)
                {
                    existing.attempt = attempt;
                    existing.max_attempts = max_attempts;
                } else {
                    self.restarting_plugins.push(PluginRestartStatus {
                        plugin: plugin.clone(),
                        attempt,
                        max_attempts,
                    });
                }
                let key = format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}");
                let message =
                    format!("Restarting plugin {plugin} (attempt {attempt}/{max_attempts})...");
                self.upsert_notice(
                    Notice::new(key, NoticeSeverity::Warn, message)
                        .with_spinner(true)
                        .with_action(NoticeAction::OpenPluginStatus)
                        .with_default_action_hint(),
                );
            }

            PluginLifecycleEvent::Restarted { plugin } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                self.unavailable_plugins.remove(&plugin);
                self.unavailable_plugin_reasons.remove(&plugin);
                self.sync_unavailable_plugins_notice();
                self.sync_plugin_service_notices();
            }

            PluginLifecycleEvent::RestartCancelled { plugin } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
            }

            PluginLifecycleEvent::Unavailable { plugin, reason } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                self.remove_notice_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{plugin}."));
                let summary = summarize_plugin_error(&reason);
                let full_reason = reason.trim();
                self.unavailable_plugin_reasons.insert(
                    plugin.clone(),
                    if full_reason.is_empty() {
                        summary.clone()
                    } else {
                        full_reason.to_owned()
                    },
                );
                if self.unavailable_plugins.insert(plugin.clone()) {
                    self.transcript.push_system_message(format!(
                        "Plugin `{plugin}` is unavailable ({summary}). Run `/plugin reload` to restart it, check `ox.log`, run `/doctor`, or use `/feedback` to report a bug."
                    ));
                }
                self.sync_unavailable_plugins_notice();
            }
        }
        self.sync_plugin_inspector();
    }

    fn sync_unavailable_plugins_notice(&mut self) {
        let count = self.unavailable_plugins.len();
        if count == 0 {
            self.remove_notice(PLUGIN_UNAVAILABLE_NOTICE_KEY);
            return;
        }
        let noun = crate::pluralize(count, "plugin", "plugins");
        self.upsert_notice(
            Notice::new(
                PLUGIN_UNAVAILABLE_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("{count} {noun} unavailable"),
            )
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
        );
    }

    fn sync_plugin_service_notices(&mut self) {
        self.remove_notice_prefix(PLUGIN_SERVICE_NOTICE_PREFIX);
        let mut pending = Vec::new();
        for client in &self.session.plugins {
            let manifest = client.manifest();
            if client.is_unavailable() || self.unavailable_plugins.contains(&manifest.name) {
                continue;
            }
            for service in &manifest.services {
                let (severity, state_label) = match service.state {
                    PluginServiceState::Ready => continue,
                    PluginServiceState::Degraded => (NoticeSeverity::Warn, "degraded"),
                    PluginServiceState::Failed => (NoticeSeverity::Error, "failed"),
                };
                let key = format!(
                    "{PLUGIN_SERVICE_NOTICE_PREFIX}{}.{}",
                    manifest.name, service.name
                );
                let detail = service
                    .error
                    .as_deref()
                    .or(service.summary.as_deref())
                    .and_then(first_line_compact);
                let message = match detail {
                    Some(detail) => {
                        format!(
                            "{}/{}: {state_label} ({detail})",
                            manifest.name, service.name
                        )
                    }
                    None => format!("{}/{}: {state_label}", manifest.name, service.name),
                };
                pending.push(
                    Notice::new(key, severity, message)
                        .with_action(NoticeAction::OpenPluginStatus)
                        .with_default_action_hint()
                        .queued(),
                );
            }
        }
        pending.sort_by_key(|notice| std::cmp::Reverse(notice.severity));
        for notice in pending {
            self.upsert_notice(notice);
        }
    }

    pub fn take_permission_receiver(&mut self) -> Option<PermissionRequestReceiver> {
        self.permission_rx.take()
    }

    #[must_use]
    pub fn plugin_by_name(&self, name: &str) -> Option<Arc<PluginClient>> {
        self.session
            .plugins
            .iter()
            .find(|client| client.manifest().name == name)
            .cloned()
    }

    #[must_use]
    pub fn session_context_snapshot(&self) -> SessionContextSnapshot {
        let mut snapshot = SessionContextSnapshot {
            model: self.session.model.clone(),
            provider: self.session.provider.clone(),
            session_id: self.session.session_id.clone(),
            context_window: self.usage.context_window,
            latest_context_tokens: self.usage.latest_context_tokens,
            auto_compact_threshold_pct: self.usage.auto_compact_threshold_pct,
            compaction_threshold_tokens: self.usage.compaction_threshold_tokens,
            system_tokens: self.usage.system_tokens,
            instructions_tokens: self.usage.instructions_tokens,
            skills_tokens: self.usage.skills_tokens,
            mcp_index_tokens: self.usage.mcp_index_tokens,
            tool_schema_tokens: self.usage.tool_schema_tokens,
            tool_count: self.usage.tool_count,
            session_input_tokens: self.usage.usage.input_tokens,
            session_cache_read_tokens: self.usage.usage.cache_read_tokens,
            session_cache_write_tokens: self.usage.usage.cache_write_tokens,
            ..SessionContextSnapshot::default()
        };
        accumulate_messages_into_snapshot(
            &self.transcript.messages,
            self.transcript.has_leading_compaction_summary,
            &mut snapshot,
        );
        snapshot
    }

    /// Populates `render` with body dimensions, glyphs, and theme palette when `viewport` is
    /// `Some((width, height))`.
    #[must_use]
    pub fn plugin_command_context(&self, viewport: Option<(u16, u16)>) -> PluginCommandContext {
        let render = viewport.and_then(|size| {
            let (body_w, body_h) = crate::render::plugin_render::plugin_view_body_size(size);
            serde_json::to_value(crate::render::plugin_render::render_context_from_app(
                self, body_w, body_h,
            ))
            .ok()
        });
        PluginCommandContext {
            session_id: self.session.session_id.clone(),
            cwd: self.session.cwd.as_deref().map(PathBuf::from),
            model: Some(self.session.model.clone()),
            provider: self.session.provider.clone(),
            session_context: Some(self.session_context_snapshot()),
            render,
        }
    }
}

impl App {
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.transcript.entries
    }

    pub fn visible_entries(&self) -> &[TranscriptEntry] {
        self.transcript.visible_entries()
    }

    pub const fn hidden_turns(&self) -> usize {
        self.transcript.hidden_turns()
    }

    pub const fn clear_keep_turns(&self) -> usize {
        self.transcript.clear_keep_turns
    }

    pub fn messages(&self) -> &[Message] {
        &self.transcript.messages
    }

    #[must_use]
    pub fn active_side_pane(&self) -> Option<SidePane> {
        if self.diff_pane.visible {
            Some(SidePane::Diff)
        } else if self.side_chat.as_ref().is_some_and(|side| side.visible) {
            Some(SidePane::Chat)
        } else {
            None
        }
    }

    #[must_use]
    pub fn focus_target(&self) -> FocusTarget {
        if self.fullscreen.is_some() {
            FocusTarget::Fullscreen
        } else if self.overlay.is_some() {
            FocusTarget::Overlay
        } else {
            let normal = match self.normal_focus {
                NormalFocus::SideChat
                    if self.side_chat.as_ref().is_some_and(|side| side.visible) =>
                {
                    NormalFocus::SideChat
                }
                NormalFocus::DiffPane if self.diff_pane.visible => NormalFocus::DiffPane,
                NormalFocus::TaskStrip if !self.tasks.records().is_empty() => {
                    NormalFocus::TaskStrip
                }
                NormalFocus::Composer
                | NormalFocus::SideChat
                | NormalFocus::DiffPane
                | NormalFocus::TaskStrip => NormalFocus::Composer,
            };
            FocusTarget::Normal(normal)
        }
    }

    pub(crate) const fn focus_composer(&mut self) {
        self.normal_focus = NormalFocus::Composer;
    }

    /// Scroll offset in lines from the bottom (`0` = bottom).
    pub fn scroll(&self) -> u16 {
        self.transcript.scroll.offset()
    }

    /// Inner height in lines of the last rendered transcript viewport, or `0` before the first
    /// frame.
    pub fn viewport_height(&self) -> u16 {
        self.transcript.scroll.viewport_height()
    }

    pub(crate) fn set_viewport_height(&self, height: u16) {
        self.transcript.scroll.set_viewport_height(height);
    }

    pub(crate) const fn scroll_state(&self) -> &ScrollState {
        &self.transcript.scroll
    }

    pub(crate) fn page_scroll_step(&self) -> u16 {
        self.transcript.page_scroll_step()
    }

    pub const fn expanded(&self) -> bool {
        self.transcript.expanded
    }

    pub const fn set_expanded(&mut self, expanded: bool) {
        self.transcript.expanded = expanded;
    }

    pub(crate) const fn markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.transcript.markdown_caches
    }

    pub(crate) fn take_hit_map(&self) -> HitMap {
        mem::take(&mut *self.hit_map.borrow_mut())
    }

    pub(crate) fn set_hit_map(&self, hit_map: HitMap) {
        *self.hit_map.borrow_mut() = hit_map;
    }

    pub(crate) const fn hit_map(&self) -> &RefCell<HitMap> {
        &self.hit_map
    }

    pub const fn usage(&self) -> Usage {
        self.usage.usage
    }

    pub const fn latest_context_tokens(&self) -> u64 {
        self.usage.latest_context_tokens
    }

    pub const fn context_window(&self) -> Option<u64> {
        self.usage.context_window
    }

    pub const fn model_pricing(&self) -> Option<ModelPricing> {
        self.usage.model_pricing
    }

    pub const fn session_cost_micros(&self) -> Option<i64> {
        self.usage.session_cost_micros
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only USD conversion from accumulated micro-dollars"
    )]
    pub fn session_cost_usd(&self) -> Option<f64> {
        self.usage
            .session_cost_micros
            .map(|micros| (micros as f64) / 1_000_000.0)
    }

    pub const fn output_tokens_per_sec(&self) -> Option<f64> {
        self.usage.last_output_tokens_per_sec
    }

    pub fn record_turn_throughput(&mut self, output_tokens: u64, duration_ms: Option<i64>) {
        self.usage.record_throughput(output_tokens, duration_ms);
    }
}

impl App {
    pub fn input(&self) -> &str {
        self.composer.input.as_str()
    }

    /// Cursor byte offset within [`Self::input`].
    pub const fn cursor(&self) -> usize {
        self.composer.input.cursor()
    }

    pub fn history(&self) -> &[String] {
        &self.composer.history
    }

    #[must_use]
    pub fn expanded_input(&self) -> String {
        self.composer.expanded_input()
    }

    /// Replaces the input buffer, moves the cursor to the end, clears history browsing and
    /// active triggers, and prunes unreferenced folded paste entries.
    pub fn set_input(&mut self, text: String) {
        self.composer.set_input(text);
    }

    pub fn pending_attachments(&self) -> &[PendingAttachment] {
        &self.composer.pending_attachments
    }

    #[must_use]
    pub const fn attachment_max_bytes(&self) -> usize {
        self.composer.attachment_max_bytes
    }

    pub fn push_pending_attachment(&mut self, attachment: PendingAttachment) {
        self.composer.pending_attachments.push(attachment);
    }

    #[must_use]
    pub const fn active_trigger(&self) -> Option<&ActiveTrigger> {
        self.composer.active_trigger.as_ref()
    }

    pub fn set_active_trigger(&mut self, trigger: Option<ActiveTrigger>) {
        self.composer.active_trigger = trigger;
    }
}

impl App {
    pub const fn mouse_capture(&self) -> bool {
        self.tui_config.input.mouse.capture
    }

    pub const fn status(&self) -> &AppStatus {
        self.activity.status()
    }

    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    #[must_use]
    pub const fn quit_confirm_hint(&self) -> Option<&'static str> {
        match self.pending_quit {
            Some(pending) => Some(pending.key.hint_text()),
            None => None,
        }
    }

    #[must_use]
    pub fn quit_confirm_remaining(&self, now: Instant) -> Option<Duration> {
        self.pending_quit.map(|pending| {
            QUIT_CONFIRM_WINDOW.saturating_sub(now.saturating_duration_since(pending.armed_at))
        })
    }

    pub fn expire_pending_quit(&mut self, now: Instant) -> bool {
        if let Some(pending) = self.pending_quit
            && now.saturating_duration_since(pending.armed_at) >= QUIT_CONFIRM_WINDOW
        {
            self.clear_pending_quit_at(now);
            return true;
        }
        false
    }

    pub fn clear_pending_quit(&mut self) {
        let now = self.task_clock_now();
        _ = self.clear_pending_quit_at(now);
    }

    pub(super) fn clear_pending_quit_at(&mut self, now: Instant) -> bool {
        let had_quit = self.pending_quit.take().is_some();
        let removed_notice = self.notices.remove_at(QUIT_PENDING_NOTICE_KEY, now);
        had_quit || removed_notice
    }

    fn arm_pending_quit(&mut self, key: QuitConfirmKey, now: Instant) {
        self.pending_quit = Some(PendingQuit { key, armed_at: now });
        self.notices.upsert_at(
            Notice::new(
                QUIT_PENDING_NOTICE_KEY,
                NoticeSeverity::Warn,
                key.hint_text(),
            )
            .with_urgent(true)
            .transient_until(now + QUIT_CONFIRM_WINDOW),
            now,
        );
    }

    #[must_use]
    pub const fn notices(&self) -> &NoticeCenter {
        &self.notices
    }

    pub const fn notices_mut(&mut self) -> &mut NoticeCenter {
        &mut self.notices
    }

    pub(crate) fn upsert_notice(&mut self, notice: Notice) {
        let now = self.task_clock_now();
        self.notices.upsert_at(notice, now);
    }

    pub(crate) fn remove_notice(&mut self, key: &str) {
        let now = self.task_clock_now();
        _ = self.notices.remove_at(key, now);
    }

    pub(crate) fn remove_notice_prefix(&mut self, prefix: &str) {
        let now = self.task_clock_now();
        _ = self.notices.remove_prefix_at(prefix, now);
    }

    pub fn prune_expired_notices(&mut self, now: Instant) -> bool {
        let pruned_bar = self.notices.prune_expired(now);
        let pruned_fullscreen = self
            .fullscreen_notice
            .as_ref()
            .is_some_and(|notice| self.fullscreen.is_none() || now >= notice.expires_at);
        if pruned_fullscreen {
            self.fullscreen_notice = None;
        }
        pruned_bar || pruned_fullscreen
    }

    #[must_use]
    pub fn fullscreen_notice(&self) -> Option<&FullscreenNotice> {
        self.fullscreen
            .as_ref()
            .and(self.fullscreen_notice.as_ref())
    }

    pub fn set_fullscreen_notice(
        &mut self,
        severity: NoticeSeverity,
        message: impl Into<String>,
        duration: Duration,
    ) {
        let now = self.task_clock_now();
        self.set_fullscreen_notice_at(severity, message, duration, now);
    }

    pub fn set_fullscreen_notice_at(
        &mut self,
        severity: NoticeSeverity,
        message: impl Into<String>,
        duration: Duration,
        now: Instant,
    ) {
        if self.fullscreen.is_none() {
            return;
        }
        self.fullscreen_notice = Some(FullscreenNotice {
            severity,
            message: message.into(),
            expires_at: now + duration,
        });
    }

    pub fn clear_fullscreen_notice(&mut self) {
        self.fullscreen_notice = None;
    }

    pub fn mark_code_block_copied(&mut self, block: CodeBlockId) {
        let now = self.task_clock_now();
        self.mark_code_block_copied_at(block, now);
    }

    pub fn mark_code_block_copied_at(&mut self, block: CodeBlockId, now: Instant) {
        self.copied_code_block = Some(CopiedCodeBlock {
            block,
            expires_at: now + CODE_BLOCK_COPIED_TTL,
        });
    }

    #[must_use]
    pub fn copied_code_block(&self) -> Option<CodeBlockId> {
        self.copied_code_block.map(|state| state.block)
    }

    #[must_use]
    pub fn copied_code_block_expiry(&self) -> Option<Instant> {
        self.copied_code_block.map(|state| state.expires_at)
    }

    pub fn expire_copied_code_block(&mut self, now: Instant) -> bool {
        let expired = self
            .copied_code_block
            .is_some_and(|state| now >= state.expires_at);
        if expired {
            self.copied_code_block = None;
        }
        expired
    }

    pub(super) fn clear_copied_code_block_for(&mut self, surface: CodeBlockSurface) {
        if self
            .copied_code_block
            .is_some_and(|state| state.block.surface == surface)
        {
            self.copied_code_block = None;
        }
    }

    pub(super) fn set_fullscreen(&mut self, mode: FullscreenMode) {
        self.fullscreen_notice = None;
        self.fullscreen = Some(mode);
    }

    pub(super) fn take_fullscreen(&mut self) -> Option<FullscreenMode> {
        self.fullscreen_notice = None;
        let previous = self.fullscreen.take();
        if previous.is_some() && self.overlay.is_none() && self.active_permission.is_none() {
            self.promote_next_permission();
        }
        previous
    }

    #[must_use]
    pub fn next_notice_expiry(&self) -> Option<Instant> {
        let bar = self.notices.next_expiry();
        let fullscreen = self.fullscreen_notice().map(|notice| notice.expires_at);
        match (bar, fullscreen) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(super) fn handle_notice_bar_click(&mut self, now: Instant) {
        let Some(action) = self.notices.primary().map(|notice| notice.action) else {
            return;
        };
        match action {
            NoticeAction::OpenPluginStatus => {
                self.open_plugin_status_overlay();
            }
            NoticeAction::Dismiss => {
                _ = self.notices.dismiss_primary_at(now);
            }
        }
    }

    pub const fn is_busy(&self) -> bool {
        self.activity.is_busy()
    }

    pub fn set_active_steering(&mut self, steering: Option<SteeringSender>) {
        self.activity.set_active_steering(steering);
    }

    #[must_use]
    pub fn pending_steering(&self) -> Vec<SteeringMessage> {
        self.activity.pending_steering()
    }

    #[must_use]
    pub fn needs_spinner(&self) -> bool {
        (self.is_busy() && self.tui_config.chrome.activity_indicator)
            || self.notices.has_spinner()
            || self.visible_entries().iter().any(|entry| {
                matches!(
                    entry,
                    TranscriptEntry::ToolCall {
                        status: ToolCallStatus::Running,
                        ..
                    }
                )
            })
            || self.tasks.has_running()
            || matches!(
                self.overlay(),
                Some(Overlay::Info {
                    streaming: true,
                    ..
                })
            )
            || matches!(
                self.overlay(),
                Some(Overlay::Inspector(state))
                    if state
                        .banner
                        .as_ref()
                        .is_some_and(|(status, _)| *status == InspectorStatus::Pending)
                        || state
                            .items
                            .iter()
                            .any(|item| item.status == InspectorStatus::Pending)
            )
            || self.has_active_single_restarts()
            || self.side_chat.as_ref().is_some_and(|side| side.streaming)
            || (self.diff_pane.visible && self.diff_pane.loading)
    }

    pub const fn turn_started_at(&self) -> Option<Instant> {
        self.activity.turn_started_at()
    }

    #[must_use]
    pub const fn last_activity_at(&self) -> Instant {
        self.activity.last_activity_at()
    }

    pub const fn record_activity(&mut self, now: Instant) {
        self.activity.record_activity(now);
    }

    pub(crate) fn idle_compaction_deadline(
        &self,
        timeout: Duration,
        keep_recent_tokens: u64,
    ) -> Option<Instant> {
        if self.is_busy()
            || self.is_loading_plugins()
            || self.has_active_permission_overlay()
            || matches!(self.fullscreen, Some(FullscreenMode::Rewind(_)))
            || ox_core::compaction::find_cut_point(&self.transcript.messages, keep_recent_tokens)
                .is_none()
        {
            return None;
        }
        self.activity.idle_compaction_deadline(timeout)
    }

    pub(crate) const fn mark_idle_compacted(&mut self) {
        self.activity.mark_idle_compacted();
    }

    pub(crate) fn is_return_recap_due(&self, now: Instant) -> bool {
        let Some(threshold) = self.tui_config.recap.effective_idle_duration() else {
            return false;
        };
        !self.is_busy()
            && !self.transcript.messages.is_empty()
            && self.activity.is_return_recap_due(now, threshold)
    }

    pub(crate) const fn mark_recapped_this_window(&mut self) {
        self.activity.mark_recapped();
    }

    pub fn push_recap_card(&mut self, content: impl Into<String>) {
        self.transcript.push_recap_card(content);
    }

    #[must_use]
    pub fn elapsed_turn_secs(&self) -> Option<u64> {
        self.activity.elapsed_turn_secs()
    }

    #[doc(hidden)]
    pub const fn set_elapsed_turn_secs_override(&mut self, secs: Option<u64>) {
        self.activity.set_elapsed_turn_secs_override(secs);
    }

    #[must_use]
    pub fn task_clock_now(&self) -> Instant {
        self.activity.task_clock_now()
    }

    #[doc(hidden)]
    pub const fn set_task_clock_override(&mut self, now: Option<Instant>) {
        self.activity.set_task_clock_override(now);
    }

    #[must_use]
    pub(crate) fn wall_clock_now_ms(&self) -> i64 {
        self.activity.wall_clock_now_ms()
    }

    #[doc(hidden)]
    pub const fn set_wall_clock_ms_override(&mut self, now_ms: Option<i64>) {
        self.activity.set_wall_clock_ms_override(now_ms);
    }

    pub const fn spinner_tick(&self) -> usize {
        self.activity.spinner_tick()
    }

    pub const fn tick_spinner(&mut self) {
        self.activity.tick_spinner();
    }

    #[cfg(test)]
    pub(crate) const fn set_turn_started_at(&mut self, started_at: Option<Instant>) {
        self.activity.set_turn_started_at(started_at);
    }

    pub const fn fullscreen(&self) -> Option<&FullscreenMode> {
        self.fullscreen.as_ref()
    }

    #[cfg(test)]
    pub(crate) const fn fullscreen_mut(&mut self) -> Option<&mut FullscreenMode> {
        self.fullscreen.as_mut()
    }

    pub const fn theme(&self) -> &Theme {
        &self.theme
    }

    #[must_use]
    pub fn active_theme_name(&self) -> &str {
        &self.active_theme_name
    }

    pub const fn tui_config(&self) -> &TuiConfig {
        &self.tui_config
    }

    /// Configured line-start prefix character for built-in and plugin commands.
    #[must_use]
    pub const fn command_prefix(&self) -> char {
        self.tui_config.input.triggers.command
    }

    pub const fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub const fn keymap_mut(&mut self) -> &mut Keymap {
        &mut self.keymap
    }

    pub const fn commands_mut(&mut self) -> &mut CommandRegistry {
        &mut self.commands
    }

    pub const fn statusline(&self) -> &StatusLineConfig {
        &self.statusline.config
    }

    #[must_use]
    pub fn statusline_lines(&self) -> &[Line<'static>] {
        &self.statusline.cached_lines
    }

    pub fn set_statusline_lines(&mut self, lines: Vec<Line<'static>>) {
        self.statusline.cached_lines = lines;
        self.sync_plugin_inspector();
    }

    #[must_use]
    pub fn statusline_input(&self, width: u16) -> StatusLineInput {
        crate::render::statusline::statusline_input_from_app(self, width)
    }

    #[must_use]
    pub const fn active_hint(&self) -> Option<&ActiveHint> {
        self.hint_engine.active()
    }

    pub const fn hint_engine_mut(&mut self) -> &mut HintEngine {
        &mut self.hint_engine
    }

    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref().map(|active| &active.overlay)
    }

    pub fn open_overlay(&mut self, overlay: Overlay) {
        self.open_overlay_with_kind(overlay, OverlayKind::Generic);
    }

    pub fn open_mode_picker(&mut self) {
        let current = self.session.session_mode;
        let modes = SessionMode::available(self.session.has_permission_classifier).to_vec();
        let selected = modes.iter().position(|&mode| mode == current).unwrap_or(0);
        let items: Vec<String> = modes
            .iter()
            .map(|&mode| {
                let marker = if mode == current { " (active)" } else { "" };
                format!("{}{} — {}", mode.display_name(), marker, mode.description())
            })
            .collect();
        let details = format_mode_policy_details(&self.session.mode_policy);
        let title = format!("Session Mode (current: {})", current.display_name());
        self.open_overlay_with_kind(
            Overlay::select_with_details(title, items, selected, details),
            OverlayKind::SessionModeSelect { modes },
        );
    }

    pub fn open_plugin_status_overlay(&mut self) {
        let state = self.build_plugin_inspector_state();
        self.open_overlay_with_kind(Overlay::inspector(state), OverlayKind::PluginInspector);
    }

    pub fn open_side_question(&mut self, question: &str) {
        let title = format!("btw: {question}");
        self.open_overlay_with_kind(Overlay::info(title, "", true), OverlayKind::SideQuestion);
    }

    pub fn append_side_question_delta(&mut self, delta: &str) {
        if let Some(ActiveOverlay {
            overlay: Overlay::Info { body, .. },
            kind: OverlayKind::SideQuestion,
        }) = self.overlay.as_mut()
        {
            body.push_str(delta);
        }
    }

    pub fn finish_side_question(&mut self, error: Option<&str>) {
        if let Some(ActiveOverlay {
            overlay: Overlay::Info {
                body, streaming, ..
            },
            kind: OverlayKind::SideQuestion,
        }) = self.overlay.as_mut()
        {
            *streaming = false;
            if let Some(err) = error {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str("Error: ");
                body.push_str(err);
            } else if body.is_empty() {
                body.push_str("(no response)");
            }
        }
    }

    #[must_use]
    pub const fn has_side_question_overlay(&self) -> bool {
        matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::SideQuestion,
                ..
            })
        )
    }

    pub fn open_side_chat_list(&mut self, sessions: &[SessionSummary]) {
        let mut items = Vec::with_capacity(sessions.len());
        let mut session_ids = Vec::with_capacity(sessions.len());
        for session in sessions {
            let title = if session.title.trim().is_empty() {
                "(untitled)"
            } else {
                session.title.as_str()
            };
            let msg_word = crate::pluralize(session.message_count, "msg", "msgs");
            let count = session.message_count;
            let id = &session.id;
            items.push(format!("{title} ({count} {msg_word}) [{id}]"));
            session_ids.push(session.id.clone());
        }
        self.open_overlay_with_kind(
            Overlay::select("Side chats", items),
            OverlayKind::SideChatList { session_ids },
        );
    }

    fn open_overlay_with_kind(&mut self, overlay: Overlay, kind: OverlayKind) {
        self.last_click = None;
        self.unfocus_task_strip();
        self.replace_overlay(Some(ActiveOverlay { overlay, kind }));
    }

    fn sync_inspector(
        &mut self,
        matches_kind: impl Fn(&OverlayKind) -> bool,
        build: impl FnOnce(&Self) -> (Vec<InspectorItem>, Option<(InspectorStatus, String)>),
    ) {
        let active = matches!(
            self.overlay.as_ref(),
            Some(ActiveOverlay {
                overlay: Overlay::Inspector(_),
                kind,
            }) if matches_kind(kind)
        );
        if !active {
            return;
        }
        let (items, banner) = build(self);
        if let Some(ActiveOverlay {
            overlay: Overlay::Inspector(state),
            kind,
        }) = self.overlay.as_mut()
            && matches_kind(kind)
        {
            state.update_items(items, banner);
        }
    }

    pub(super) fn clear_overlay(&mut self) {
        self.replace_overlay(None);
    }

    #[must_use]
    pub(crate) const fn has_active_permission_overlay(&self) -> bool {
        self.active_permission.is_some()
            && matches!(
                self.overlay,
                Some(ActiveOverlay {
                    kind: OverlayKind::PermissionConfirm,
                    ..
                })
            )
    }

    pub(crate) fn notify_permission_pending(&mut self) {
        self.push_notice(
            PERMISSION_PENDING_NOTICE_KEY,
            NoticeSeverity::Warn,
            "Resolve the pending permission prompt first.",
        );
    }

    fn replace_overlay(&mut self, next: Option<ActiveOverlay>) {
        let replacing_with_permission = matches!(
            next,
            Some(ActiveOverlay {
                kind: OverlayKind::PermissionConfirm,
                ..
            })
        );
        if self.has_active_permission_overlay() && !replacing_with_permission {
            self.notify_permission_pending();
            return;
        }
        if let Some(ActiveOverlay {
            kind: OverlayKind::ThemePicker { previous, .. },
            ..
        }) = mem::replace(&mut self.overlay, next)
        {
            self.restore_theme(*previous);
        }
    }

    pub fn open_palette(&mut self) {
        let mut entries = Vec::new();

        for spec in self.commands.specs() {
            entries.push(PaletteEntry {
                name: format!("/{}", spec.name),
                description: spec.description.clone(),
                shortcut: None,
                target: PaletteTarget::SlashCommand(spec.name.clone()),
            });
        }

        for &action in CommandId::ALL {
            let sequences = self.keymap.sequences_for(action);
            let shortcut = (!sequences.is_empty()).then(|| {
                sequences
                    .into_iter()
                    .map(|seq| seq.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            entries.push(PaletteEntry {
                name: action.name().to_owned(),
                description: action.description().to_owned(),
                shortcut,
                target: PaletteTarget::KeyAction(action),
            });
        }

        self.open_overlay(Overlay::palette("Command Palette", entries));
    }

    #[cfg(test)]
    pub const fn last_overlay_outcome(&self) -> Option<&OverlayOutcome> {
        self.last_overlay_outcome.as_ref()
    }

    /// Opens the permission overlay immediately if no overlay or prompt is active, or queues
    /// `request` otherwise.
    pub fn enqueue_permission_request(&mut self, request: PendingPermissionRequest) {
        if request.is_cancelled() {
            return;
        }
        if let Some(decision) = self
            .permission_cache
            .lookup(&request.as_permission_request())
        {
            request.respond(decision);
            return;
        }
        if self.active_permission.is_some() || self.overlay.is_some() {
            self.queued_permissions.push_back(request);
        } else {
            self.activate_permission_request(request);
        }
    }

    /// Returns `(id, tool_name, arguments, reason)` for the active permission prompt.
    #[must_use]
    pub fn active_permission_prompt(&self) -> Option<(u64, &str, &Value, Option<&str>)> {
        let (id, req) = self.active_permission.as_ref()?;
        Some((*id, &req.tool_name, &req.arguments, req.reason.as_deref()))
    }

    /// Denies and clears all active and queued permission requests.
    pub fn cancel_pending_permissions(&mut self) {
        if let Some((_, active)) = self.active_permission.take() {
            active.respond(PermissionDecision::Deny);
        }
        while let Some(queued) = self.queued_permissions.pop_front() {
            queued.respond(PermissionDecision::Deny);
        }
        if matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::PermissionConfirm,
                ..
            })
        ) {
            self.overlay = None;
        }
    }

    pub(super) fn resolve_active_permission(
        &mut self,
        decision: PermissionDecision,
        scope: PermissionDecisionScope,
    ) {
        if let Some((_, active)) = self.active_permission.take() {
            if scope == PermissionDecisionScope::Session {
                _ = self
                    .permission_cache
                    .record(&active.as_permission_request(), decision);
            }
            active.respond(decision);
        }
        self.promote_next_permission();
    }

    pub(super) fn promote_next_permission(&mut self) {
        while let Some(next) = self.queued_permissions.pop_front() {
            if next.is_cancelled() {
                continue;
            }
            if let Some(decision) = self.permission_cache.lookup(&next.as_permission_request()) {
                next.respond(decision);
                continue;
            }
            self.activate_permission_request(next);
            return;
        }
    }

    fn close_fullscreen(&mut self) {
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.cancel_rewind(),
            Some(FullscreenMode::TaskPreview(_)) => self.close_task_preview(),
            Some(FullscreenMode::Resume(_) | FullscreenMode::PluginView(_)) => {
                _ = self.take_fullscreen();
                self.last_click = None;
            }
            None => {}
        }
    }

    fn activate_permission_request(&mut self, request: PendingPermissionRequest) {
        let id = self.next_permission_id;
        self.next_permission_id = self.next_permission_id.wrapping_add(1);
        let overlay = if request.tool_name == EXIT_PLAN_MODE_TOOL_NAME {
            let message = format_exit_plan_mode_prompt(&request);
            Overlay::confirm_with_labels(
                "Exit Plan Mode",
                message,
                false,
                "[y] Exit Plan",
                "[n] Stay in Plan",
            )
        } else {
            let (message, arguments) = format_permission_prompt(&request);
            Overlay::permission_with_arguments(
                "Permission Required",
                message,
                arguments,
                request.cache_target.is_cacheable(),
                request.cache_target.display_summary(),
            )
        };
        self.active_permission = Some((id, request));
        self.close_fullscreen();
        self.open_overlay_with_kind(overlay, OverlayKind::PermissionConfirm);
    }

    /// Refreshes any open snapshot-backed overlay in place after live session state updates.
    pub(super) fn sync_live_overlay(&mut self) {
        let Some(active) = self.overlay.as_ref() else {
            return;
        };
        if matches!(active.kind, OverlayKind::ContextBreakdown) {
            let updated_body = crate::render::context::format_context_breakdown_markdown(
                &self.session_context_snapshot(),
            );
            if let Some(ActiveOverlay {
                overlay: Overlay::Info { body, .. },
                ..
            }) = self.overlay.as_mut()
            {
                *body = updated_body;
            }
        }
    }
}

fn format_mode_policy_details(policy: &ModePolicySummary) -> Vec<String> {
    let hooks_line = if policy.hooks.is_empty() {
        "Active hooks: (none)".to_owned()
    } else {
        format!("Active hooks: {}", policy.hooks.join(", "))
    };
    let guard_line = if policy.guard_rules.is_empty() {
        "Guard rules:  (none)".to_owned()
    } else {
        format!(
            "Guard rules ({}): {}",
            policy.guard_rules.len(),
            policy.guard_rules.join(", ")
        )
    };
    vec![hooks_line, guard_line]
}

fn format_exit_plan_mode_prompt(request: &PendingPermissionRequest) -> String {
    let mut message = request
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("Exit Plan mode and enable mutating tools?")
        .to_owned();
    if let Some(summary) = request
        .arguments
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        message.push_str("\n\nPlan summary: ");
        message.push_str(summary);
    }
    message
}

fn format_permission_prompt(request: &PendingPermissionRequest) -> (String, Option<String>) {
    let mut message = format!("Allow tool `{}` to run?", request.tool_name);
    if let Some(reason) = request.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        message.push_str("\n\n");
        message.push_str(reason.trim());
    }
    let arguments = (!request.arguments.is_null() && request.arguments != serde_json::json!({}))
        .then(|| request.arguments.to_string());
    (message, arguments)
}

pub(crate) fn first_line_compact(text: &str) -> Option<String> {
    let first_line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(first_line.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn summarize_plugin_error(reason: &str) -> String {
    first_line_compact(reason).unwrap_or_else(|| "restart failed".to_owned())
}

#[cfg(test)]
mod tests;
