//! Pure Elm / TEA-style state machine for the terminal UI.

mod diff_pane;
mod dispatch;
mod doctor_inspector;
mod entry_viewer;
mod events;
mod mouse;
mod notices;
mod overlay;
mod plugin_inspector;
mod plugin_view;
mod plugins;
mod resume;
mod rewind;
mod side_chat;
mod state;
mod tasks;
mod theme_picker;
mod types;

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use ox_core::agent::{DetachHandle, SteeringMessage, SteeringSender};
use ox_core::catalog::{ModelCatalog, ModelPricing};
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::context::AgentContextMetadata;
use ox_core::mailbox::{AgentMailbox, PeerSessionHandle};
use ox_core::message::{ContentBlock, Message};
use ox_core::permissions::{
    AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE, SessionMode, SessionPermissionCache,
};
use ox_core::plugin::{PluginHint, PluginLifecycleEvent, PluginTaskEvent};
use ox_core::session::{SessionArchiveFilter, SessionRecord, SessionStore};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle};
use ox_protocol::tui::TranscriptViewMode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use tokio::sync::{Notify, mpsc};

pub use self::diff_pane::DiffPaneState;
use self::doctor_inspector::DoctorInspectorState;
#[cfg(test)]
pub(crate) use self::entry_viewer::entry_viewer_copy_text;
pub(crate) use self::events::format_attachment_label;
pub use self::resume::ResumeRow;
pub(crate) use self::resume::with_session_store;
pub use self::side_chat::SideChatState;
use self::state::{
    ActivityState, ComposerState, ModeSelection, SessionMeta, StatuslineState, TranscriptState,
    UsageState,
};
pub use self::state::{ExpandOverrides, ExpandState, ScrollState, TopScrollState, TrackedEntries};
use self::tasks::BackgroundTaskStripState;
#[cfg(test)]
pub(crate) use self::tasks::MAX_TASK_PREVIEW_ENTRIES;
pub use self::tasks::{
    BackgroundTaskRecord, FinishedTaskCounts, TaskKind, TaskStripItem, format_elapsed_compact,
};
use self::theme_picker::TuiOverrideLayers;
use self::types::{
    ActiveOverlay, CopiedCodeBlock, LastClick, MouseGesture, OverlayKind, PendingChord,
    PendingQuit, QuitConfirmKey, ThemeRestore,
};
pub use self::types::{
    AppAction, AppStatus, CodeBlockId, CodeBlockSurface, DEFAULT_CLEAR_KEEP_TURNS,
    EntryViewerSource, EntryViewerState, FocusTarget, FullscreenMode, FullscreenNotice,
    LocalNotice, NormalFocus, PendingSubmit, PluginRestartStatus, PluginViewState,
    ResumePreviewTarget, ResumeState, RewindMode, RewindState, SidePane, TaskId, TaskPreviewState,
    TaskState, ToolCallStatus, TranscriptEntry,
};
#[cfg(test)]
pub use self::types::{
    CODE_BLOCK_COPIED_TTL, DETACH_CONFIRM_WINDOW, PERMISSION_GUARD_WINDOW,
    PERMISSION_TYPING_RECENCY, QUIT_CONFIRM_WINDOW,
};
pub(crate) use self::types::{
    CachedEntryViewerLines, EntryViewerCacheKey, PendingCompact, PluginLoadKind, ViewerLinesCache,
};
use crate::doctor::DoctorRunner;
use crate::hints::{ActiveHint, HintEngine, HintStore};
use crate::input::command::CommandRegistry;
use crate::input::history::HistoryStore;
use crate::input::inspector::InspectorStatus;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;
#[cfg(test)]
use crate::input::overlay::OverlayOutcome;
use crate::input::tokens::InlineTokenSpan;
use crate::input::trigger::ActiveTrigger;
use crate::notices::{Notice, NoticeCenter, NoticeSeverity};
use crate::permissions::{PendingPermissionRequest, PermissionRequestReceiver};
use crate::render::hit_map::HitMap;
use crate::render::markdown::MarkdownCache;
use crate::render::selection::SelectionRange;
use crate::render::statusline::{
    RenderedStatusline, StatusLineConfig, StatusLineInput, StatuslineHitRegion,
};
use crate::render::transcript_cache::TranscriptRenderCache;
use crate::runner::PluginReloader;
use crate::style::config::TuiConfig;
use crate::style::theme::Theme;

pub(crate) const MODEL_SWITCH_NOTICE_KEY: &str = "session.model";
pub(crate) const EFFORT_SWITCH_NOTICE_KEY: &str = "session.effort";
pub(crate) const MODEL_NOTICE_TTL: Duration = Duration::from_secs(4);
const SESSION_SWITCH_NOTICE_TTL: Duration = Duration::from_secs(8);
const SESSION_MODE_NOTICE_KEY: &str = "session.mode";
pub(crate) const SESSION_ARCHIVE_NOTICE_KEY: &str = "session.archive";
pub(crate) const YOLO_MODE_NOTICE_KEY: &str = "session.mode.yolo";
pub(crate) const BUSY_COMMAND_NOTICE_KEY: &str = "command.busy";
const COMPACT_QUEUED_NOTICE_KEY: &str = "compact.queued";
const MAX_RECENT_SESSIONS: usize = 3;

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
    tui_config: Box<TuiConfig>,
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
    active_detach: Option<DetachHandle>,
    peer_handle: Option<Box<PeerSessionHandle>>,
    active_permission: Option<(u64, PendingPermissionRequest)>,
    queued_permissions: VecDeque<PendingPermissionRequest>,
    next_permission_id: u64,
    hit_map: RefCell<HitMap>,
    screen_snapshot: RefCell<Buffer>,
    mouse_gesture: MouseGesture,
    last_click: Option<LastClick>,
    should_quit: bool,
}

impl App {
    pub fn new(model: impl Into<String>) -> Self {
        let tui_config = Box::new(TuiConfig::default());
        let hint_engine = HintEngine::with_triggers(tui_config.hints, tui_config.input.triggers);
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
            active_detach: None,
            peer_handle: None,
            active_permission: None,
            queued_permissions: VecDeque::new(),
            next_permission_id: 1,
            hit_map: RefCell::new(HitMap::default()),
            screen_snapshot: RefCell::new(Buffer::empty(Rect::ZERO)),
            mouse_gesture: MouseGesture::Idle,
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
        if self.session.session_store.is_some() {
            self.refresh_recent_sessions();
        }
        self
    }

    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.session.cwd = Some(cwd.into());
        self.reload_prompt_history();
        if self.session.session_store.is_some() {
            self.refresh_recent_sessions();
        }
        self
    }

    #[must_use]
    pub const fn with_sandbox_enabled(mut self, enabled: bool) -> Self {
        self.session.sandbox_enabled = enabled;
        self
    }

    #[must_use]
    pub const fn sandbox_enabled(&self) -> bool {
        self.session.sandbox_enabled
    }

    #[must_use]
    pub fn with_recent_sessions(mut self, mut sessions: Vec<SessionRecord>) -> Self {
        sessions.truncate(MAX_RECENT_SESSIONS);
        self.session.recent_sessions = sessions;
        self
    }

    #[must_use]
    pub fn recent_sessions(&self) -> &[SessionRecord] {
        &self.session.recent_sessions
    }

    #[must_use]
    pub fn with_app_version(mut self, version: impl Into<Cow<'static, str>>) -> Self {
        self.session.app_version = version.into();
        self
    }

    #[must_use]
    pub fn app_version(&self) -> &str {
        self.session.app_version.as_ref()
    }

    #[must_use]
    pub fn plugin_count(&self) -> usize {
        self.session
            .plugin_count_override
            .unwrap_or(self.session.plugins.len())
    }

    #[must_use]
    pub fn skill_count(&self) -> usize {
        self.session.skills.as_deref().map_or(0, SkillRegistry::len)
    }

    #[doc(hidden)]
    pub const fn set_plugin_count_override(&mut self, count: Option<usize>) {
        self.session.plugin_count_override = count;
    }

    pub(crate) fn refresh_recent_sessions(&mut self) {
        let Some(store) = self.session.session_store.as_ref() else {
            self.session.recent_sessions.clear();
            return;
        };
        let cwd = self.session.cwd.as_deref();
        let active_id = self.session.session_id.as_deref();
        match with_session_store(store, |s| {
            s.list_sessions_page(
                cwd,
                None,
                MAX_RECENT_SESSIONS + 1,
                SessionArchiveFilter::Active,
            )
        }) {
            Ok(page) => {
                self.session.recent_sessions = page
                    .sessions
                    .into_iter()
                    .filter(|record| Some(record.id.as_str()) != active_id)
                    .take(MAX_RECENT_SESSIONS)
                    .collect();
            }
            Err(_) => {
                self.session.recent_sessions.clear();
            }
        }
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
    pub const fn with_user_selected_session_mode(mut self) -> Self {
        self.mark_user_selected_session_mode();
        self
    }

    #[must_use]
    pub const fn with_pending_auto_mode(mut self) -> Self {
        self.session.mode_selection = ModeSelection::PendingAuto;
        self
    }

    #[must_use]
    pub fn with_auto_mode_unavailable_notice(mut self) -> Self {
        self.notify_auto_mode_requires_classifier();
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
        matches!(self.session.mode_selection, ModeSelection::Selected)
    }

    pub(crate) const fn take_pending_auto_mode(&mut self) -> bool {
        if matches!(self.session.mode_selection, ModeSelection::PendingAuto) {
            self.session.mode_selection = ModeSelection::Default;
            true
        } else {
            false
        }
    }

    pub(super) const fn mark_user_selected_session_mode(&mut self) {
        self.session.mode_selection = ModeSelection::Selected;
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
            && !self.user_selected_session_mode()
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
    pub(crate) fn notify_auto_mode_requires_classifier(&mut self) {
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
        let prefix = self.command_prefix();
        let hint = self
            .keymap
            .sequences_for(CommandId::CycleSessionMode)
            .into_iter()
            .next()
            .map_or_else(
                || format!("{prefix}mode"),
                |seq| format!("{seq} or {prefix}mode"),
            );
        if mode == SessionMode::Yolo {
            self.remove_notice(SESSION_MODE_NOTICE_KEY);
            self.notify_session_only_switch(
                YOLO_MODE_NOTICE_KEY,
                NoticeSeverity::Warn,
                "YOLO mode active, all permission checks bypassed",
                None,
                Some(&hint),
            );
        } else {
            self.remove_notice(YOLO_MODE_NOTICE_KEY);
            self.notify_session_only_switch(
                SESSION_MODE_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("Session mode: {}", mode.display_name()),
                None,
                Some(&hint),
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
        action_hint: Option<&str>,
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
    pub fn with_session_store(mut self, store: Arc<Mutex<SessionStore>>) -> Self {
        self.session.session_store = Some(store);
        self.refresh_recent_sessions();
        self
    }

    #[must_use]
    pub fn with_hint_store(mut self, store: HintStore) -> Self {
        self.hint_engine.load_from_store(&store);
        self.session.hint_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_history_store(mut self, store: HistoryStore) -> Self {
        self.session.history_store = Some(store);
        self.reload_prompt_history();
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

    pub fn take_doctor_runner(&mut self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.take().map(|slot| slot.0)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn pending_compact(&self) -> Option<&PendingCompact> {
        self.pending_compact.as_ref()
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

    pub(super) fn apply_tui_config(&mut self, tui_config: TuiConfig) {
        self.hint_engine.set_config(tui_config.hints);
        self.hint_engine.set_triggers(tui_config.input.triggers);
        *self.tui_config = tui_config;
    }

    #[must_use]
    pub fn with_tui_config(mut self, tui_config: TuiConfig) -> Self {
        let transcript_view = tui_config.transcript_view;
        self.apply_tui_config(tui_config);
        self.transcript.expand.set_view(transcript_view);
        self.reload_prompt_history();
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

    pub fn set_context_metadata(&mut self, metadata: AgentContextMetadata) {
        if self.usage.context_metadata != metadata {
            self.usage.context_metadata = metadata;
            self.sync_live_overlay();
        }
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

    pub fn clear_session_id(&mut self) {
        self.session.session_id = None;
    }

    pub fn cwd(&self) -> Option<&str> {
        self.session.cwd.as_deref()
    }

    pub fn session_store(&self) -> Option<&Arc<Mutex<SessionStore>>> {
        self.session.session_store.as_ref()
    }

    pub fn set_session_store(&mut self, store: Arc<Mutex<SessionStore>>) {
        self.session.session_store = Some(store);
        self.refresh_recent_sessions();
    }

    pub fn take_permission_receiver(&mut self) -> Option<PermissionRequestReceiver> {
        self.permission_rx.take()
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

    pub(super) fn set_normal_focus(&mut self, focus: NormalFocus) {
        if matches!(self.normal_focus, NormalFocus::TaskStrip)
            && !matches!(focus, NormalFocus::TaskStrip)
        {
            _ = self.tasks.set_finished_expanded(false);
        }
        self.normal_focus = focus;
    }

    pub(crate) fn focus_composer(&mut self) {
        self.set_normal_focus(NormalFocus::Composer);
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

    pub const fn transcript_view(&self) -> TranscriptViewMode {
        self.transcript.expand.view()
    }

    pub fn set_transcript_view(&mut self, view: TranscriptViewMode) {
        self.transcript.expand.set_view(view);
        if let Some(side) = self.side_chat.as_mut() {
            side.clear_expand_overrides();
        }
    }

    pub fn toggle_focus(&mut self) {
        self.transcript.expand.toggle_focus();
        if let Some(side) = self.side_chat.as_mut() {
            side.clear_expand_overrides();
        }
    }

    pub(crate) fn toggle_focus_group(&mut self, anchor: usize) {
        if anchor < self.transcript.entries.len() {
            self.transcript.expand.toggle_group(anchor);
        }
    }

    pub const fn expanded(&self) -> bool {
        self.transcript.expand.default_expanded()
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        self.transcript.expand.set_default(expanded);
        if let Some(side) = self.side_chat.as_mut() {
            side.clear_expand_overrides();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_entry_expanded(&self, entry_idx: usize) -> bool {
        self.transcript.expand.is_expanded(entry_idx)
    }

    pub(crate) fn toggle_entry_expanded(&mut self, entry_idx: usize) {
        if entry_idx < self.transcript.entries.len() {
            self.transcript.expand.toggle_entry(entry_idx);
        }
    }

    pub(crate) const fn expand_overrides(&self) -> &ExpandOverrides {
        self.transcript.expand.overrides()
    }

    pub(crate) const fn tracked_entries(&self) -> &TrackedEntries {
        &self.transcript.entries
    }

    pub(crate) const fn markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.transcript.markdown_caches
    }

    pub(crate) const fn transcript_render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        &self.transcript.render_cache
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

    pub(crate) fn update_screen_snapshot(&self, buf: &Buffer) {
        self.screen_snapshot.borrow_mut().clone_from(buf);
    }

    #[must_use]
    pub(crate) fn active_selection(&self) -> Option<SelectionRange> {
        match self.mouse_gesture {
            MouseGesture::Selecting {
                anchor,
                focus,
                region,
            } => SelectionRange::new(anchor, focus, region),
            MouseGesture::Idle | MouseGesture::PendingClick { .. } => None,
        }
    }

    #[must_use]
    pub(crate) const fn is_selecting_text(&self) -> bool {
        matches!(self.mouse_gesture, MouseGesture::Selecting { .. })
    }

    pub const fn cancel_mouse_gesture(&mut self) {
        self.mouse_gesture = MouseGesture::Idle;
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

    pub const fn set_session_cost_micros(&mut self, cost_micros: Option<i64>) {
        self.usage.session_cost_micros = cost_micros;
    }

    pub(super) fn persist_session_cost_delta(&self, delta_micros: i64) {
        let (Some(store), Some(session_id)) = (
            self.session.session_store.as_ref(),
            self.session.session_id.as_deref(),
        ) else {
            return;
        };
        if let Err(err) = with_session_store(store, |guard| {
            guard.add_session_cost_micros(session_id, delta_micros)
        }) {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to persist session cost delta"
            );
        }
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
        self.composer.history.entries()
    }

    pub(super) fn normalized_cwd(&self) -> Option<String> {
        self.session
            .cwd
            .as_deref()
            .map(SessionStore::normalize_working_dir)
    }

    pub(super) fn reload_prompt_history(&mut self) {
        let Some(store) = self.session.history_store.as_ref() else {
            return;
        };
        let cfg = self.tui_config.input.history;
        if !cfg.enabled || cfg.max_entries == 0 {
            self.composer.history.clear();
            return;
        }
        let Some(cwd) = self.normalized_cwd() else {
            return;
        };
        let loaded = store.load_project(&cwd, cfg.max_entries);
        self.composer.history.replace_entries(loaded);
    }

    /// Replaces the input buffer, moves the cursor to the end, clears history browsing and
    /// active triggers, and prunes unreferenced inline token entries.
    pub fn set_input(&mut self, text: String) {
        self.composer.set_input(text);
    }

    pub(crate) fn load_composer_blocks(&mut self, blocks: Vec<ContentBlock>) {
        self.composer.load_blocks(blocks, &self.tui_config.glyphs);
    }

    pub(crate) fn inline_token_spans(&self) -> Vec<InlineTokenSpan> {
        self.composer.inline_token_spans()
    }

    #[must_use]
    pub const fn attachment_max_bytes(&self) -> usize {
        self.composer.attachment_max_bytes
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

    pub fn set_mouse_capture(&mut self, enabled: bool) {
        self.tui_config.input.mouse.capture = enabled;
        if !enabled {
            self.last_click = None;
            self.mouse_gesture = MouseGesture::Idle;
        }
    }

    pub const fn status(&self) -> &AppStatus {
        self.activity.status()
    }

    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub(super) fn set_fullscreen(&mut self, mode: FullscreenMode) {
        self.fullscreen_notice = None;
        self.mouse_gesture = MouseGesture::Idle;
        self.fullscreen = Some(mode);
    }

    pub(super) fn take_fullscreen(&mut self) -> Option<FullscreenMode> {
        self.fullscreen_notice = None;
        self.mouse_gesture = MouseGesture::Idle;
        let previous = self.fullscreen.take();
        if matches!(previous, Some(FullscreenMode::Resume(_))) {
            self.refresh_recent_sessions();
        }
        if previous.is_some() && self.overlay.is_none() && self.active_permission.is_none() {
            self.promote_next_permission();
        }
        previous
    }

    pub const fn is_busy(&self) -> bool {
        self.activity.is_busy()
    }

    pub fn set_active_steering(&mut self, steering: Option<SteeringSender>) {
        self.activity.set_active_steering(steering);
    }

    pub fn set_active_detach(&mut self, detach: Option<DetachHandle>) {
        self.active_detach = detach;
        if self.active_detach.is_none() {
            if let Some(pending) = &mut self.pending_chord {
                pending.is_detach_confirm = false;
            }
            let now = self.task_clock_now();
            _ = self.clear_pending_detach_notice_at(now);
        }
    }

    #[must_use]
    pub fn can_detach_running_task(&self) -> bool {
        self.active_detach
            .as_ref()
            .is_some_and(DetachHandle::can_detach)
    }

    #[must_use]
    pub fn is_detach_confirm_pending(&self) -> bool {
        self.pending_chord
            .as_ref()
            .is_some_and(|pending| pending.is_detach_confirm)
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
                        status: ToolCallStatus::Running(_),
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
            || self
                .side_chat
                .as_ref()
                .is_some_and(SideChatState::is_streaming)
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
            || self
                .fullscreen
                .as_ref()
                .is_some_and(FullscreenMode::is_rewind_active)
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
        self.statusline.cached.lines()
    }

    #[must_use]
    pub(crate) fn statusline_regions(&self) -> &[StatuslineHitRegion] {
        self.statusline.cached.regions()
    }

    #[must_use]
    pub(crate) const fn statusline_output(&self) -> &RenderedStatusline {
        &self.statusline.cached
    }

    pub fn set_statusline_lines(&mut self, lines: Vec<Line<'static>>) {
        self.set_statusline_output(RenderedStatusline::from_lines(lines));
    }

    pub(crate) fn set_statusline_output(&mut self, rendered: RenderedStatusline) {
        self.statusline.cached = rendered;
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
}

pub(crate) fn first_line_compact(text: &str) -> Option<String> {
    let first_line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(first_line.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests;
