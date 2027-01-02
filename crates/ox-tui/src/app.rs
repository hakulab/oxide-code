//! Pure Elm / TEA-style state machine for the terminal UI.

mod agents_pane;
mod diff_pane;
mod dispatch;
mod dock;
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
mod session_view;
mod side_chat;
mod state;
mod tasks;
mod theme_picker;
mod types;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::mem;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use ox_core::agent::{DetachHandle, SteeringMessage, SteeringSender};
use ox_core::catalog::{ModelCatalog, ModelPricing};
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::context::AgentContextMetadata;
use ox_core::doctor::DoctorRunner;
use ox_core::mailbox::{AgentMailbox, PeerSessionHandle};
use ox_core::message::{ContentBlock, Message, MessageDisplay, Role};
use ox_core::permissions::{
    AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE, SessionMode, SessionPermissionCache,
};
use ox_core::session::{SessionArchiveFilter, SessionRecord, SessionStore};
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle};
use ox_protocol::tui::TranscriptViewMode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use tokio::sync::{Notify, mpsc};

pub use self::agents_pane::{AgentsPaneState, AgentsRow, AgentsRowKind, AgentsRowStatus};
pub use self::diff_pane::DiffPaneState;
pub(crate) use self::dispatch::MAX_PLUGIN_COMMAND_RECURSION_DEPTH;
pub use self::dock::{DockSlot, DockSlotState, DockState, PaneKind};
use self::doctor_inspector::DoctorInspectorState;
#[cfg(test)]
pub(crate) use self::entry_viewer::entry_viewer_copy_text;
pub(crate) use self::events::current_turn_running_tools;
use self::events::user_message_to_transcript_entry;
pub use self::resume::ResumeRow;
pub(crate) use self::resume::with_session_store;
use self::session_view::SessionViews;
pub use self::session_view::{SessionTarget, SessionViewState};
pub use self::side_chat::SideChatState;
pub(crate) use self::state::format_injected_shell_body;
use self::state::{
    AppEnvironment, DebugOpaque, ModeSelection, PermissionQueue, PluginRuntimeState,
    StatuslineState, ThemeState,
};
pub use self::state::{ExpandOverrides, ExpandState, ScrollState, TopScrollState, TrackedEntries};
use self::tasks::BackgroundTaskStripState;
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
    LocalNotice, NormalFocus, PendingPluginUiRequest, PendingSubmit, PluginRestartStatus,
    PluginViewState, ResumePreviewTarget, ResumeState, RewindMode, RewindState, TaskId,
    TaskPreviewState, TaskState, ToolCallStatus, TranscriptEntry, UserMessage, UserMessagePart,
};
#[cfg(test)]
pub use self::types::{
    CODE_BLOCK_COPIED_TTL, DETACH_CONFIRM_WINDOW, PERMISSION_GUARD_WINDOW,
    PERMISSION_TYPING_RECENCY, QUIT_CONFIRM_WINDOW,
};
pub(crate) use self::types::{
    CachedEntryViewerLines, DaemonModelOption, EntryViewerCacheKey, LiveSessionBadge,
    NoticeSurface, PendingCompact, PluginLoadKind, ViewerLinesCache,
};
use crate::hints::{ActiveHint, HintEngine, HintStore};
use crate::input::command::{CommandRegistry, DaemonCommandSpec};
use crate::input::history::HistoryStore;
use crate::input::inspector::InspectorStatus;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::Overlay;
#[cfg(test)]
use crate::input::overlay::OverlayOutcome;
use crate::input::tokens::InlineTokenSpan;
use crate::input::trigger::ActiveTrigger;
use crate::notices::{Notice, NoticeCenter, NoticeSeverity};
use crate::permissions::PermissionRequestReceiver;
use crate::render::hit_map::HitMap;
use crate::render::markdown::MarkdownCache;
use crate::render::selection::SelectionRange;
use crate::render::statusline::{
    RenderedStatusline, StatusLineConfig, StatusLineInput, StatuslineHitRegion,
};
use crate::render::transcript_cache::TranscriptRenderCache;
use crate::render::ui::{DockLayout, compute_dock_layout};
use crate::runner::AuthLoginExecutor;
use crate::style::config::TuiConfig;
use crate::style::theme::Theme;
use crate::ui_state::{UiStateLoadOutcome, UiStateStore};

pub(crate) const MODEL_SWITCH_NOTICE_KEY: &str = "session.model";
pub(crate) const PROFILE_SWITCH_NOTICE_KEY: &str = "session.profile";
pub(crate) const PROFILE_SWITCH_BUSY_MESSAGE: &str = "Cannot switch profile while a turn is active";
pub(crate) const PROFILE_SWITCH_DAEMON_UNAVAILABLE_MESSAGE: &str =
    "Profile switching is unavailable in daemon mode";
pub(crate) const PROFILE_SWITCH_UNAVAILABLE_MESSAGE: &str =
    "Profile switching is unavailable in this session";
pub(crate) const EFFORT_SWITCH_NOTICE_KEY: &str = "session.effort";
pub(crate) const CONCURRENCY_SWITCH_NOTICE_KEY: &str = "session.concurrency";
pub(crate) const AUTH_LOGIN_NOTICE_KEY: &str = "auth.login";
pub(crate) const MODEL_NOTICE_TTL: Duration = Duration::from_secs(4);
const SESSION_SWITCH_NOTICE_TTL: Duration = Duration::from_secs(8);
const SESSION_MODE_NOTICE_KEY: &str = "session.mode";
pub(crate) const SESSION_ARCHIVE_NOTICE_KEY: &str = "session.archive";
pub(crate) const ARCHIVED_ANCESTOR_UNARCHIVE_WARN: &str =
    "Cannot unarchive while an ancestor session is archived. Unarchive the ancestor first.";
const YOLO_MODE_NOTICE_KEY: &str = "session.mode.yolo";
pub(crate) const BUSY_COMMAND_NOTICE_KEY: &str = "command.busy";
pub(crate) const NO_PLUGIN_VIEW_NOTICE: &str =
    "No plugin view is open. Run a plugin command such as /stats first.";
const COMPACT_QUEUED_NOTICE_KEY: &str = "compact.queued";
const MAX_RECENT_SESSIONS: usize = 3;

static BUILTIN_CATALOG: LazyLock<ModelCatalog> = LazyLock::new(ModelCatalog::builtin);

pub(crate) fn builtin_catalog() -> &'static ModelCatalog {
    &BUILTIN_CATALOG
}

#[derive(Debug)]
pub struct App {
    sessions: SessionViews,
    env: AppEnvironment,
    statusline: StatuslineState,
    theme_state: ThemeState,
    tui_config: Box<TuiConfig>,
    keymap: Keymap,
    pending_chord: Option<PendingChord>,
    pending_quit: Option<PendingQuit>,
    pending_actions: VecDeque<AppAction>,
    commands: CommandRegistry,
    overlay: Option<ActiveOverlay>,
    fullscreen: Option<FullscreenMode>,
    fullscreen_notice: Option<FullscreenNotice>,
    copied_code_block: Option<CopiedCodeBlock>,
    side_chat: Option<SideChatState>,
    diff_pane: DiffPaneState,
    agents_pane: AgentsPaneState,
    resume: Option<ResumeState>,
    plugin_view: Option<PluginViewState>,
    dock: DockState,
    normal_focus: NormalFocus,
    last_frame_area: Cell<Rect>,
    last_dock_layout: Cell<Option<DockLayout>>,
    plugin_view_generation: u64,
    #[cfg(test)]
    last_overlay_outcome: Option<OverlayOutcome>,
    tasks: BackgroundTaskStripState,
    pending_evicted_subagents: HashSet<String>,
    notices: NoticeCenter,
    hint_engine: HintEngine,
    plugins: PluginRuntimeState,
    team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    model_resolver: Option<DebugOpaque<ConfigModelResolver>>,
    doctor_runner: Option<DebugOpaque<dyn DoctorRunner>>,
    doctor: DoctorInspectorState,
    auth_login_executor: Option<DebugOpaque<dyn AuthLoginExecutor>>,
    auth_login_plugin: Option<String>,
    permissions: PermissionQueue,
    mailbox: Option<Arc<AgentMailbox>>,
    mailbox_notify: Option<Arc<Notify>>,
    root_busy: Arc<AtomicBool>,
    team: Option<DebugOpaque<TeamHandle>>,
    peer_handle: Option<Box<PeerSessionHandle>>,
    hit_map: RefCell<HitMap>,
    screen_snapshot: RefCell<Buffer>,
    mouse_gesture: MouseGesture,
    last_click: Option<LastClick>,
    daemon_mode: bool,
    daemon_model_options: Vec<DaemonModelOption>,
    should_quit: bool,
}

impl App {
    pub fn new(model: impl Into<String>) -> Self {
        let tui_config = Box::new(TuiConfig::default());
        let hint_engine = HintEngine::with_triggers(tui_config.hints, tui_config.input.triggers);
        let dock = DockState::from_layout_config(&tui_config.layout);
        Self {
            sessions: SessionViews::new(model.into()),
            env: AppEnvironment::default(),
            statusline: StatuslineState::default(),
            theme_state: ThemeState::default(),
            tui_config,
            keymap: Keymap::default(),
            pending_chord: None,
            pending_quit: None,
            pending_actions: VecDeque::new(),
            commands: CommandRegistry::with_builtins(),
            overlay: None,
            fullscreen: None,
            fullscreen_notice: None,
            copied_code_block: None,
            side_chat: None,
            diff_pane: DiffPaneState::default(),
            agents_pane: AgentsPaneState::default(),
            resume: None,
            plugin_view: None,
            dock,
            normal_focus: NormalFocus::Primary,
            last_frame_area: Cell::new(Rect::ZERO),
            last_dock_layout: Cell::new(None),
            plugin_view_generation: 0,
            #[cfg(test)]
            last_overlay_outcome: None,
            tasks: BackgroundTaskStripState::default(),
            pending_evicted_subagents: HashSet::new(),
            notices: NoticeCenter::new(),
            hint_engine,
            plugins: PluginRuntimeState::default(),
            team_event_rx: None,
            model_resolver: None,
            doctor_runner: None,
            doctor: DoctorInspectorState::default(),
            auth_login_executor: None,
            auth_login_plugin: None,
            permissions: PermissionQueue::default(),
            mailbox: None,
            mailbox_notify: None,
            root_busy: Arc::new(AtomicBool::new(false)),
            team: None,
            peer_handle: None,
            hit_map: RefCell::new(HitMap::default()),
            screen_snapshot: RefCell::new(Buffer::empty(Rect::ZERO)),
            mouse_gesture: MouseGesture::Idle,
            last_click: None,
            daemon_mode: false,
            daemon_model_options: Vec::new(),
            should_quit: false,
        }
    }

    #[must_use]
    pub const fn with_daemon_mode(mut self, enabled: bool) -> Self {
        self.daemon_mode = enabled;
        self
    }

    pub const fn set_daemon_mode(&mut self, enabled: bool) {
        self.daemon_mode = enabled;
    }

    #[must_use]
    pub const fn is_daemon_mode(&self) -> bool {
        self.daemon_mode
    }

    pub(crate) fn set_daemon_model_options(&mut self, options: Vec<DaemonModelOption>) {
        self.daemon_model_options = options;
    }

    #[must_use]
    pub(crate) fn daemon_model_options(&self) -> &[DaemonModelOption] {
        &self.daemon_model_options
    }

    #[must_use]
    pub const fn is_auth_logging_in(&self) -> bool {
        self.auth_login_plugin.is_some()
    }

    pub(crate) fn begin_auth_login(&mut self, plugin_name: String) {
        self.auth_login_plugin = Some(plugin_name);
    }

    pub(crate) fn finish_auth_login(&mut self) {
        self.remove_notice(AUTH_LOGIN_NOTICE_KEY);
        if let Some(plugin_name) = self.auth_login_plugin.take() {
            let challenge_key = plugins::plugin_notice_key(
                &plugin_name,
                ox_core::plugin::AUTH_CHALLENGE_NOTICE_KEY,
            );
            self.remove_notice(&challenge_key);
        }
    }

    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.sessions.active_mut().set_read_only(read_only);
        self
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.sessions.active_mut().set_read_only(read_only);
    }

    /// Clears the root session's busy status (used after daemon replay finishes for an idle
    /// session so replayed assistant chunks do not leave the status bar stuck in `Streaming`).
    pub fn clear_busy_status(&mut self) {
        self.sessions.root_mut().activity.clear_busy();
    }

    /// Clears the root session transcript before applying snapshot replay frames from
    /// `daemon/attach` (`replayed_from == "snapshot"`) so replayed messages are never duplicated.
    pub fn reset_transcript_for_snapshot(&mut self) {
        let session = self.sessions.root_mut();
        session.transcript.clear();
        session.activity.clear_daemon_pending_steering();
        session.reset_composer_attachment_counters();
    }

    /// Appends a replayed or peer-submitted user content chunk to the root session transcript
    /// without modifying composer state or transitioning to busy.
    pub fn append_replayed_user_chunk(
        &mut self,
        block: ContentBlock,
        display: Option<MessageDisplay>,
        append: bool,
    ) {
        let session = self.sessions.root_mut();
        let can_coalesce = append
            && matches!(
                session.transcript.entries.last(),
                Some(TranscriptEntry::User(_) | TranscriptEntry::BackgroundNotification { .. })
            )
            && session
                .transcript
                .messages
                .last()
                .is_some_and(|msg| msg.role == Role::User);
        if can_coalesce {
            let start_att_idx = session
                .transcript
                .attachment_count_before(session.transcript.entries.len().saturating_sub(1))
                + 1;
            if let Some(last_msg) = session.transcript.messages.last_mut() {
                last_msg.content.push(block);
                let entry = user_message_to_transcript_entry(last_msg, start_att_idx);
                _ = session.transcript.entries.mutate_last_if(|last_entry| {
                    *last_entry = entry.clone();
                    true
                });
                session.sync_min_composer_attachment_counter();
                return;
            }
        }
        let mut message = Message::user_blocks(vec![block]);
        if let Some(display) = display {
            message = message.with_display(display);
        }
        let start_att_idx = session.transcript.attachment_count() + 1;
        let entry = user_message_to_transcript_entry(&message, start_att_idx);
        session.transcript.messages.push(message);
        session.transcript.entries.push(entry);
        session.sync_min_composer_attachment_counter();
    }

    pub fn set_context_window(&mut self, window: Option<u64>) {
        self.sessions.root_mut().usage.context_window = window;
    }

    pub fn set_daemon_usage(&mut self, used_tokens: u64, cost_micros: Option<i64>) {
        let usage = &mut self.sessions.root_mut().usage;
        usage.latest_context_tokens = used_tokens;
        if let Some(cost) = cost_micros {
            usage.session_cost_micros = Some(cost);
        }
    }

    #[must_use]
    pub(crate) fn resolve_model_display_name(&self, raw: &str) -> String {
        if let Some(entry) = self
            .model_resolver
            .as_ref()
            .and_then(|resolver| resolver.0.catalog_model_for(Some(raw), raw))
        {
            return entry.display_name().to_owned();
        }
        if let Some(name) = self
            .daemon_model_options
            .iter()
            .find(|opt| opt.value == raw)
            .and_then(|opt| opt.display_name.as_deref())
            .filter(|name| !name.is_empty())
        {
            return name.to_owned();
        }
        if let Some(entry) = BUILTIN_CATALOG.get(raw) {
            return entry.display_name().to_owned();
        }
        raw.to_owned()
    }

    pub fn set_daemon_model(&mut self, model: String, display_name: Option<String>) {
        let resolved = display_name
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.resolve_model_display_name(&model));
        let meta = &mut self.sessions.root_mut().meta;
        meta.model.clone_from(&model);
        meta.active_model_key = Some(model);
        meta.model_display_name = Some(resolved);
    }

    #[must_use]
    pub const fn focused_target(&self) -> &SessionTarget {
        self.sessions.focused()
    }

    #[must_use]
    pub fn root_session(&self) -> &SessionViewState {
        self.sessions.root()
    }

    #[must_use]
    pub fn active_session(&self) -> &SessionViewState {
        self.sessions.active()
    }

    #[must_use]
    pub fn active_session_mut(&mut self) -> &mut SessionViewState {
        self.sessions.active_mut()
    }

    #[must_use]
    pub fn session(&self, target: &SessionTarget) -> Option<&SessionViewState> {
        self.sessions.get(target)
    }

    #[cfg(test)]
    pub(crate) fn ensure_session(
        &mut self,
        target: SessionTarget,
        state: SessionViewState,
    ) -> &mut SessionViewState {
        self.sessions.ensure(target, state)
    }

    /// Inserts or replaces a non-root session view, denying any pending permissions for a replaced
    /// target. Replacing [`SessionTarget::Root`] is rejected and returns `None`.
    pub fn insert_session(
        &mut self,
        target: SessionTarget,
        state: SessionViewState,
    ) -> Option<SessionViewState> {
        if matches!(target, SessionTarget::Root) {
            return None;
        }
        if self.sessions.contains(&target) {
            self.cancel_pending_permissions_for(&target);
        }
        self.sessions.insert(target, state)
    }

    /// Removes a non-root session view after denying its pending permissions.
    /// [`SessionTarget::Root`] can never be removed.
    pub fn remove_session(&mut self, target: &SessionTarget) -> Option<SessionViewState> {
        if matches!(target, SessionTarget::Root) || !self.sessions.contains(target) {
            return None;
        }
        self.cancel_pending_permissions_for(target);
        if self.sessions.focused() == target {
            _ = self.focus_session(SessionTarget::Root);
        }
        self.sessions.remove(target)
    }

    /// Focuses `target` if it exists in the session map, returning `false` otherwise.
    pub fn focus_session(&mut self, target: SessionTarget) -> bool {
        if !self.sessions.contains(&target) {
            return false;
        }
        if self.sessions.focused() == &target {
            self.sessions.active_mut().clear_unread();
            return true;
        }
        self.park_active_permission_for_focus_switch();
        let now = self.task_clock_now();
        self.clear_pending_chord_at(now);
        _ = self.sessions.set_focused(target);
        self.sessions.active_mut().clear_unread();
        if matches!(
            self.fullscreen,
            Some(FullscreenMode::Rewind(_) | FullscreenMode::EntryViewer(_))
        ) {
            self.close_fullscreen();
        }
        self.sync_live_overlay();
        if self.overlay.is_none() && self.permissions.active.is_none() {
            self.promote_next_permission();
        }
        self.sweep_orphaned_subagent_sessions();
        true
    }

    #[must_use]
    pub fn with_model_display_name(mut self, name: impl Into<String>) -> Self {
        self.active_session_mut().meta.model_display_name = Some(name.into());
        self
    }

    #[must_use]
    pub fn with_active_model_key(mut self, key: impl Into<String>) -> Self {
        self.active_session_mut().meta.active_model_key = Some(key.into());
        self
    }

    #[must_use]
    pub fn with_active_profile(mut self, name: impl Into<String>) -> Self {
        self.active_session_mut().meta.active_profile = Some(name.into());
        self
    }

    #[must_use]
    pub fn with_model_resolver(mut self, resolver: Arc<ConfigModelResolver>) -> Self {
        self.model_resolver = Some(DebugOpaque(resolver));
        self
    }

    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.active_session_mut().meta.provider = Some(provider.into());
        self
    }

    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.active_session_mut().meta.session_id = Some(session_id.into());
        if self.env.session_store.is_some() {
            self.refresh_recent_sessions();
        }
        self
    }

    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.active_session_mut().meta.cwd = Some(cwd.into());
        self.reload_prompt_history();
        if self.env.session_store.is_some() {
            self.refresh_recent_sessions();
        }
        self
    }

    #[must_use]
    pub const fn with_sandbox_enabled(mut self, enabled: bool) -> Self {
        self.env.sandbox_enabled = enabled;
        self
    }

    #[must_use]
    pub const fn sandbox_enabled(&self) -> bool {
        self.env.sandbox_enabled
    }

    #[must_use]
    pub const fn with_keyboard_enhancement(mut self, enabled: bool) -> Self {
        self.env.keyboard_enhancement = enabled;
        self
    }

    #[must_use]
    pub const fn keyboard_enhancement(&self) -> bool {
        self.env.keyboard_enhancement
    }

    pub const fn set_keyboard_enhancement(&mut self, enabled: bool) {
        self.env.keyboard_enhancement = enabled;
    }

    #[must_use]
    pub fn with_recent_sessions(mut self, mut sessions: Vec<SessionRecord>) -> Self {
        sessions.truncate(MAX_RECENT_SESSIONS);
        self.env.recent_sessions = sessions;
        self
    }

    #[must_use]
    pub fn recent_sessions(&self) -> &[SessionRecord] {
        &self.env.recent_sessions
    }

    #[must_use]
    pub fn with_app_version(mut self, version: impl Into<Cow<'static, str>>) -> Self {
        self.env.app_version = version.into();
        self
    }

    #[must_use]
    pub fn app_version(&self) -> &str {
        self.env.app_version.as_ref()
    }

    #[must_use]
    pub fn plugin_count(&self) -> usize {
        self.env
            .plugin_count_override
            .unwrap_or(self.env.plugins.len())
    }

    #[must_use]
    pub fn skill_count(&self) -> usize {
        self.commands
            .specs()
            .into_iter()
            .filter(|spec| spec.inline_trigger.is_some())
            .count()
    }

    /// Overrides the plugin count displayed in the welcome screen when the TUI client does not
    /// own live plugin processes directly, such as daemon-backed sessions and static previews.
    #[must_use]
    pub const fn with_plugin_count_override(mut self, count: usize) -> Self {
        self.env.plugin_count_override = Some(count);
        self
    }

    /// Updates or clears the plugin count override used by daemon-backed sessions and previews.
    pub const fn set_plugin_count_override(&mut self, count: Option<usize>) {
        self.env.plugin_count_override = count;
    }

    pub(crate) fn refresh_recent_sessions(&mut self) {
        let Some(store) = self.env.session_store.as_ref() else {
            self.env.recent_sessions.clear();
            return;
        };
        let meta = &self.sessions.active().meta;
        let cwd = meta.cwd.as_deref();
        let active_id = meta.session_id.as_deref();
        match with_session_store(store, |s| {
            s.list_root_sessions_page(
                cwd,
                None,
                MAX_RECENT_SESSIONS + 1,
                SessionArchiveFilter::Active,
            )
        }) {
            Ok(page) => {
                self.env.recent_sessions = page
                    .sessions
                    .into_iter()
                    .filter(|record| Some(record.id.as_str()) != active_id)
                    .take(MAX_RECENT_SESSIONS)
                    .collect();
            }
            Err(_) => {
                self.env.recent_sessions.clear();
            }
        }
    }

    #[must_use]
    pub const fn with_workspace_trust(mut self, trusted: bool) -> Self {
        self.env.workspace_trusted = Some(trusted);
        self
    }

    #[must_use]
    pub const fn workspace_trusted(&self) -> Option<bool> {
        self.env.workspace_trusted
    }

    #[must_use]
    pub fn with_session_mode(mut self, mode: SessionMode) -> Self {
        self.active_session_mut().meta.session_mode = mode;
        self
    }

    #[must_use]
    pub fn with_user_selected_session_mode(mut self) -> Self {
        self.mark_user_selected_session_mode();
        self
    }

    #[must_use]
    pub fn with_pending_auto_mode(mut self) -> Self {
        self.active_session_mut().meta.mode_selection = ModeSelection::PendingAuto;
        self
    }

    #[must_use]
    pub fn with_auto_mode_unavailable_notice(mut self) -> Self {
        self.notify_auto_mode_requires_classifier();
        self
    }

    #[must_use]
    pub fn with_permission_classifier(mut self, available: bool) -> Self {
        self.active_session_mut().meta.has_permission_classifier = available;
        self
    }

    #[must_use]
    pub fn has_permission_classifier(&self) -> bool {
        self.sessions.root().meta.has_permission_classifier
    }

    pub fn set_permission_classifier(&mut self, available: bool) {
        self.sessions.root_mut().meta.has_permission_classifier = available;
    }

    #[must_use]
    pub fn user_selected_session_mode(&self) -> bool {
        matches!(
            self.active_session().meta.mode_selection,
            ModeSelection::Selected
        )
    }

    pub(crate) fn take_pending_auto_mode(&mut self) -> bool {
        let meta = &mut self.active_session_mut().meta;
        if matches!(meta.mode_selection, ModeSelection::PendingAuto) {
            meta.mode_selection = ModeSelection::Default;
            true
        } else {
            false
        }
    }

    pub(super) fn mark_user_selected_session_mode(&mut self) {
        self.active_session_mut().meta.mode_selection = ModeSelection::Selected;
    }

    #[must_use]
    pub fn session_mode(&self) -> SessionMode {
        self.active_session().meta.session_mode
    }

    /// Returns the mode to display in header / composer badges, suppressing the transient default
    /// `Manual` state during initial startup plugin loading unless the user explicitly selected it.
    #[must_use]
    pub(crate) fn visible_session_mode(&self) -> Option<SessionMode> {
        let mode = self.active_session().meta.session_mode;
        if matches!(mode, SessionMode::Manual)
            && matches!(self.plugins.load_kind, Some(PluginLoadKind::Startup))
            && !self.user_selected_session_mode()
        {
            None
        } else {
            Some(mode)
        }
    }

    /// Updates the root [`SessionMode`] without emitting a session-only switch notice.
    pub fn set_session_mode_silent(&mut self, mode: SessionMode) {
        self.sessions.root_mut().meta.session_mode = mode;
        if mode != SessionMode::Yolo {
            self.remove_notice(YOLO_MODE_NOTICE_KEY);
        }
        self.sync_live_overlay();
    }

    /// Queues a `NoticeBar` warning explaining that `Auto` mode needs a permission classifier.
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
        self.active_session_mut().meta.session_mode = mode;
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
                NoticeSeverity::Danger,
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
    /// session only, optionally showing the `config.toml` key / value to persist it.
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
                format!(r#"{summary} (session only, set {config_key} = "{value}" in config.toml)"#)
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
        self.env.session_store = Some(store);
        self.refresh_recent_sessions();
        self
    }

    #[must_use]
    pub fn with_hint_store(mut self, store: HintStore) -> Self {
        self.hint_engine.load_from_store(&store);
        self.env.hint_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_history_store(mut self, store: HistoryStore) -> Self {
        self.env.history_store = Some(store);
        self.reload_prompt_history();
        self
    }

    #[must_use]
    pub fn with_ui_state_store(mut self, store: UiStateStore) -> Self {
        match store.load() {
            UiStateLoadOutcome::Absent => {
                self.dock = DockState::from_layout_config(&self.tui_config.layout);
            }
            UiStateLoadOutcome::Loaded(persisted) => {
                self.dock =
                    DockState::from_config_and_persisted(&self.tui_config.layout, &persisted);
            }
            UiStateLoadOutcome::Fallback { reason } => {
                self.dock = DockState::from_layout_config(&self.tui_config.layout);
                self.push_notice(
                    "ui_state.fallback",
                    NoticeSeverity::Warn,
                    format!("Ignoring invalid ui-state.toml ({reason}). Using layout defaults."),
                );
            }
        }
        self.env.ui_state_store = Some(store);
        self
    }

    pub(crate) fn flush_ui_state(&mut self) {
        if !self.dock.dirty {
            return;
        }
        let persisted = self.dock.to_persisted();
        if let Some(store) = self.env.ui_state_store.as_mut() {
            store.save(&persisted);
        }
        self.dock.dirty = false;
    }

    #[must_use]
    pub fn with_doctor_runner(mut self, runner: Arc<dyn DoctorRunner>) -> Self {
        self.doctor_runner = Some(DebugOpaque(runner));
        self
    }

    #[must_use]
    pub fn with_auth_login_executor(mut self, executor: Arc<dyn AuthLoginExecutor>) -> Self {
        self.auth_login_executor = Some(DebugOpaque(executor));
        self
    }

    #[must_use]
    pub fn auth_login_executor(&self) -> Option<Arc<dyn AuthLoginExecutor>> {
        self.auth_login_executor
            .as_ref()
            .map(|slot| Arc::clone(&slot.0))
    }

    #[must_use]
    pub const fn with_startup_plugin_load(mut self, enabled: bool) -> Self {
        self.plugins.startup_load = enabled;
        self
    }

    #[must_use]
    pub const fn needs_startup_plugin_load(&self) -> bool {
        self.plugins.startup_load
    }

    pub(crate) const fn take_startup_plugin_load(&mut self) -> bool {
        let pending = self.plugins.startup_load;
        self.plugins.startup_load = false;
        pending
    }

    pub fn take_doctor_runner(&mut self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.take().map(|slot| slot.0)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn pending_compact(&self) -> Option<&PendingCompact> {
        self.active_session().pending_compact.as_ref()
    }

    pub(crate) fn queue_pending_compact(&mut self, focus: Option<String>) {
        let already_queued = self.active_session().pending_compact.is_some();
        let prefix = self.command_prefix();
        self.active_session_mut().pending_compact = Some(PendingCompact { focus });
        let message = if already_queued {
            format!("Updated queued {prefix}compact for after the current turn.")
        } else {
            format!("Queued {prefix}compact for after the current turn.")
        };
        self.upsert_notice(
            Notice::new(COMPACT_QUEUED_NOTICE_KEY, NoticeSeverity::Info, message)
                .with_action_hint("Esc to cancel"),
        );
    }

    pub(crate) fn take_pending_compact(&mut self) -> Option<PendingCompact> {
        let pending = self.sessions.root_mut().pending_compact.take()?;
        self.remove_notice(COMPACT_QUEUED_NOTICE_KEY);
        Some(pending)
    }

    pub(crate) fn cancel_pending_compact(&mut self) -> bool {
        self.take_pending_compact().is_some()
    }

    pub(crate) fn clear_pending_compact(&mut self) {
        _ = self.take_pending_compact();
    }

    pub(crate) fn reset_usage_context(&mut self) {
        self.active_session_mut().usage.reset_context();
    }

    #[must_use]
    pub fn with_permission_receiver(mut self, rx: PermissionRequestReceiver) -> Self {
        self.permissions.rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_permission_cache(mut self, cache: Arc<SessionPermissionCache>) -> Self {
        self.sessions
            .get_mut(&SessionTarget::Root)
            .expect("root session exists")
            .permission_cache = cache;
        self
    }

    pub fn clear_permission_cache(&self) {
        self.active_session().permission_cache.clear();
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
    pub fn root_busy_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.root_busy)
    }

    pub(crate) fn set_root_busy(&self, busy: bool) {
        self.root_busy.store(busy, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn set_daemon_commands(&mut self, commands: Vec<DaemonCommandSpec>) {
        _ = self.commands.replace_daemon_commands(commands);
    }

    pub(crate) fn clear_daemon_commands(&mut self) {
        self.commands.clear_daemon_commands();
    }

    #[must_use]
    pub fn with_team(mut self, team: Arc<TeamHandle>) -> Self {
        self.team = Some(DebugOpaque(team));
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
        self.theme_state.theme = theme;
        self
    }

    #[must_use]
    pub fn with_theme_name(mut self, name: impl Into<String>) -> Self {
        self.theme_state.active_name = name.into();
        self
    }

    #[must_use]
    pub fn with_themes_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.theme_state.dir = dir;
        self
    }

    #[must_use]
    pub const fn with_themes_dir_config_local(mut self, is_config_local: bool) -> Self {
        self.theme_state.dir_is_config_local = is_config_local;
        self
    }

    pub(super) fn apply_tui_config(&mut self, tui_config: TuiConfig) {
        self.hint_engine.set_config(tui_config.hints);
        self.hint_engine
            .set_triggers_and_keymap(tui_config.input.triggers, &self.keymap);
        *self.tui_config = tui_config;
    }

    #[must_use]
    pub fn with_tui_config(mut self, tui_config: TuiConfig) -> Self {
        let transcript_view = tui_config.transcript_view;
        self.apply_tui_config(tui_config);
        if !self.dock.has_any_tabs() && !self.dock.has_persisted_override() {
            self.dock = DockState::from_layout_config(&self.tui_config.layout);
        }
        self.active_session_mut()
            .transcript
            .expand
            .set_view(transcript_view);
        self.reload_prompt_history();
        self
    }

    #[must_use]
    pub fn with_tui_layers(mut self, preset: Option<toml::Table>, user_tui: toml::Table) -> Self {
        self.theme_state.tui_layers = Some(TuiOverrideLayers { preset, user_tui });
        self
    }

    #[must_use]
    pub fn with_keymap(mut self, keymap: Keymap) -> Self {
        self.hint_engine
            .set_triggers_and_keymap(self.tui_config.input.triggers, &keymap);
        self.keymap = keymap;
        self
    }

    #[must_use]
    pub fn with_context_window(mut self, window: u64) -> Self {
        self.active_session_mut().usage.context_window = Some(window);
        self
    }

    #[must_use]
    pub fn with_model_pricing(mut self, pricing: ModelPricing) -> Self {
        self.active_session_mut().usage.model_pricing = Some(pricing);
        self
    }

    #[must_use]
    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.active_session_mut().meta.reasoning_effort = Some(effort);
        self
    }

    #[must_use]
    pub fn with_max_parallel_tool_calls(mut self, limit: Option<usize>) -> Self {
        self.active_session_mut().meta.max_parallel_tool_calls = limit.map(|n| n.max(1));
        self
    }

    pub fn set_context_metadata(&mut self, metadata: AgentContextMetadata) {
        if self.sessions.root().usage.context_metadata != metadata {
            self.sessions.root_mut().usage.context_metadata = metadata;
            self.sync_live_overlay();
        }
    }

    #[must_use]
    pub fn with_statusline(mut self, statusline: StatusLineConfig) -> Self {
        self.statusline.config = statusline;
        self
    }

    #[must_use]
    pub fn with_attachment_max_bytes(mut self, max_bytes: usize) -> Self {
        self.active_session_mut().composer.attachment_max_bytes = max_bytes;
        self
    }

    #[must_use]
    pub fn with_clear_keep_turns(mut self, turns: usize) -> Self {
        self.active_session_mut().transcript.clear_keep_turns = turns;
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
        &self.active_session().meta.model
    }

    /// Returns the display name if set, falling back to [`Self::model`].
    pub fn model_display_name(&self) -> &str {
        let meta = &self.active_session().meta;
        meta.model_display_name.as_deref().unwrap_or(&meta.model)
    }

    pub fn provider(&self) -> Option<&str> {
        self.active_session().meta.provider.as_deref()
    }

    pub fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.active_session().meta.reasoning_effort
    }

    #[must_use]
    pub fn max_parallel_tool_calls(&self) -> Option<usize> {
        self.active_session().meta.max_parallel_tool_calls
    }

    #[must_use]
    pub fn active_model_key(&self) -> Option<&str> {
        self.active_session().meta.active_model_key.as_deref()
    }

    #[must_use]
    pub fn active_profile(&self) -> Option<&str> {
        self.active_session().meta.active_profile.as_deref()
    }

    pub fn set_active_profile(&mut self, name: Option<String>) {
        self.active_session_mut().meta.active_profile = name;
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
        let session = self.active_session_mut();
        session.meta.model.clone_from(&target.model);
        session.meta.active_model_key = active_model_key;
        session
            .meta
            .model_display_name
            .clone_from(&target.display_name);
        session.meta.provider.clone_from(&target.provider);
        session.meta.reasoning_effort = target.reasoning_effort;
        session.usage.context_window = target.context_window;
        session.usage.model_pricing = target.pricing;
        self.sync_live_overlay();
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.sessions.root_mut().meta.reasoning_effort = effort;
        self.sync_live_overlay();
    }

    pub fn set_max_parallel_tool_calls(&mut self, limit: Option<usize>) {
        self.sessions.root_mut().meta.max_parallel_tool_calls = limit.map(|n| n.max(1));
    }

    pub fn session_id(&self) -> Option<&str> {
        self.active_session().meta.session_id.as_deref()
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.sessions.root_mut().meta.session_id = Some(session_id.into());
    }

    pub fn root_session_id(&self) -> Option<&str> {
        self.sessions.root().meta.session_id.as_deref()
    }

    pub fn root_model(&self) -> &str {
        &self.sessions.root().meta.model
    }

    pub fn root_cwd(&self) -> Option<&str> {
        self.sessions.root().meta.cwd.as_deref()
    }

    pub fn root_messages(&self) -> &[Message] {
        &self.sessions.root().transcript.messages
    }

    pub fn root_is_busy(&self) -> bool {
        self.sessions.root().activity.is_busy()
    }

    pub fn root_turn_started_at(&self) -> Option<Instant> {
        self.sessions.root().activity.turn_started_at()
    }

    pub fn clear_session_id(&mut self) {
        self.active_session_mut().meta.session_id = None;
    }

    pub fn cwd(&self) -> Option<&str> {
        self.active_session().meta.cwd.as_deref()
    }

    pub fn session_store(&self) -> Option<&Arc<Mutex<SessionStore>>> {
        self.env.session_store.as_ref()
    }

    pub fn set_session_store(&mut self, store: Arc<Mutex<SessionStore>>) {
        self.env.session_store = Some(store);
        self.refresh_recent_sessions();
    }

    pub fn take_permission_receiver(&mut self) -> Option<PermissionRequestReceiver> {
        self.permissions.rx.take()
    }
}

impl App {
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.active_session().transcript.entries
    }

    pub fn visible_entries(&self) -> &[TranscriptEntry] {
        self.active_session().transcript.visible_entries()
    }

    pub fn hidden_turns(&self) -> usize {
        self.active_session().transcript.hidden_turns()
    }

    #[must_use]
    pub(crate) fn transcript_attachment_count(&self) -> usize {
        self.active_session().transcript.attachment_count()
    }

    pub fn clear_keep_turns(&self) -> usize {
        self.active_session().transcript.clear_keep_turns
    }

    pub fn messages(&self) -> &[Message] {
        &self.active_session().transcript.messages
    }

    #[must_use]
    pub const fn dock(&self) -> &DockState {
        &self.dock
    }

    pub(crate) fn record_dock_layout(&self, frame_area: Rect, layout: DockLayout) {
        self.last_frame_area.set(frame_area);
        self.last_dock_layout.set(Some(layout));
    }

    #[must_use]
    pub fn is_dragging_divider(&self, slot: DockSlot) -> bool {
        matches!(
            self.mouse_gesture,
            MouseGesture::DraggingDivider { slot: active, .. } if active == slot
        )
    }

    #[must_use]
    pub fn focus_target(&self) -> FocusTarget {
        if self.fullscreen.is_some() {
            FocusTarget::Fullscreen
        } else if self.overlay.is_some() {
            FocusTarget::Overlay
        } else {
            let agents_docked = self
                .last_dock_layout
                .get()
                .is_some_and(|l| l.agents_docked_visible);
            let normal = match self.normal_focus {
                NormalFocus::Dock(slot) if self.is_dock_slot_focusable(slot) => {
                    NormalFocus::Dock(slot)
                }
                NormalFocus::TaskStrip if !agents_docked && !self.tasks.records().is_empty() => {
                    NormalFocus::TaskStrip
                }
                NormalFocus::Primary | NormalFocus::Dock(_) | NormalFocus::TaskStrip => {
                    NormalFocus::Primary
                }
            };
            FocusTarget::Normal(normal)
        }
    }

    fn is_dock_slot_focusable(&self, slot: DockSlot) -> bool {
        let s = self.dock.slot(slot);
        if !s.is_renderable() {
            return false;
        }
        let frame_area = self.last_frame_area.get();
        if frame_area.width > 0 && frame_area.height > 0 {
            let layout = compute_dock_layout(
                frame_area,
                &self.dock,
                NormalFocus::Dock(slot),
                &self.tui_config.layout,
            );
            if !layout.is_slot_visible(slot) {
                return false;
            }
        }
        match s.active {
            Some(PaneKind::SideChat) => self.side_chat.is_some(),
            Some(PaneKind::Sessions) => self.resume.is_some(),
            Some(PaneKind::PluginView) => self.plugin_view.is_some(),
            Some(PaneKind::Agents | PaneKind::Diff) => true,
            None => false,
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
        self.set_normal_focus(NormalFocus::Primary);
    }

    /// Cycles normal focus across `[Dock(Left), Primary, Dock(Right), Dock(Bottom)]` filtered to
    /// currently visible panes.
    pub fn cycle_focus(&mut self, forward: bool) {
        let ring = [
            NormalFocus::Dock(DockSlot::Left),
            NormalFocus::Primary,
            NormalFocus::Dock(DockSlot::Right),
            NormalFocus::Dock(DockSlot::Bottom),
        ];
        let layout = self.last_dock_layout.get();
        let visible: Vec<NormalFocus> = ring
            .into_iter()
            .filter(|&target| match target {
                NormalFocus::Primary => true,
                NormalFocus::Dock(slot) => {
                    self.is_dock_slot_focusable(slot)
                        && layout.is_none_or(|l| l.is_slot_visible(slot))
                }
                NormalFocus::TaskStrip => false,
            })
            .collect();
        if visible.len() <= 1 {
            return;
        }
        let current = match self.focus_target() {
            FocusTarget::Normal(NormalFocus::TaskStrip) => NormalFocus::Primary,
            FocusTarget::Normal(other) => other,
            FocusTarget::Fullscreen | FocusTarget::Overlay => return,
        };
        let pos = visible.iter().position(|&t| t == current).unwrap_or(0);
        let next = if forward {
            (pos + 1) % visible.len()
        } else {
            (pos + visible.len() - 1) % visible.len()
        };
        self.set_normal_focus(visible[next]);
    }

    pub fn resize_active_dock(&mut self, delta: f32) -> bool {
        let target = match self.focus_target() {
            FocusTarget::Normal(NormalFocus::Dock(slot)) => Some(slot),
            FocusTarget::Normal(_) => self.dock.preferred_resize_slot(),
            FocusTarget::Fullscreen | FocusTarget::Overlay => None,
        };
        let Some(slot) = target else {
            return false;
        };
        if self.dock.adjust_ratio(slot, delta) {
            self.flush_ui_state();
            true
        } else {
            false
        }
    }

    pub fn reset_dock_layout(&mut self) {
        let cfg = self.tui_config.layout.clone();
        self.dock.reset_to_config(&cfg);
        if matches!(self.normal_focus, NormalFocus::Dock(slot) if !self.is_dock_slot_focusable(slot))
        {
            self.set_normal_focus(NormalFocus::Primary);
        }
        self.flush_ui_state();
    }

    pub(super) fn is_dock_pane_focused(&self, pane: PaneKind) -> bool {
        matches!(
            self.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(slot))
                if self.dock.slot(slot).active == Some(pane)
        )
    }

    pub(super) fn open_and_focus_dock_pane(&mut self, pane: PaneKind) -> DockSlot {
        let default_slot = pane.default_slot(&self.tui_config.layout);
        let slot = self.dock.open_pane(pane, default_slot);
        self.set_normal_focus(NormalFocus::Dock(slot));
        self.flush_ui_state();
        slot
    }

    pub(super) fn close_dock_pane_and_refocus(&mut self, pane: PaneKind) {
        let was_focused = matches!(
            self.normal_focus,
            NormalFocus::Dock(slot) if self.dock.slot(slot).active == Some(pane)
        );
        _ = self.dock.close_pane(pane);
        if was_focused {
            self.set_normal_focus(NormalFocus::Primary);
        }
        self.flush_ui_state();
    }

    pub(crate) fn ensure_pane_loaded(&mut self, pane: PaneKind) -> Option<AppAction> {
        match pane {
            PaneKind::Diff if self.diff_pane.snapshot.is_none() => {
                Some(self.request_diff_refresh(false))
            }
            PaneKind::SideChat if self.side_chat.is_none() => Some(AppAction::OpenSideChat {
                topic: None,
                session_id: None,
            }),
            PaneKind::Sessions if self.resume.is_none() => {
                self.open_resume_from_store();
                if self.resume.is_none() {
                    self.close_dock_pane_and_refocus(PaneKind::Sessions);
                }
                None
            }
            PaneKind::PluginView if self.plugin_view.is_none() => {
                self.close_dock_pane_and_refocus(PaneKind::PluginView);
                self.push_notice("layout", NoticeSeverity::Info, NO_PLUGIN_VIEW_NOTICE);
                None
            }
            PaneKind::Agents
            | PaneKind::Diff
            | PaneKind::SideChat
            | PaneKind::Sessions
            | PaneKind::PluginView => None,
        }
    }

    /// Scroll offset in lines from the bottom (`0` = bottom).
    pub fn scroll(&self) -> u16 {
        self.active_session().transcript.scroll.offset()
    }

    /// Inner height in lines of the last rendered transcript viewport, or `0` before render.
    pub fn viewport_height(&self) -> u16 {
        self.active_session().transcript.scroll.viewport_height()
    }

    pub(crate) fn set_viewport_height(&self, height: u16) {
        self.active_session()
            .transcript
            .scroll
            .set_viewport_height(height);
    }

    pub(crate) fn scroll_state(&self) -> &ScrollState {
        &self.active_session().transcript.scroll
    }

    pub(crate) fn page_scroll_step(&self) -> u16 {
        self.active_session().transcript.page_scroll_step()
    }

    pub fn transcript_view(&self) -> TranscriptViewMode {
        self.active_session().transcript.expand.view()
    }

    pub fn set_transcript_view(&mut self, view: TranscriptViewMode) {
        self.active_session_mut().transcript.expand.set_view(view);
        if let Some(side) = self.side_chat.as_mut() {
            side.clear_expand_overrides();
        }
    }

    pub fn toggle_focus(&mut self) {
        let next = if self.transcript_view() == TranscriptViewMode::Focus {
            TranscriptViewMode::Normal
        } else {
            TranscriptViewMode::Focus
        };
        self.set_transcript_view(next);
    }

    pub(crate) fn toggle_focus_group(&mut self, anchor: usize) {
        let transcript = &mut self.active_session_mut().transcript;
        if anchor < transcript.entries.len() {
            transcript.expand.toggle_group(anchor);
        }
    }

    pub fn expanded(&self) -> bool {
        self.active_session().transcript.expand.default_expanded()
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        let next = if expanded {
            TranscriptViewMode::Expanded
        } else {
            TranscriptViewMode::Normal
        };
        self.set_transcript_view(next);
    }

    #[cfg(test)]
    pub(crate) fn is_entry_expanded(&self, entry_idx: usize) -> bool {
        self.active_session()
            .transcript
            .expand
            .is_expanded(entry_idx)
    }

    pub(crate) fn toggle_entry_expanded(&mut self, entry_idx: usize) {
        let transcript = &mut self.active_session_mut().transcript;
        if entry_idx < transcript.entries.len() {
            transcript.expand.toggle_entry(entry_idx);
        }
    }

    pub(crate) fn expand_overrides(&self) -> &ExpandOverrides {
        self.active_session().transcript.expand.overrides()
    }

    pub(crate) fn tracked_entries(&self) -> &TrackedEntries {
        &self.active_session().transcript.entries
    }

    pub(crate) fn markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.active_session().transcript.markdown_caches
    }

    pub(crate) fn transcript_render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        &self.active_session().transcript.render_cache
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
            MouseGesture::Idle
            | MouseGesture::PendingClick { .. }
            | MouseGesture::DraggingDivider { .. } => None,
        }
    }

    #[must_use]
    pub(crate) const fn is_selecting_text(&self) -> bool {
        matches!(self.mouse_gesture, MouseGesture::Selecting { .. })
    }

    pub const fn cancel_mouse_gesture(&mut self) {
        self.mouse_gesture = MouseGesture::Idle;
    }

    pub fn usage(&self) -> Usage {
        self.active_session().usage.usage
    }

    pub fn latest_context_tokens(&self) -> u64 {
        self.active_session().usage.latest_context_tokens
    }

    pub fn context_window(&self) -> Option<u64> {
        self.active_session().usage.context_window
    }

    pub fn model_pricing(&self) -> Option<ModelPricing> {
        self.active_session().usage.model_pricing
    }

    pub fn session_cost_micros(&self) -> Option<i64> {
        self.active_session().usage.session_cost_micros
    }

    pub fn set_session_cost_micros(&mut self, cost_micros: Option<i64>) {
        self.active_session_mut().usage.session_cost_micros = cost_micros;
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only USD conversion from accumulated micro-dollars"
    )]
    pub fn session_cost_usd(&self) -> Option<f64> {
        self.active_session()
            .usage
            .session_cost_micros
            .map(|micros| (micros as f64) / 1_000_000.0)
    }

    pub fn today_cost_usd(&self) -> Option<f64> {
        self.active_session().usage.today_cost_usd
    }

    pub fn set_today_cost_usd(&mut self, cost_usd: Option<f64>) {
        self.active_session_mut().usage.today_cost_usd = cost_usd;
    }

    pub fn output_tokens_per_sec(&self) -> Option<f64> {
        self.active_session().usage.last_output_tokens_per_sec
    }

    pub fn record_turn_throughput(&mut self, output_tokens: u64, duration_ms: Option<i64>) {
        self.sessions
            .root_mut()
            .usage
            .record_throughput(output_tokens, duration_ms);
    }
}

impl App {
    pub fn input(&self) -> &str {
        self.active_session().composer.input.as_str()
    }

    /// Cursor byte offset within [`Self::input`].
    pub fn cursor(&self) -> usize {
        self.active_session().composer.input.cursor()
    }

    pub fn history(&self) -> &[String] {
        self.active_session().composer.history.entries()
    }

    pub(super) fn normalized_cwd(&self) -> Option<String> {
        self.active_session()
            .meta
            .cwd
            .as_deref()
            .map(SessionStore::normalize_working_dir)
    }

    pub(super) fn reload_prompt_history(&mut self) {
        let Some(store) = self.env.history_store.as_ref() else {
            return;
        };
        let cfg = self.tui_config.input.history;
        if !cfg.enabled || cfg.max_entries == 0 {
            self.sessions.active_mut().composer.history.clear();
            return;
        }
        let Some(cwd) = self.normalized_cwd() else {
            return;
        };
        let loaded = store.load_project(&cwd, cfg.max_entries);
        self.sessions
            .active_mut()
            .composer
            .history
            .replace_entries(loaded);
    }

    /// Replaces the input buffer, moves the cursor to the end, clears history browsing and
    /// active triggers, and prunes unreferenced inline token entries.
    pub fn set_input(&mut self, text: String) {
        self.active_session_mut().composer.set_input(text);
    }

    pub(crate) fn load_composer_blocks(&mut self, blocks: Vec<ContentBlock>) {
        self.sessions
            .active_mut()
            .load_composer_blocks(blocks, &self.tui_config.glyphs);
    }

    pub(crate) fn reset_composer_attachment_counters(&mut self) {
        self.active_session_mut()
            .reset_composer_attachment_counters();
    }

    pub(crate) fn inline_token_spans(&self) -> Vec<InlineTokenSpan> {
        self.active_session().composer.inline_token_spans()
    }

    #[must_use]
    pub fn attachment_max_bytes(&self) -> usize {
        self.active_session().composer.attachment_max_bytes
    }

    #[must_use]
    pub fn active_trigger(&self) -> Option<&ActiveTrigger> {
        self.active_session().composer.active_trigger.as_ref()
    }

    pub fn set_active_trigger(&mut self, trigger: Option<ActiveTrigger>) {
        let composer = &mut self.active_session_mut().composer;
        composer.active_trigger = trigger;
        if composer.active_trigger.is_some() {
            composer.ghost_suffix = None;
        }
    }

    /// Active inline ghost-text suffix eligible for rendering and acceptance.
    #[must_use]
    pub fn ghost_suffix(&self) -> Option<&str> {
        self.active_session()
            .composer
            .ghost_suffix(self.tui_config.input.triggers)
    }

    #[must_use]
    pub(crate) fn is_ghost_eligible(&self) -> bool {
        self.active_session()
            .composer
            .is_ghost_eligible(self.tui_config.input.triggers)
    }

    #[must_use]
    pub(crate) fn draft_seq(&self) -> u64 {
        self.active_session().composer.draft_seq()
    }

    pub(crate) fn apply_plugin_ghost_suggestion(
        &mut self,
        target: &SessionTarget,
        draft_seq: u64,
        suggestion: Option<&str>,
    ) -> bool {
        if self.focused_target() != target {
            return false;
        }
        let triggers = self.tui_config.input.triggers;
        self.active_session_mut()
            .composer
            .apply_plugin_ghost_suggestion(draft_seq, suggestion, triggers)
    }

    #[cfg(test)]
    pub(crate) fn push_history_entry(&mut self, entry: impl Into<String>) {
        self.active_session_mut()
            .composer
            .history
            .push(entry.into(), 100);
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

    pub(crate) fn take_pending_action(&mut self) -> Option<AppAction> {
        self.pending_actions.pop_front()
    }

    pub fn status(&self) -> &AppStatus {
        self.active_session().activity.status()
    }

    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub(super) fn set_fullscreen(&mut self, mode: FullscreenMode) {
        self.clear_fullscreen_notice_for(NoticeSurface::Fullscreen);
        self.mouse_gesture = MouseGesture::Idle;
        self.fullscreen = Some(mode);
    }

    pub(super) fn take_fullscreen(&mut self) -> Option<FullscreenMode> {
        self.clear_fullscreen_notice_for(NoticeSurface::Fullscreen);
        self.mouse_gesture = MouseGesture::Idle;
        let previous = self.fullscreen.take();
        if previous.is_some() && self.overlay.is_none() && self.permissions.active.is_none() {
            self.promote_next_permission();
        }
        previous
    }

    pub fn is_busy(&self) -> bool {
        self.active_session().activity.is_busy()
    }

    pub fn set_active_steering(&mut self, steering: Option<SteeringSender>) {
        let session = self.sessions.root_mut();
        session.activity.set_active_steering(steering);
        session.sync_min_composer_attachment_counter();
    }

    pub fn set_daemon_pending_steering(&mut self, pending: Vec<SteeringMessage>) {
        let session = self.sessions.root_mut();
        session.activity.set_daemon_pending_steering(pending);
        session.sync_min_composer_attachment_counter();
    }

    pub fn load_recalled_steering(&mut self, message: SteeringMessage) {
        let session = self.sessions.root_mut();
        if session.is_read_only() {
            return;
        }
        let blocks = message.into_display_content();
        if session.composer.is_empty() {
            session.load_composer_blocks(blocks, &self.tui_config.glyphs);
        } else {
            session.reseed_composer_attachment_counter();
            session
                .composer
                .prepend_blocks(blocks, &self.tui_config.glyphs);
        }
    }

    pub fn set_active_detach(&mut self, detach: Option<DetachHandle>) {
        self.sessions.root_mut().active_detach = detach;
        if self.sessions.root().active_detach.is_none() {
            if let Some(pending) = &mut self.pending_chord {
                pending.is_detach_confirm = false;
            }
            let now = self.task_clock_now();
            _ = self.clear_pending_detach_notice_at(now);
        }
    }

    #[must_use]
    pub fn can_detach_running_task(&self) -> bool {
        self.active_session()
            .active_detach
            .as_ref()
            .is_some_and(DetachHandle::can_detach)
    }

    #[must_use]
    pub fn is_detach_confirm_pending(&self) -> bool {
        self.pending_chord
            .as_ref()
            .is_some_and(|pending| pending.is_detach_confirm)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn has_pending_chord(&self) -> bool {
        self.pending_chord.is_some()
    }

    #[must_use]
    pub fn pending_steering(&self) -> Vec<SteeringMessage> {
        self.active_session().activity.pending_steering()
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
            || (self.is_diff_pane_open() && self.diff_pane.loading)
    }

    pub fn turn_started_at(&self) -> Option<Instant> {
        self.active_session().activity.turn_started_at()
    }

    #[must_use]
    pub fn last_activity_at(&self) -> Instant {
        self.active_session().activity.last_activity_at()
    }

    pub fn record_activity(&mut self, now: Instant) {
        self.active_session_mut().activity.record_activity(now);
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
            || ox_core::compaction::find_cut_point(
                &self.active_session().transcript.messages,
                keep_recent_tokens,
            )
            .is_none()
        {
            return None;
        }
        self.active_session()
            .activity
            .idle_compaction_deadline(timeout)
    }

    pub(crate) fn mark_idle_compacted(&mut self) {
        self.active_session_mut().activity.mark_idle_compacted();
    }

    pub(crate) fn is_return_recap_due(&self, now: Instant) -> bool {
        let Some(threshold) = self.tui_config.recap.effective_idle_duration() else {
            return false;
        };
        let session = self.active_session();
        !session.activity.is_busy()
            && !session.transcript.messages.is_empty()
            && session.activity.is_return_recap_due(now, threshold)
    }

    pub(crate) fn mark_recapped_this_window(&mut self) {
        self.active_session_mut().activity.mark_recapped();
    }

    pub fn push_recap_card(&mut self, content: impl Into<String>) {
        self.sessions.root_mut().transcript.push_recap_card(content);
    }

    #[must_use]
    pub fn elapsed_turn_secs(&self) -> Option<u64> {
        let now = self.task_clock_now();
        self.active_session().activity.elapsed_turn_secs(now)
    }

    #[doc(hidden)]
    pub fn set_elapsed_turn_secs_override(&mut self, secs: Option<u64>) {
        self.active_session_mut()
            .activity
            .set_elapsed_turn_secs_override(secs);
    }

    #[must_use]
    pub fn task_clock_now(&self) -> Instant {
        self.env.task_clock_now()
    }

    #[doc(hidden)]
    pub const fn set_task_clock_override(&mut self, now: Option<Instant>) {
        self.env.set_task_clock_override(now);
    }

    #[must_use]
    pub(crate) fn wall_clock_now_ms(&self) -> i64 {
        self.env.wall_clock_now_ms()
    }

    #[doc(hidden)]
    pub const fn set_wall_clock_ms_override(&mut self, now_ms: Option<i64>) {
        self.env.set_wall_clock_ms_override(now_ms);
    }

    pub fn spinner_tick(&self) -> usize {
        self.active_session().activity.spinner_tick()
    }

    pub fn tick_spinner(&mut self) {
        self.active_session_mut().activity.tick_spinner();
    }

    #[cfg(test)]
    pub(crate) fn set_turn_started_at(&mut self, started_at: Option<Instant>) {
        self.active_session_mut()
            .activity
            .set_turn_started_at(started_at);
    }

    pub const fn fullscreen(&self) -> Option<&FullscreenMode> {
        self.fullscreen.as_ref()
    }

    #[cfg(test)]
    pub(crate) const fn fullscreen_mut(&mut self) -> Option<&mut FullscreenMode> {
        self.fullscreen.as_mut()
    }

    #[must_use]
    pub const fn resume(&self) -> Option<&ResumeState> {
        self.resume.as_ref()
    }

    #[cfg(test)]
    pub(crate) const fn resume_mut(&mut self) -> Option<&mut ResumeState> {
        self.resume.as_mut()
    }

    #[must_use]
    pub const fn plugin_view(&self) -> Option<&PluginViewState> {
        self.plugin_view.as_ref()
    }

    pub const fn theme(&self) -> &Theme {
        &self.theme_state.theme
    }

    #[must_use]
    pub fn active_theme_name(&self) -> &str {
        &self.theme_state.active_name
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
