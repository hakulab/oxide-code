//! Pure Elm / TEA-style state machine for the terminal UI.

mod diff_pane;
mod dispatch;
mod events;
mod mouse;
mod plugin_view;
mod resume;
mod rewind;
mod side_chat;
mod state;
mod tasks;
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
use ox_core::compaction::{estimate_message_tokens, estimate_text_tokens, extract_prior_summary};
use ox_core::hooks::PermissionDecision;
use ox_core::mailbox::{AgentMailbox, PeerSessionHandle};
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginClient, PluginCommandContext, PluginHint, PluginLifecycleEvent, PluginTaskEvent,
    SessionContextSnapshot,
};
use ox_core::prompt::PromptTokenBreakdown;
use ox_core::session::{SessionStore, SessionSummary, is_user_turn};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, LOAD_TOOL_SCHEMAS_NAME};
use ox_protocol::plugin::PluginServiceState;
use ratatui::text::Line;
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

pub use self::diff_pane::DiffPaneState;
pub(crate) use self::events::format_attachment_label;
use self::events::message_text;
pub use self::resume::ResumeRow;
pub use self::side_chat::SideChatState;
pub use self::state::ScrollState;
use self::state::{
    ActivityState, ComposerState, SessionMeta, StatuslineState, TranscriptState, UsageState,
};
use self::tasks::BackgroundTaskStripState;
pub use self::tasks::{
    BackgroundTaskRecord, MAX_FINISHED_TASKS, MAX_TASK_PREVIEW_BYTES, MAX_TASK_PREVIEW_ENTRIES,
    TaskKind, format_elapsed_compact,
};
pub(crate) use self::types::PluginLoadKind;
use self::types::{
    ActiveOverlay, LastClick, OverlayKind, PendingChord, PendingQuit, QuitConfirmKey,
};
pub use self::types::{
    AppAction, AppStatus, DEFAULT_CLEAR_KEEP_TURNS, FocusTarget, FullscreenMode, ModePolicySummary,
    NormalFocus, PendingAttachment, PendingSubmit, PluginRestartStatus, PluginViewState,
    QUIT_CONFIRM_WINDOW, ResumePreviewTarget, ResumeState, RewindState, SidePane, TaskId,
    TaskPreviewState, TaskState, ToolCallStatus, TranscriptEntry,
};
use crate::hints::{ActiveHint, HintEngine, HintStore};
use crate::input::command::CommandRegistry;
use crate::input::keymap::{CommandId, Keymap};
use crate::input::overlay::{Overlay, OverlayOutcome, PaletteEntry, PaletteTarget};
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
const SESSION_MODE_NOTICE_KEY: &str = "session.mode";
pub(crate) const YOLO_MODE_NOTICE_KEY: &str = "session.mode.yolo";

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

struct DebugTeamHandle(Arc<TeamHandle>);

impl fmt::Debug for DebugTeamHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TeamHandle")
    }
}

/// State of the interactive terminal UI.
#[derive(Debug)]
pub struct App {
    session: SessionMeta,
    transcript: TranscriptState,
    composer: ComposerState,
    statusline: StatuslineState,
    usage: UsageState,
    activity: ActivityState,
    theme: Theme,
    tui_config: TuiConfig,
    keymap: Keymap,
    pending_chord: Option<PendingChord>,
    pending_quit: Option<PendingQuit>,
    commands: CommandRegistry,
    overlay: Option<ActiveOverlay>,
    fullscreen: Option<FullscreenMode>,
    side_chat: Option<SideChatState>,
    diff_pane: DiffPaneState,
    normal_focus: NormalFocus,
    plugin_view_generation: u64,
    last_overlay_outcome: Option<OverlayOutcome>,
    tasks: BackgroundTaskStripState,
    notices: NoticeCenter,
    hint_engine: HintEngine,
    plugin_hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    plugin_task_event_rx: Option<mpsc::UnboundedReceiver<PluginTaskEvent>>,
    team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    restarting_plugins: Vec<PluginRestartStatus>,
    unavailable_plugins: BTreeSet<String>,
    unavailable_plugin_reasons: HashMap<String, String>,
    model_resolver: Option<DebugModelResolver>,
    plugin_reloader: Option<DebugPluginReloader>,
    startup_plugin_load: bool,
    plugin_load_kind: Option<PluginLoadKind>,
    pending_submit: Option<PendingSubmit>,
    permission_rx: Option<PermissionRequestReceiver>,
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
    /// Creates a new idle [`App`] for `model`.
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
            tui_config,
            keymap: Keymap::default(),
            pending_chord: None,
            pending_quit: None,
            commands: CommandRegistry::with_builtins(),
            overlay: None,
            fullscreen: None,
            side_chat: None,
            diff_pane: DiffPaneState::default(),
            normal_focus: NormalFocus::Composer,
            plugin_view_generation: 0,
            last_overlay_outcome: None,
            tasks: BackgroundTaskStripState::default(),
            notices: NoticeCenter::new(),
            hint_engine,
            plugin_hint_rx: None,
            plugin_lifecycle_rx: None,
            plugin_task_event_rx: None,
            team_event_rx: None,
            restarting_plugins: Vec::new(),
            unavailable_plugins: BTreeSet::new(),
            unavailable_plugin_reasons: HashMap::new(),
            model_resolver: None,
            plugin_reloader: None,
            startup_plugin_load: false,
            plugin_load_kind: None,
            pending_submit: None,
            permission_rx: None,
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

    /// Sets a human-friendly model display name shown in the TUI statusline and header.
    #[must_use]
    pub fn with_model_display_name(mut self, name: impl Into<String>) -> Self {
        self.session.model_display_name = Some(name.into());
        self
    }

    /// Sets the configured `[models.<key>]` alias currently active in this session.
    #[must_use]
    pub fn with_active_model_key(mut self, key: impl Into<String>) -> Self {
        self.session.active_model_key = Some(key.into());
        self
    }

    /// Attaches a [`ConfigModelResolver`] for runtime `/model` and `/effort` switching.
    #[must_use]
    pub fn with_model_resolver(mut self, resolver: Arc<ConfigModelResolver>) -> Self {
        self.model_resolver = Some(DebugModelResolver(resolver));
        self
    }

    /// Sets the provider name recorded alongside usage events.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.session.provider = Some(provider.into());
        self
    }

    /// Sets the active session identifier recorded alongside usage events.
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session.session_id = Some(session_id.into());
        self
    }

    /// Sets the active working directory reported to external statusline commands.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.session.cwd = Some(cwd.into());
        self
    }

    /// Marks whether the active working directory is trusted to load project-local extensions.
    #[must_use]
    pub const fn with_workspace_trust(mut self, trusted: bool) -> Self {
        self.session.workspace_trusted = Some(trusted);
        self
    }

    /// Returns whether the active working directory is trusted, when known.
    #[must_use]
    pub const fn workspace_trusted(&self) -> Option<bool> {
        self.session.workspace_trusted
    }

    /// Sets the initial [`SessionMode`] for this app (defaults to [`SessionMode::Auto`]).
    #[must_use]
    pub const fn with_session_mode(mut self, mode: SessionMode) -> Self {
        self.session.session_mode = mode;
        self
    }

    /// Returns the active [`SessionMode`].
    #[must_use]
    pub const fn session_mode(&self) -> SessionMode {
        self.session.session_mode
    }

    /// Updates the active [`SessionMode`] and queues a mode-switch toast in the notice bar.
    pub fn set_session_mode(&mut self, mode: SessionMode) {
        self.session.session_mode = mode;
        if mode == SessionMode::Yolo {
            self.notices.remove(SESSION_MODE_NOTICE_KEY);
            self.notices.upsert(
                Notice::new(
                    YOLO_MODE_NOTICE_KEY,
                    NoticeSeverity::Error,
                    "YOLO mode active — all permission checks bypassed",
                )
                .with_action_hint("Shift+Tab or /mode")
                .queued_for(MODEL_NOTICE_TTL),
            );
        } else {
            self.notices.remove(YOLO_MODE_NOTICE_KEY);
            self.notices.upsert(
                Notice::new(
                    SESSION_MODE_NOTICE_KEY,
                    NoticeSeverity::Info,
                    format!("Session mode: {}", mode.display_name()),
                )
                .queued_for(MODEL_NOTICE_TTL),
            );
        }
    }

    /// Attaches active hooks and guard rule metadata displayed by `/mode`.
    #[must_use]
    pub fn with_mode_policy(mut self, policy: ModePolicySummary) -> Self {
        self.session.mode_policy = policy;
        self
    }

    /// Updates active hooks and guard rule metadata displayed by `/mode`.
    pub fn set_mode_policy(&mut self, policy: ModePolicySummary) {
        self.session.mode_policy = policy;
    }

    /// Returns the active hooks and guard rule summary displayed by `/mode`.
    #[must_use]
    pub const fn mode_policy(&self) -> &ModePolicySummary {
        &self.session.mode_policy
    }

    /// Attaches a [`SessionStore`] for fullscreen `/resume` browsing, previews, rename, and delete.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<Mutex<SessionStore>>) -> Self {
        self.session.session_store = Some(store);
        self
    }

    /// Attaches a [`HintStore`] for loading and persisting contextual hint dismissals.
    #[must_use]
    pub fn with_hint_store(mut self, store: HintStore) -> Self {
        self.hint_engine.load_from_store(&store);
        self.session.hint_store = Some(store);
        self
    }

    /// Attaches active [`PluginClient`]s and registers their advertised slash commands and hints.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<Arc<PluginClient>>) -> Self {
        self.replace_plugins(plugins);
        self
    }

    /// Attaches a [`PluginReloader`] invoked for startup loading and `/plugin reload`.
    #[must_use]
    pub fn with_plugin_reloader(mut self, reloader: Arc<dyn PluginReloader>) -> Self {
        self.plugin_reloader = Some(DebugPluginReloader(reloader));
        self
    }

    /// Configures whether the runner should launch an initial background plugin load immediately
    /// after entering the TUI event loop.
    #[must_use]
    pub const fn with_startup_plugin_load(mut self, enabled: bool) -> Self {
        self.startup_plugin_load = enabled;
        self
    }

    /// Returns `true` when an initial background plugin load is scheduled on TUI entry.
    #[must_use]
    pub const fn needs_startup_plugin_load(&self) -> bool {
        self.startup_plugin_load
    }

    pub(crate) const fn take_startup_plugin_load(&mut self) -> bool {
        let pending = self.startup_plugin_load;
        self.startup_plugin_load = false;
        pending
    }

    /// Takes the attached [`PluginReloader`], if any.
    pub fn take_plugin_reloader(&mut self) -> Option<Arc<dyn PluginReloader>> {
        self.plugin_reloader.take().map(|slot| slot.0)
    }

    /// Returns `true` while initial plugin loading or `/plugin reload` is running in the
    /// background.
    #[must_use]
    pub const fn is_loading_plugins(&self) -> bool {
        self.plugin_load_kind.is_some()
    }

    pub(crate) const fn plugin_load_kind(&self) -> Option<PluginLoadKind> {
        self.plugin_load_kind
    }

    /// Returns the user prompt currently queued behind an in-flight plugin load, if any.
    #[must_use]
    pub const fn pending_submit(&self) -> Option<&PendingSubmit> {
        self.pending_submit.as_ref()
    }

    pub(crate) fn begin_plugin_load(&mut self, kind: PluginLoadKind) {
        self.plugin_load_kind = Some(kind);
        self.sync_plugin_loading_notice();
    }

    pub(crate) fn finish_plugin_load(&mut self) -> Option<PendingSubmit> {
        self.plugin_load_kind = None;
        self.sync_plugin_loading_notice();
        self.pending_submit.take()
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
            self.notices.remove(PLUGINS_LOADING_NOTICE_KEY);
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
        self.notices.upsert(notice);
    }

    /// Returns the active [`PluginClient`] instances attached to this app.
    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.session.plugins
    }

    /// Replaces the active [`PluginClient`] set, clearing and re-registering plugin slash commands
    /// and manifest hints.
    pub fn replace_plugins(&mut self, plugins: Vec<Arc<PluginClient>>) {
        self.commands.clear_plugin_commands();
        _ = self.commands.register_plugin_commands(&plugins);
        for client in &plugins {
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
        self.restarting_plugins.clear();
        self.notices.remove_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
        self.unavailable_plugin_reasons.clear();
        self.unavailable_plugins = plugins
            .iter()
            .filter(|client| client.is_unavailable())
            .map(|client| client.manifest().name.clone())
            .collect();
        self.session.plugins = plugins;
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
    }

    /// Attaches a receiver for dynamic `host/emit_hint` plugin callbacks.
    #[must_use]
    pub fn with_plugin_hint_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<(String, PluginHint)>,
    ) -> Self {
        self.plugin_hint_rx = Some(rx);
        self
    }

    /// Attaches a receiver for plugin restart and unavailability lifecycle events.
    #[must_use]
    pub fn with_plugin_lifecycle_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    ) -> Self {
        self.plugin_lifecycle_rx = Some(rx);
        self
    }

    /// Attaches a receiver for live [`PluginTaskEvent`] updates from plugin background tasks.
    #[must_use]
    pub fn with_plugin_task_event_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginTaskEvent>,
    ) -> Self {
        self.plugin_task_event_rx = Some(rx);
        self
    }

    /// Takes the attached [`PluginTaskEvent`] receiver for the async runner event loop.
    pub(crate) fn take_plugin_task_event_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginTaskEvent>> {
        self.plugin_task_event_rx.take()
    }

    /// Attaches a receiver for interactive tool permission approval prompts.
    #[must_use]
    pub fn with_permission_receiver(mut self, rx: PermissionRequestReceiver) -> Self {
        self.permission_rx = Some(rx);
        self
    }

    /// Attaches the shared [`AgentMailbox`] and wake-up [`Notify`] handle for peer messaging.
    #[must_use]
    pub fn with_mailbox(mut self, mailbox: Arc<AgentMailbox>, notify: Arc<Notify>) -> Self {
        self.mailbox = Some(mailbox);
        self.mailbox_notify = Some(notify);
        self
    }

    /// Returns the attached [`AgentMailbox`], if any.
    #[must_use]
    pub fn mailbox(&self) -> Option<&Arc<AgentMailbox>> {
        self.mailbox.as_ref()
    }

    /// Takes the peer mailbox wake-up [`Notify`] handle for the async runner event loop.
    pub(crate) fn take_mailbox_notify(&mut self) -> Option<Arc<Notify>> {
        self.mailbox_notify.take()
    }

    /// Attaches the shared [`TeamHandle`] managing background subagents and teammates.
    #[must_use]
    pub fn with_team(mut self, team: Arc<TeamHandle>) -> Self {
        self.team = Some(DebugTeamHandle(team));
        self
    }

    /// Attaches a receiver for live [`TeamEvent`] updates from background subagents and teammates.
    #[must_use]
    pub fn with_team_event_receiver(mut self, rx: mpsc::UnboundedReceiver<TeamEvent>) -> Self {
        self.team_event_rx = Some(rx);
        self
    }

    /// Takes the attached [`TeamEvent`] receiver for the async runner event loop.
    pub(crate) fn take_team_event_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<TeamEvent>> {
        self.team_event_rx.take()
    }

    /// Returns the attached [`TeamHandle`], if any.
    #[must_use]
    pub fn team(&self) -> Option<&Arc<TeamHandle>> {
        self.team.as_ref().map(|handle| &handle.0)
    }

    /// Takes the attached [`TeamHandle`] for clean shutdown on runner exit.
    pub(crate) fn take_team(&mut self) -> Option<Arc<TeamHandle>> {
        self.team.take().map(|handle| handle.0)
    }

    /// Attaches the active cross-process [`PeerSessionHandle`] for metadata sync and shutdown.
    #[must_use]
    pub fn with_peer_handle(mut self, handle: PeerSessionHandle) -> Self {
        self.peer_handle = Some(Box::new(handle));
        self
    }

    /// Returns a mutable reference to the attached [`PeerSessionHandle`], if any.
    pub(crate) fn peer_handle_mut(&mut self) -> Option<&mut PeerSessionHandle> {
        self.peer_handle.as_deref_mut()
    }

    /// Takes the attached [`PeerSessionHandle`] for clean shutdown on runner exit.
    pub(crate) fn take_peer_handle(&mut self) -> Option<PeerSessionHandle> {
        self.peer_handle.take().map(|handle| *handle)
    }

    /// Registers all `user_invocable` skills from `skills` as slash commands and inline triggers.
    #[must_use]
    pub fn with_skills(mut self, skills: &Arc<SkillRegistry>) -> Self {
        self.commands.register_skills(skills);
        self.session.skills = Some(Arc::clone(skills));
        self
    }

    /// Populates conversation history and transcript entries from prior session messages.
    #[must_use]
    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.replace_messages(messages);
        self
    }

    /// Sets the active [`Theme`] for rendering.
    #[must_use]
    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Sets the active [`TuiConfig`] controlling layout, input, and chrome.
    #[must_use]
    pub fn with_tui_config(mut self, tui_config: TuiConfig) -> Self {
        self.hint_engine.set_config(tui_config.hints);
        self.tui_config = tui_config;
        self
    }

    /// Sets the active [`Keymap`] for keyboard shortcut resolution.
    #[must_use]
    pub fn with_keymap(mut self, keymap: Keymap) -> Self {
        self.keymap = keymap;
        self
    }

    /// Sets the model context window size in tokens for statusline percentage display.
    #[must_use]
    pub const fn with_context_window(mut self, window: u64) -> Self {
        self.usage.context_window = Some(window);
        self
    }

    /// Sets optional model pricing rates used to estimate turn and session costs.
    #[must_use]
    pub const fn with_model_pricing(mut self, pricing: ModelPricing) -> Self {
        self.usage.model_pricing = Some(pricing);
        self
    }

    /// Sets the active reasoning effort level reported in [`StatusLineInput`].
    #[must_use]
    pub const fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.session.reasoning_effort = Some(effort);
        self
    }

    /// Sets the auto-compaction threshold percentage (`0..=100`) reported in context snapshots.
    #[must_use]
    pub const fn with_auto_compact_threshold_pct(mut self, pct: u8) -> Self {
        self.usage.auto_compact_threshold_pct = Some(pct);
        self
    }

    /// Updates the auto-compaction threshold percentage (`None` when auto-compaction is disabled).
    pub const fn set_auto_compact_threshold_pct(&mut self, pct: Option<u8>) {
        self.usage.auto_compact_threshold_pct = pct;
    }

    /// Updates the effective auto-compaction threshold in tokens (`None` when disabled or window
    /// unknown).
    pub const fn set_compaction_threshold_tokens(&mut self, tokens: Option<u64>) {
        self.usage.compaction_threshold_tokens = tokens;
    }

    /// Updates estimated prompt and tool schema metadata reported in [`SessionContextSnapshot`].
    pub const fn set_context_metadata(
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
    }

    /// Updates the per-source system prompt token breakdown reported in [`SessionContextSnapshot`].
    pub const fn set_prompt_breakdown(&mut self, breakdown: PromptTokenBreakdown) {
        self.usage.system_tokens = breakdown.total_tokens;
        self.usage.instructions_tokens = breakdown.instructions_tokens;
        self.usage.skills_tokens = breakdown.skills_tokens;
        self.usage.mcp_index_tokens = breakdown.mcp_index_tokens;
    }

    /// Sets the [`StatusLineConfig`] controlling segment layout or external command replacement.
    #[must_use]
    pub fn with_statusline(mut self, statusline: StatusLineConfig) -> Self {
        self.statusline.config = statusline;
        self
    }

    /// Sets the maximum byte size allowed when loading pasted file attachments.
    #[must_use]
    pub const fn with_attachment_max_bytes(mut self, max_bytes: usize) -> Self {
        self.composer.attachment_max_bytes = max_bytes;
        self
    }

    /// Sets the default number of recent turns kept visible when clearing the screen.
    #[must_use]
    pub const fn with_clear_keep_turns(mut self, turns: usize) -> Self {
        self.transcript.clear_keep_turns = turns;
        self
    }

    /// Configures whether the terminal runner enables mouse capture for clicks and wheel scrolling.
    #[must_use]
    pub const fn with_mouse_capture(mut self, enabled: bool) -> Self {
        self.tui_config.input.mouse.capture = enabled;
        self
    }
}

impl App {
    /// Returns the active model identifier.
    pub fn model(&self) -> &str {
        &self.session.model
    }

    /// Returns the human-friendly model display name if set, falling back to [`Self::model`].
    pub fn model_display_name(&self) -> &str {
        self.session
            .model_display_name
            .as_deref()
            .unwrap_or(&self.session.model)
    }

    /// Returns the configured provider name, if any.
    pub fn provider(&self) -> Option<&str> {
        self.session.provider.as_deref()
    }

    /// Returns the active reasoning effort level, if configured.
    pub const fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.session.reasoning_effort
    }

    /// Returns the active configured `[models.<key>]` alias, if known.
    #[must_use]
    pub fn active_model_key(&self) -> Option<&str> {
        self.session.active_model_key.as_deref()
    }

    /// Returns the attached [`ConfigModelResolver`], if any.
    #[must_use]
    pub fn model_resolver(&self) -> Option<Arc<ConfigModelResolver>> {
        self.model_resolver.as_ref().map(|slot| Arc::clone(&slot.0))
    }

    /// Returns the active [`ModelCatalog`] from the attached resolver, falling back to the
    /// built-in catalog.
    #[must_use]
    pub fn model_catalog(&self) -> &ModelCatalog {
        self.model_resolver
            .as_ref()
            .map_or(&*BUILTIN_CATALOG, |slot| slot.0.catalog())
    }

    /// Updates in-memory session model metadata, context window, pricing, and reasoning effort
    /// after a runtime model switch.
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
    }

    /// Updates the in-memory active reasoning effort level.
    pub const fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.session.reasoning_effort = effort;
    }

    /// Returns the active session identifier, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.session.session_id.as_deref()
    }

    /// Updates the active session identifier (for example after `/fork`).
    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session.session_id = Some(session_id.into());
    }

    /// Returns the configured working directory path, if set.
    pub fn cwd(&self) -> Option<&str> {
        self.session.cwd.as_deref()
    }

    /// Returns the shared [`SessionStore`], if attached.
    pub fn session_store(&self) -> Option<&Arc<Mutex<SessionStore>>> {
        self.session.session_store.as_ref()
    }

    /// Attaches or replaces the shared [`SessionStore`].
    pub fn set_session_store(&mut self, store: Arc<Mutex<SessionStore>>) {
        self.session.session_store = Some(store);
    }

    /// Takes the dynamic plugin hint receiver for polling in the TUI event loop.
    pub fn take_plugin_hint_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<(String, PluginHint)>> {
        self.plugin_hint_rx.take()
    }

    /// Takes the plugin lifecycle event receiver for polling in the TUI event loop.
    pub fn take_plugin_lifecycle_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>> {
        self.plugin_lifecycle_rx.take()
    }

    /// Returns the currently restarting plugin status, if any automatic restart is in progress.
    #[must_use]
    pub fn active_plugin_restart(&self) -> Option<&PluginRestartStatus> {
        self.restarting_plugins.first()
    }

    pub(crate) fn restarting_plugins(&self) -> &[PluginRestartStatus] {
        &self.restarting_plugins
    }

    /// Returns the number of plugins currently marked unavailable.
    #[must_use]
    pub fn unavailable_plugin_count(&self) -> usize {
        self.unavailable_plugins.len()
    }

    /// Returns the sorted names of plugins currently marked unavailable.
    #[must_use]
    pub const fn unavailable_plugins(&self) -> &BTreeSet<String> {
        &self.unavailable_plugins
    }

    pub(crate) fn unavailable_plugin_reason(&self, plugin: &str) -> Option<&str> {
        self.unavailable_plugin_reasons
            .get(plugin)
            .map(String::as_str)
    }

    /// Marks `plugin` as unavailable in the persistent status indicator without appending a new
    /// transcript notice.
    pub fn mark_plugin_unavailable(&mut self, plugin: impl Into<String>) {
        let name = plugin.into();
        self.restarting_plugins.retain(|entry| entry.plugin != name);
        self.notices
            .remove(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{name}"));
        self.notices
            .remove_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{name}."));
        self.unavailable_plugins.insert(name);
        self.sync_unavailable_plugins_notice();
    }

    pub(crate) fn mark_plugin_unavailable_with_reason(
        &mut self,
        plugin: impl Into<String>,
        reason: &str,
    ) {
        let name = plugin.into();
        if let Some(summary) = first_line_compact(reason) {
            self.unavailable_plugin_reasons
                .insert(name.clone(), summary);
        }
        self.mark_plugin_unavailable(name);
    }

    /// Clears all in-progress plugin restart indicators.
    pub fn clear_restarting_plugins(&mut self) {
        self.restarting_plugins.clear();
        self.notices.remove_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
    }

    /// Applies a [`PluginLifecycleEvent`] to inline restart status, persistent unavailable state,
    /// and transcript notices.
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
                self.notices.upsert(
                    Notice::new(key, NoticeSeverity::Warn, message)
                        .with_spinner(true)
                        .with_action(NoticeAction::OpenPluginStatus)
                        .with_default_action_hint(),
                );
            }

            PluginLifecycleEvent::Restarted { plugin } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.notices
                    .remove(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                self.unavailable_plugins.remove(&plugin);
                self.unavailable_plugin_reasons.remove(&plugin);
                self.sync_unavailable_plugins_notice();
                self.sync_plugin_service_notices();
            }

            PluginLifecycleEvent::RestartCancelled { plugin } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.notices
                    .remove(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
            }

            PluginLifecycleEvent::Unavailable { plugin, reason } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.notices
                    .remove(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                self.notices
                    .remove_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{plugin}."));
                let summary = summarize_plugin_error(&reason);
                self.unavailable_plugin_reasons
                    .insert(plugin.clone(), summary.clone());
                if self.unavailable_plugins.insert(plugin.clone()) {
                    self.transcript.push_system_message(format!(
                        "Plugin `{plugin}` is unavailable ({summary}). Run `/plugin reload` to restart it, check `ox.log`, or run `ox doctor`."
                    ));
                }
                self.sync_unavailable_plugins_notice();
            }
        }
    }

    fn sync_unavailable_plugins_notice(&mut self) {
        let count = self.unavailable_plugins.len();
        if count == 0 {
            self.notices.remove(PLUGIN_UNAVAILABLE_NOTICE_KEY);
            return;
        }
        let noun = crate::pluralize(count, "plugin", "plugins");
        self.notices.upsert(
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
        self.notices.remove_prefix(PLUGIN_SERVICE_NOTICE_PREFIX);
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
        // Queue failures ahead of degraded warnings while preserving manifest order within each
        // severity tier.
        pending.sort_by_key(|notice| std::cmp::Reverse(notice.severity));
        for notice in pending {
            self.notices.upsert(notice);
        }
    }

    /// Takes the interactive permission request receiver for polling in the TUI event loop.
    pub fn take_permission_receiver(&mut self) -> Option<PermissionRequestReceiver> {
        self.permission_rx.take()
    }

    /// Finds an attached [`PluginClient`] by its manifest name.
    #[must_use]
    pub fn plugin_by_name(&self, name: &str) -> Option<Arc<PluginClient>> {
        self.session
            .plugins
            .iter()
            .find(|client| client.manifest().name == name)
            .cloned()
    }

    /// Builds a [`SessionContextSnapshot`] from the current session metadata and conversation
    /// history.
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
        accumulate_messages_into_snapshot(&self.transcript.messages, &mut snapshot);
        snapshot
    }

    /// Builds a [`PluginCommandContext`] from the current application state.
    ///
    /// When `viewport` is `Some((width, height))`, populates `render` with body dimensions,
    /// glyphs, theme slots, and pre-rendered ANSI palette.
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
    /// Returns the transcript entries in chronological order.
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.transcript.entries
    }

    /// Returns the currently visible slice of transcript entries.
    pub fn visible_entries(&self) -> &[TranscriptEntry] {
        self.transcript.visible_entries()
    }

    /// Returns the number of earlier turns hidden above the visible transcript window.
    pub const fn hidden_turns(&self) -> usize {
        self.transcript.hidden_turns()
    }

    /// Returns the configured default number of recent turns kept visible on clear-screen.
    pub const fn clear_keep_turns(&self) -> usize {
        self.transcript.clear_keep_turns
    }

    /// Returns the full conversation history passed to the agent.
    pub fn messages(&self) -> &[Message] {
        &self.transcript.messages
    }

    /// Returns the currently visible right-hand [`SidePane`], if any.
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

    /// Returns the active keyboard focus target (`Fullscreen > Overlay > NormalFocus`).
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

    /// Returns the scroll offset in lines from the bottom of the transcript.
    pub fn scroll(&self) -> u16 {
        self.transcript.scroll.offset()
    }

    /// Returns the inner height in lines of the last rendered transcript viewport, or `0` before
    /// the first frame.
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

    /// Returns `true` when collapsible thinking blocks and tool outputs are expanded.
    pub const fn expanded(&self) -> bool {
        self.transcript.expanded
    }

    /// Sets whether collapsible thinking blocks and tool outputs are expanded.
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

    /// Returns the cumulative token usage across turns.
    pub const fn usage(&self) -> Usage {
        self.usage.usage
    }

    /// Returns the latest turn's context fill in tokens, or `0` before any turn or after reset.
    pub const fn latest_context_tokens(&self) -> u64 {
        self.usage.latest_context_tokens
    }

    /// Returns the configured model context window size in tokens, if known.
    pub const fn context_window(&self) -> Option<u64> {
        self.usage.context_window
    }

    /// Returns the configured per-model pricing rates, if any.
    pub const fn model_pricing(&self) -> Option<ModelPricing> {
        self.usage.model_pricing
    }

    /// Returns cumulative estimated session cost in micro-dollars, when pricing is configured and
    /// at least one turn has been estimated.
    pub const fn session_cost_micros(&self) -> Option<i64> {
        self.usage.session_cost_micros
    }

    /// Returns cumulative estimated session cost in USD, when available.
    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only USD conversion from accumulated micro-dollars"
    )]
    pub fn session_cost_usd(&self) -> Option<f64> {
        self.usage
            .session_cost_micros
            .map(|micros| (micros as f64) / 1_000_000.0)
    }

    /// Returns the latest completed turn's output token throughput in tokens / s, if available.
    pub const fn output_tokens_per_sec(&self) -> Option<f64> {
        self.usage.last_output_tokens_per_sec
    }

    /// Records the latest turn's output throughput from `output_tokens` and `duration_ms`.
    pub fn record_turn_throughput(&mut self, output_tokens: u64, duration_ms: Option<i64>) {
        self.usage.record_throughput(output_tokens, duration_ms);
    }
}

impl App {
    /// Returns the current input buffer contents.
    pub fn input(&self) -> &str {
        self.composer.input.as_str()
    }

    /// Returns the cursor byte offset within [`Self::input`].
    pub const fn cursor(&self) -> usize {
        self.composer.input.cursor()
    }

    /// Returns the session prompt history in chronological order.
    pub fn history(&self) -> &[String] {
        &self.composer.history
    }

    /// Returns the current input buffer contents with any folded paste chips expanded.
    #[must_use]
    pub fn expanded_input(&self) -> String {
        self.composer.expanded_input()
    }

    /// Replaces the input buffer contents, places the cursor at the end, and clears active history
    /// browsing, completion popup, and folded paste state.
    pub fn set_input(&mut self, text: String) {
        self.composer.set_input(text);
    }

    /// Returns the currently staged file attachments awaiting submission.
    pub fn pending_attachments(&self) -> &[PendingAttachment] {
        &self.composer.pending_attachments
    }

    /// Returns the maximum allowed attachment payload size in bytes.
    #[must_use]
    pub const fn attachment_max_bytes(&self) -> usize {
        self.composer.attachment_max_bytes
    }

    /// Stages a file attachment chip above the input composer.
    pub fn push_pending_attachment(&mut self, attachment: PendingAttachment) {
        self.composer.pending_attachments.push(attachment);
    }

    /// Returns the currently active completion popup state, if any.
    #[must_use]
    pub const fn active_trigger(&self) -> Option<&ActiveTrigger> {
        self.composer.active_trigger.as_ref()
    }

    /// Replaces the active inline trigger completion popup state.
    pub fn set_active_trigger(&mut self, trigger: Option<ActiveTrigger>) {
        self.composer.active_trigger = trigger;
    }
}

impl App {
    /// Returns `true` when terminal mouse capture is enabled for clicks and wheel scrolling.
    pub const fn mouse_capture(&self) -> bool {
        self.tui_config.input.mouse.capture
    }

    /// Returns the current activity status.
    pub const fn status(&self) -> &AppStatus {
        self.activity.status()
    }

    /// Returns `true` once the user has requested to quit.
    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Returns the inline quit-confirmation hint text when a double-press exit is armed.
    #[must_use]
    pub const fn quit_confirm_hint(&self) -> Option<&'static str> {
        match self.pending_quit {
            Some(pending) => Some(pending.key.hint_text()),
            None => None,
        }
    }

    /// Returns the remaining duration before the armed quit-confirmation hint expires.
    #[must_use]
    pub fn quit_confirm_remaining(&self, now: Instant) -> Option<Duration> {
        self.pending_quit.map(|pending| {
            QUIT_CONFIRM_WINDOW.saturating_sub(now.saturating_duration_since(pending.armed_at))
        })
    }

    /// Clears the armed quit-confirmation state if [`QUIT_CONFIRM_WINDOW`] has elapsed at `now`,
    /// returning `true` when it expired.
    pub fn expire_pending_quit(&mut self, now: Instant) -> bool {
        if let Some(pending) = self.pending_quit
            && now.saturating_duration_since(pending.armed_at) >= QUIT_CONFIRM_WINDOW
        {
            self.clear_pending_quit_at(now);
            return true;
        }
        false
    }

    /// Clears any armed quit-confirmation state immediately.
    pub fn clear_pending_quit(&mut self) {
        _ = self.clear_pending_quit_at(Instant::now());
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

    /// Returns the active [`NoticeCenter`] backing the TUI notice bar.
    #[must_use]
    pub const fn notices(&self) -> &NoticeCenter {
        &self.notices
    }

    /// Returns a mutable reference to the active [`NoticeCenter`].
    pub const fn notices_mut(&mut self) -> &mut NoticeCenter {
        &mut self.notices
    }

    /// Prunes expired transient notices and advances expired queued toasts at `now`, returning
    /// `true` if any expired.
    pub fn prune_expired_notices(&mut self, now: Instant) -> bool {
        self.notices.prune_expired(now)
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

    /// Returns `true` while an agent turn is in progress.
    pub const fn is_busy(&self) -> bool {
        self.activity.is_busy()
    }

    /// Attaches or clears the active turn's [`SteeringSender`] for queued steering display and
    /// atomic recall.
    pub fn set_active_steering(&mut self, steering: Option<SteeringSender>) {
        self.activity.set_active_steering(steering);
    }

    /// Returns a FIFO snapshot of steering messages currently queued for the active turn.
    #[must_use]
    pub fn pending_steering(&self) -> Vec<SteeringMessage> {
        self.activity.pending_steering()
    }

    /// Returns `true` while a visible spinner animation should tick.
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
            || self.side_chat.as_ref().is_some_and(|side| side.streaming)
            || (self.diff_pane.visible && self.diff_pane.loading)
    }

    /// Returns the timestamp when the active agent turn started, if any.
    pub const fn turn_started_at(&self) -> Option<Instant> {
        self.activity.turn_started_at()
    }

    /// Returns whole seconds elapsed since the active turn started, if a turn is running.
    #[must_use]
    pub fn elapsed_turn_secs(&self) -> Option<u64> {
        self.activity.elapsed_turn_secs()
    }

    #[doc(hidden)]
    pub const fn set_elapsed_turn_secs_override(&mut self, secs: Option<u64>) {
        self.activity.set_elapsed_turn_secs_override(secs);
    }

    /// Returns the current activity spinner animation tick.
    pub const fn spinner_tick(&self) -> usize {
        self.activity.spinner_tick()
    }

    /// Advances the activity spinner animation by one frame.
    pub const fn tick_spinner(&mut self) {
        self.activity.tick_spinner();
    }

    #[cfg(test)]
    pub(crate) const fn set_turn_started_at(&mut self, started_at: Option<Instant>) {
        self.activity.set_turn_started_at(started_at);
    }

    /// Returns the currently active fullscreen mode, if any.
    pub const fn fullscreen(&self) -> Option<&FullscreenMode> {
        self.fullscreen.as_ref()
    }

    /// Returns the active semantic [`Theme`].
    pub const fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Returns the active [`TuiConfig`].
    pub const fn tui_config(&self) -> &TuiConfig {
        &self.tui_config
    }

    /// Returns the active [`Keymap`].
    pub const fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// Returns a mutable reference to the active [`Keymap`] for user overrides.
    pub const fn keymap_mut(&mut self) -> &mut Keymap {
        &mut self.keymap
    }

    /// Returns a mutable reference to the slash [`CommandRegistry`].
    pub const fn commands_mut(&mut self) -> &mut CommandRegistry {
        &mut self.commands
    }

    /// Returns the active [`StatusLineConfig`].
    pub const fn statusline(&self) -> &StatusLineConfig {
        &self.statusline.config
    }

    /// Returns the cached pre-parsed statusline [`Line`]s rendered on each frame.
    #[must_use]
    pub fn statusline_lines(&self) -> &[Line<'static>] {
        &self.statusline.cached_lines
    }

    /// Replaces the cached pre-parsed statusline [`Line`]s.
    pub fn set_statusline_lines(&mut self, lines: Vec<Line<'static>>) {
        self.statusline.cached_lines = lines;
    }

    /// Builds a [`StatusLineInput`] JSON payload describing the current UI state at `width`.
    #[must_use]
    pub fn statusline_input(&self, width: u16) -> StatusLineInput {
        crate::render::statusline::statusline_input_from_app(self, width)
    }

    /// Returns the currently active contextual hint, if any.
    #[must_use]
    pub const fn active_hint(&self) -> Option<&ActiveHint> {
        self.hint_engine.active()
    }

    /// Returns a mutable reference to the contextual [`HintEngine`].
    pub const fn hint_engine_mut(&mut self) -> &mut HintEngine {
        &mut self.hint_engine
    }

    /// Returns the active inline [`Overlay`], if any.
    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref().map(|active| &active.overlay)
    }

    /// Opens an inline [`Overlay`] above the input box.
    pub fn open_overlay(&mut self, overlay: Overlay) {
        self.open_overlay_with_kind(overlay, OverlayKind::Generic);
    }

    /// Opens the interactive `/mode` [`Overlay::Select`] picker showing all [`SessionMode`]
    /// postures together with active hooks and guard rules.
    pub fn open_mode_picker(&mut self) {
        let current = self.session.session_mode;
        let selected = SessionMode::ALL
            .iter()
            .position(|&mode| mode == current)
            .unwrap_or(0);
        let items: Vec<String> = SessionMode::ALL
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
            OverlayKind::SessionModeSelect,
        );
    }

    /// Opens the live inline plugin and child-service status overlay (`/plugin`).
    pub fn open_plugin_status_overlay(&mut self) {
        self.open_overlay(Overlay::plugin_status());
    }

    /// Opens the streaming `/btw` side-question info overlay for `question`.
    pub fn open_side_question(&mut self, question: &str) {
        let title = format!("btw: {question}");
        self.open_overlay_with_kind(Overlay::info(title, "", true), OverlayKind::SideQuestion);
    }

    /// Appends streamed text to the active `/btw` side-question overlay, if open.
    pub fn append_side_question_delta(&mut self, delta: &str) {
        if let Some(ActiveOverlay {
            overlay: Overlay::Info { body, .. },
            kind: OverlayKind::SideQuestion,
        }) = self.overlay.as_mut()
        {
            body.push_str(delta);
        }
    }

    /// Marks the active `/btw` side-question overlay as finished, recording any terminal error.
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

    /// Returns `true` when the `/btw` side-question overlay is currently open.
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

    /// Opens a selectable overlay listing direct child side-chat branches.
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
        self.overlay = Some(ActiveOverlay { overlay, kind });
    }

    /// Opens the searchable command palette populated from registered slash commands and keymap
    /// actions.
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

    /// Returns the most recent [`OverlayOutcome`], if any.
    pub const fn last_overlay_outcome(&self) -> Option<&OverlayOutcome> {
        self.last_overlay_outcome.as_ref()
    }

    /// Queues an interactive tool permission request, opening its confirmation overlay immediately
    /// when no other overlay or permission prompt is active.
    pub fn enqueue_permission_request(&mut self, request: PendingPermissionRequest) {
        if request.is_cancelled() {
            return;
        }
        if self.active_permission.is_some() || self.overlay.is_some() {
            self.queued_permissions.push_back(request);
        } else {
            self.activate_permission_request(request);
        }
    }

    /// Returns metadata for the currently active permission confirmation prompt, if any.
    #[must_use]
    pub fn active_permission_prompt(&self) -> Option<(u64, &str, &Value, Option<&str>)> {
        let (id, req) = self.active_permission.as_ref()?;
        Some((*id, &req.tool_name, &req.arguments, req.reason.as_deref()))
    }

    /// Denies and clears any active or queued interactive permission requests.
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

    pub(super) fn resolve_active_permission(&mut self, allowed: bool) {
        if let Some((_, active)) = self.active_permission.take() {
            let decision = if allowed {
                PermissionDecision::Allow
            } else {
                PermissionDecision::Deny
            };
            active.respond(decision);
        }
        self.promote_next_permission();
    }

    pub(super) fn promote_next_permission(&mut self) {
        while let Some(next) = self.queued_permissions.pop_front() {
            if !next.is_cancelled() {
                self.activate_permission_request(next);
                return;
            }
        }
    }

    fn activate_permission_request(&mut self, request: PendingPermissionRequest) {
        self.close_task_preview();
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
            let message = format_permission_prompt(&request);
            Overlay::permission("Permission Required", message)
        };
        self.active_permission = Some((id, request));
        self.open_overlay_with_kind(overlay, OverlayKind::PermissionConfirm);
    }
}

fn accumulate_messages_into_snapshot(messages: &[Message], snapshot: &mut SessionContextSnapshot) {
    const ATTACHMENT_TOKENS: u64 = 256;

    let has_compaction_summary = extract_prior_summary(messages).is_some();
    let mut call_names: HashMap<&str, &str> = HashMap::new();
    let mut loaded_deferred: BTreeSet<&str> = BTreeSet::new();

    for (idx, message) in messages.iter().enumerate() {
        if idx == 0 && has_compaction_summary {
            snapshot.compaction_summary_tokens = estimate_message_tokens(message);
            continue;
        }
        if is_user_turn(message) {
            snapshot.user_turns = snapshot.user_turns.saturating_add(1);
        } else if message.role == Role::Assistant {
            snapshot.assistant_messages = snapshot.assistant_messages.saturating_add(1);
        }

        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    let tokens = estimate_text_tokens(text);
                    match message.role {
                        Role::User => {
                            snapshot.user_tokens = snapshot.user_tokens.saturating_add(tokens);
                        }
                        Role::Assistant => {
                            snapshot.assistant_tokens =
                                snapshot.assistant_tokens.saturating_add(tokens);
                        }
                    }
                }

                ContentBlock::Reasoning { text, .. } => {
                    snapshot.reasoning_tokens = snapshot
                        .reasoning_tokens
                        .saturating_add(estimate_text_tokens(text));
                }

                ContentBlock::RedactedReasoning { data } => {
                    snapshot.reasoning_tokens = snapshot
                        .reasoning_tokens
                        .saturating_add(estimate_text_tokens(data));
                }

                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    call_names.insert(id.as_str(), name.as_str());
                    if name == LOAD_TOOL_SCHEMAS_NAME
                        && let Some(names) = arguments.get("names").and_then(|v| v.as_array())
                    {
                        for item in names.iter().filter_map(|v| v.as_str()) {
                            loaded_deferred.insert(item);
                        }
                    }
                    let tokens = estimate_text_tokens(name)
                        .saturating_add(estimate_text_tokens(&arguments.to_string()));
                    snapshot.assistant_tokens = snapshot.assistant_tokens.saturating_add(tokens);
                }

                ContentBlock::ToolResult {
                    call_id, content, ..
                } => {
                    let tokens = estimate_text_tokens(content);
                    snapshot.tool_output_tokens =
                        snapshot.tool_output_tokens.saturating_add(tokens);
                    snapshot.tool_result_count = snapshot.tool_result_count.saturating_add(1);
                    let tool_name = call_names
                        .get(call_id.as_str())
                        .copied()
                        .unwrap_or("unknown");
                    if snapshot
                        .largest_tool_output
                        .as_ref()
                        .is_none_or(|(_, max_tokens)| tokens > *max_tokens)
                    {
                        snapshot.largest_tool_output = Some((tool_name.to_owned(), tokens));
                    }
                }

                ContentBlock::Attachment { .. } => {
                    snapshot.attachment_tokens =
                        snapshot.attachment_tokens.saturating_add(ATTACHMENT_TOKENS);
                }
            }
        }
    }

    snapshot.deferred_tools_loaded = loaded_deferred.len() as u64;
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
    let mut message =
        "The model is ready to exit Plan mode and switch to Auto mode (enabling mutating tools)."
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

fn format_permission_prompt(request: &PendingPermissionRequest) -> String {
    let mut message = format!("Allow tool `{}` to run?", request.tool_name);
    if let Some(reason) = request.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        message.push_str("\n\n");
        message.push_str(reason.trim());
    }
    if !request.arguments.is_null() && request.arguments != serde_json::json!({}) {
        message.push_str("\n\n`");
        message.push_str(&request.arguments.to_string());
        message.push('`');
    }
    message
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
