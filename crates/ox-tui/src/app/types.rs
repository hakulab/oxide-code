//! Value types, enums, and internal state wrappers for [`super::App`].

use std::borrow::Borrow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::KeyModifiers;
use ox_core::agent::{SteeringMessage, SteeringMode};
use ox_core::client::ReasoningEffort;
use ox_core::message::{BackgroundNotification, ContentBlock};
use ox_core::permissions::SessionMode;
use ox_core::session::{
    ConflictPolicy, FileRestorePlan, ForkPoint, SessionArchiveFilter, SessionEpoch, SessionSummary,
};
use ox_protocol::display::ToolDisplay;
use ox_protocol::plugin::{HostListCommandsResult, HostSelectParams, HostSelectResult};
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use tokio::sync::oneshot;

use super::dock::DockSlot;
use super::state::{ExpandState, ScrollState, TopScrollState};
use crate::diff::DiffScope;
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::{Overlay, PaletteTarget};
use crate::notices::NoticeSeverity;
use crate::render::hit_map::HitTarget;
use crate::render::markdown::CodeBlockSnippet;
use crate::render::plugin_view_types::CachedPluginView;
use crate::style::config::{TuiConfig, TuiGlyphsConfig, format_attachment_chip};
use crate::style::theme::{Theme, ThemeEntry};

pub const DEFAULT_CLEAR_KEEP_TURNS: usize = 2;

pub const QUIT_CONFIRM_WINDOW: Duration = Duration::from_millis(2000);

pub const DETACH_CONFIRM_WINDOW: Duration = Duration::from_millis(2000);

pub const CODE_BLOCK_COPIED_TTL: Duration = Duration::from_secs(2);

pub const PERMISSION_TYPING_RECENCY: Duration = Duration::from_millis(1000);

pub const PERMISSION_GUARD_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DaemonModelOption {
    pub(crate) value: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) display_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeBlockSurface {
    Transcript,
    SideChat,
    TaskPreview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeBlockId {
    pub surface: CodeBlockSurface,
    pub entry_idx: usize,
    pub block_idx: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CopiedCodeBlock {
    pub(super) block: CodeBlockId,
    pub(super) expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallStatus {
    /// Optional sanitized single-line live progress detail while the tool runs.
    Running(Option<String>),
    Ok(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserMessagePart {
    Text(String),
    Attachment {
        index: usize,
        media_type: String,
        filename: Option<String>,
    },
}

impl UserMessagePart {
    fn byte_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Attachment {
                media_type,
                filename,
                ..
            } => media_type.len() + filename.as_deref().map_or(0, str::len),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserMessage {
    parts: Vec<UserMessagePart>,
}

impl UserMessage {
    #[must_use]
    pub fn from_text(text: String) -> Self {
        if text.is_empty() {
            Self::default()
        } else {
            Self {
                parts: vec![UserMessagePart::Text(text)],
            }
        }
    }

    #[must_use]
    pub fn from_blocks(blocks: &[ContentBlock]) -> Self {
        Self::from_blocks_starting_at(blocks, 1)
    }

    #[must_use]
    pub(crate) fn from_blocks_starting_at(blocks: &[ContentBlock], start_index: usize) -> Self {
        let mut parts: Vec<UserMessagePart> = Vec::new();
        let mut next_index = start_index;
        for_each_spaced_block(blocks, |item| match item {
            SpacedBlock::Text(text) => match parts.last_mut() {
                Some(UserMessagePart::Text(prev)) => prev.push_str(text),
                _ => parts.push(UserMessagePart::Text(text.to_owned())),
            },
            SpacedBlock::Attachment(ContentBlock::Attachment {
                media_type,
                filename,
                ..
            }) => {
                let index = next_index;
                next_index += 1;
                parts.push(UserMessagePart::Attachment {
                    index,
                    media_type: media_type.clone(),
                    filename: filename.clone(),
                });
            }
            SpacedBlock::Attachment(_) => {}
        });
        Self { parts }
    }

    #[must_use]
    pub(crate) fn attachment_count(&self) -> usize {
        self.parts
            .iter()
            .filter(|part| matches!(part, UserMessagePart::Attachment { .. }))
            .count()
    }

    #[must_use]
    pub fn parts(&self) -> &[UserMessagePart] {
        &self.parts
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                UserMessagePart::Text(text) => out.push_str(text),
                UserMessagePart::Attachment {
                    index,
                    media_type,
                    filename,
                } => {
                    let chip =
                        format_attachment_chip(media_type, filename.as_deref(), *index, None);
                    out.push_str(&chip);
                }
            }
        }
        out
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.parts.iter().map(UserMessagePart::byte_len).sum()
    }

    pub fn truncate_to_bytes(&mut self, max_bytes: usize) {
        let total = self.byte_len();
        if total <= max_bytes {
            return;
        }
        let mut excess = total - max_bytes;
        let mut drop_count = 0usize;
        for part in &mut self.parts {
            if excess == 0 {
                break;
            }
            let len = part.byte_len();
            if len <= excess {
                excess -= len;
                drop_count += 1;
            } else {
                match part {
                    UserMessagePart::Text(text) => {
                        let start = text.ceil_char_boundary(excess);
                        text.drain(..start);
                        excess = 0;
                    }
                    UserMessagePart::Attachment { .. } => {
                        drop_count += 1;
                        excess = 0;
                    }
                }
            }
        }
        if drop_count > 0 {
            self.parts.drain(..drop_count);
        }
        self.parts
            .retain(|part| !matches!(part, UserMessagePart::Text(text) if text.is_empty()));
    }
}

impl From<String> for UserMessage {
    fn from(text: String) -> Self {
        Self::from_text(text)
    }
}

impl From<&str> for UserMessage {
    fn from(text: &str) -> Self {
        Self::from_text(text.to_owned())
    }
}

pub(crate) enum SpacedBlock<'a, B> {
    Text(&'a str),
    Attachment(B),
}

pub(crate) fn for_each_spaced_block<B: Borrow<ContentBlock>>(
    blocks: impl IntoIterator<Item = B>,
    mut visit: impl FnMut(SpacedBlock<'_, B>),
) {
    #[derive(Clone, Copy)]
    enum Prev {
        None,
        Text {
            ends_newline: bool,
            ends_whitespace: bool,
        },
        Attachment,
    }

    let mut prev = Prev::None;
    for block in blocks {
        match block.borrow() {
            ContentBlock::Text { text, .. } => {
                if text.is_empty() {
                    continue;
                }
                match prev {
                    Prev::Text {
                        ends_newline: false,
                        ..
                    } if !text.starts_with('\n') => visit(SpacedBlock::Text("\n")),
                    Prev::Attachment if !text.chars().next().is_some_and(char::is_whitespace) => {
                        visit(SpacedBlock::Text(" "));
                    }
                    _ => {}
                }
                let ends_newline = text.ends_with('\n');
                let ends_whitespace = text.chars().next_back().is_some_and(char::is_whitespace);
                visit(SpacedBlock::Text(text));
                prev = Prev::Text {
                    ends_newline,
                    ends_whitespace,
                };
            }
            ContentBlock::Attachment { .. } => {
                match prev {
                    Prev::Text {
                        ends_whitespace: false,
                        ..
                    }
                    | Prev::Attachment => visit(SpacedBlock::Text(" ")),
                    Prev::None
                    | Prev::Text {
                        ends_whitespace: true,
                        ..
                    } => {}
                }
                visit(SpacedBlock::Attachment(block));
                prev = Prev::Attachment;
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    User(UserMessage),
    Thinking(String),
    Assistant(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
        summary: Option<String>,
        status: ToolCallStatus,
        display: Option<ToolDisplay>,
        /// `None` for replayed history.
        started_at: Option<Instant>,
        /// `None` while running or replayed.
        duration: Option<Duration>,
    },
    System(String),
    Shell {
        command: String,
        output: String,
        /// `None` if terminated by signal or spawn failure.
        exit_code: Option<i32>,
        injected: bool,
    },
    CompactionSummary {
        summary: String,
        archived_session_id: Option<String>,
        archived_seq_range: Option<(i64, i64)>,
    },
    BackgroundNotification {
        notifications: Vec<BackgroundNotification>,
    },
    Recap {
        content: String,
    },
}

impl TranscriptEntry {
    #[must_use]
    pub const fn is_user_turn_entry(&self) -> bool {
        matches!(
            self,
            Self::User(_)
                | Self::BackgroundNotification { .. }
                | Self::Shell { injected: true, .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppStatus {
    Idle,
    Thinking,
    Streaming,
    RunningTool(String),
    Compacting {
        /// One-based (`1..=max_attempts`).
        attempt: u32,
        max_attempts: u32,
        /// `true` for standalone `/compact`, `false` for mid-turn auto-compaction.
        manual: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskId {
    Subagent(String),
    Plugin {
        plugin_name: String,
        task_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    /// Carries an optional current tool or activity label for subagents.
    Running(String),
    /// Persistent teammate idle and waiting for input or a peer response.
    Waiting,
    Completed,
    Cancelled,
    Failed(String),
}

impl TaskState {
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Running(_) | Self::Waiting)
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        !self.is_active()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRestartStatus {
    pub plugin: String,
    /// One-based restart attempt number.
    pub attempt: usize,
    pub max_attempts: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSubmit {
    pub content: Vec<ContentBlock>,
    pub context_tags: Vec<String>,
    pub display_content: Option<Vec<ContentBlock>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingCompact {
    pub(crate) focus: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginLoadKind {
    Startup,
    Reload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    Submit {
        content: Vec<ContentBlock>,
        context_tags: Vec<String>,
        display_content: Option<Vec<ContentBlock>>,
    },
    Steer {
        message: SteeringMessage,
        mode: SteeringMode,
    },
    RecallPendingSteering,
    PromotePendingSteering,
    AskSideQuestion(String),
    CancelSideQuestion,
    Rewind {
        /// Zero-based user turn index to rewind before.
        turn_index: usize,
        /// When `true`, prefill the composer with the rewound turn's prompt.
        prefill: bool,
    },
    ExecuteRewind {
        /// Zero-based user turn index to rewind before.
        turn_index: usize,
        /// When `true`, prefill the composer with the rewound turn's prompt.
        prefill: bool,
        /// Whether to rewind chat history, restore files, or both.
        mode: RewindMode,
        /// Policy for handling external filesystem drift conflicts.
        conflict_policy: ConflictPolicy,
    },
    OpenEditor,
    Clear,
    ClearScreen,
    Fork {
        /// Optional zero-based user turn index to fork up to, or `None` for the session head.
        turn_index: Option<usize>,
        /// Optional composer content blocks to prefill after switching to the forked session.
        prefill: Option<Vec<ContentBlock>>,
    },
    OpenSideChat {
        topic: Option<String>,
        /// Existing child session to load, or `None` to fork from main.
        session_id: Option<String>,
    },
    SubmitSideChat {
        prompt: String,
    },
    CancelSideChat,
    CloseSideChat {
        session_id: Option<String>,
    },
    RefreshDiff {
        scope: DiffScope,
        /// Monotonic generation for dropping stale async results.
        generation: u64,
        /// When `true`, errors surface as a notice.
        manual: bool,
    },
    CancelTask(TaskId),
    SendSubagentMessage {
        to: String,
        body: String,
    },
    ListSideChats,
    ListPeers,
    ArchiveSession,
    SwitchSession(String),
    ForkSession {
        session_id: String,
        at: ForkPoint,
        /// `None` inherits the source title.
        title: Option<String>,
    },
    Compact(Option<String>),
    RequestRecap {
        manual: bool,
    },
    RunShell {
        command: String,
        inject: bool,
    },
    CopyToClipboard(String),
    CopyCodeBlock {
        block: CodeBlockId,
        text: String,
    },
    PasteClipboard,
    WriteFile {
        path: PathBuf,
        content: String,
    },
    InvokePluginCommand {
        plugin: String,
        /// Command name without the leading `/`.
        command: String,
        args: String,
    },
    ReloadPlugins,
    /// Restart and reload a single plugin by manifest or config name.
    ReloadPlugin(String),
    /// Restart a single sub-service managed by `plugin`, falling back to reloading `plugin`.
    RestartPluginService {
        plugin: String,
        service: String,
    },
    RunDoctor {
        /// Monotonic generation for dropping stale async results.
        generation: u64,
    },
    AuthLogin {
        provider: Option<String>,
        device: bool,
        no_browser: bool,
    },
    CancelAuthLogin,
    SwitchModel(String),
    /// Switch to the named profile, or clear back to base config when `None`.
    SwitchProfile(Option<String>),
    SetReasoningEffort(ReasoningEffort),
    SetMaxParallelToolCalls(Option<usize>),
    SetSessionMode(SessionMode),
    SetMouseCapture(bool),
    DetachRunningTask,
    DetachSession,
    FetchDaemonSessions,
    InterruptTurn,
    Suspend,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuitConfirmKey {
    CtrlC,
    CtrlD,
}

impl QuitConfirmKey {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::CtrlC => "Ctrl+C",
            Self::CtrlD => "Ctrl+D",
        }
    }

    pub(super) const fn hint_text(self) -> &'static str {
        match self {
            Self::CtrlC => "Press Ctrl+C again to exit",
            Self::CtrlD => "Press Ctrl+D again to exit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingQuit {
    pub(super) key: QuitConfirmKey,
    pub(super) armed_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingChord {
    pub(super) chords: Vec<KeyChord>,
    pub(super) started_at: Instant,
    pub(super) timeout: Duration,
    pub(super) fallback: Option<CommandId>,
    pub(super) is_detach_confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LastClick {
    pub(super) target: HitTarget,
    pub(super) at: Instant,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) enum MouseGesture {
    #[default]
    Idle,
    PendingClick {
        anchor: Position,
        region: Rect,
        modifiers: KeyModifiers,
    },
    Selecting {
        anchor: Position,
        focus: Position,
        region: Rect,
    },
    DraggingDivider {
        slot: DockSlot,
        container: Rect,
        start_pos: u16,
        initial_ratio: f32,
        moved: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindMode {
    ChatAndFiles,
    ChatOnly,
    FilesOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindState {
    /// Zero-based user turn index.
    pub selected_turn: usize,
    pub turn_count: usize,
    pub prefill: bool,
    pub expand: ExpandState,
    /// Distinct modified file counts for each active user turn.
    pub per_turn_file_counts: Vec<usize>,
    /// Cumulative distinct modified file counts from each active user turn to session head.
    pub cumulative_file_counts: Vec<usize>,
    /// Lines scrolled upward from the bottom (`0` = bottom).
    pub scroll: Cell<u16>,
    pub needs_scroll_to_selected: Cell<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumePreviewTarget {
    Session(String),
    Epoch {
        session_id: String,
        /// One-based chronological epoch index.
        epoch_index: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveSessionBadge {
    pub(crate) state: String,
    pub(crate) attached_clients: usize,
}

impl LiveSessionBadge {
    #[must_use]
    pub(crate) fn label(&self, ascii: bool) -> &'static str {
        match self.state.as_str() {
            "running" => {
                if ascii {
                    "* running"
                } else {
                    "● running"
                }
            }
            "waiting_permission" | "waiting_elicitation" => {
                if ascii {
                    "|| permission"
                } else {
                    "⏸ permission"
                }
            }
            _ => {
                if ascii {
                    "* live"
                } else {
                    "● live"
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub sessions: Vec<SessionSummary>,
    pub(crate) live_sessions: HashMap<String, LiveSessionBadge>,
    pub query: String,
    /// Cursor byte offset within [`Self::query`].
    pub query_cursor: usize,
    pub selected: usize,
    /// `(raw, normalized)` working directory captured when the picker opened.
    pub(crate) cwd_scope: Option<(String, String)>,
    /// `true` for all projects, `false` for the current folder.
    pub all_projects: bool,
    /// Archive visibility filter for the picker.
    pub archive_filter: SessionArchiveFilter,
    pub show_preview: bool,
    pub expanded_sessions: HashSet<String>,
    pub cached_epochs: HashMap<String, Vec<SessionEpoch>>,
    pub preview_target: Option<ResumePreviewTarget>,
    pub preview_entries: Vec<TranscriptEntry>,
    pub preview_scroll: TopScrollState,
    pub list_page_size: Cell<usize>,
    pub confirm_delete: Option<String>,
    /// `(session_id, draft_title)` while an inline rename is active.
    pub renaming: Option<(String, String)>,
    /// Cursor byte offset within the active rename draft.
    pub rename_cursor: usize,
    pub notice: Option<LocalNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginViewState {
    pub plugin_name: String,
    /// Slash command name without the leading `/`.
    pub command_name: String,
    pub view: CachedPluginView,
    pub last_args: String,
    /// Terminal `(width, height)` for which the cached lines were rendered.
    pub rendered_viewport: (u16, u16),
    /// Terminal `(width, height)` of an in-flight resize refresh, if any.
    pub requested_viewport: Option<(u16, u16)>,
    /// Computed inner body `(width, height)` for which the cached lines were rendered.
    pub(crate) rendered_body_size: (u16, u16),
    /// Computed inner body `(width, height)` of an in-flight resize refresh, if any.
    pub(crate) requested_body_size: Option<(u16, u16)>,
    /// Monotonic generation for dropping stale resize results.
    pub generation: u64,
    /// Zero-based index into `view.tabs`.
    pub active_tab: usize,
    pub scroll: TopScrollState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NormalFocus {
    #[default]
    Primary,
    Dock(DockSlot),
    TaskStrip,
}

/// Active keyboard focus target (`Fullscreen > Overlay > Normal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    Fullscreen,
    Overlay,
    Normal(NormalFocus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPreviewState {
    pub task_id: TaskId,
    pub scroll: ScrollState,
    pub expand: ExpandState,
    pub notice: Option<LocalNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNotice {
    pub severity: NoticeSeverity,
    pub message: String,
}

impl LocalNotice {
    pub fn new(severity: NoticeSeverity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeSurface {
    Fullscreen,
    Sessions,
    PluginView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullscreenNotice {
    pub(crate) surface: NoticeSurface,
    pub severity: NoticeSeverity,
    pub message: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryViewerSource {
    Transcript,
    SideChat,
    TaskPreview,
    Rewind,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EntryViewerCacheKey {
    pub(crate) width: u16,
    pub(crate) theme: Theme,
    pub(crate) glyphs: TuiGlyphsConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CachedEntryViewerLines {
    pub(crate) key: EntryViewerCacheKey,
    pub(crate) lines: Vec<Line<'static>>,
}

#[derive(Debug, Default)]
pub(crate) struct ViewerLinesCache(RefCell<Option<Box<CachedEntryViewerLines>>>);

impl ViewerLinesCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn borrow(&self) -> std::cell::Ref<'_, Option<Box<CachedEntryViewerLines>>> {
        self.0.borrow()
    }

    pub(crate) fn borrow_mut(&self) -> std::cell::RefMut<'_, Option<Box<CachedEntryViewerLines>>> {
        self.0.borrow_mut()
    }
}

impl Clone for ViewerLinesCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for ViewerLinesCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryViewerState {
    pub source: EntryViewerSource,
    pub entry_idx: usize,
    pub entry: TranscriptEntry,
    pub scroll: TopScrollState,
    pub(crate) return_to: Option<Box<FullscreenMode>>,
    pub(crate) cache: ViewerLinesCache,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FullscreenMode {
    Rewind(RewindState),
    TaskPreview(TaskPreviewState),
    EntryViewer(EntryViewerState),
}

impl FullscreenMode {
    #[must_use]
    pub(crate) fn is_rewind_active(&self) -> bool {
        match self {
            Self::Rewind(_) => true,
            Self::EntryViewer(state) => {
                matches!(state.return_to.as_deref(), Some(Self::Rewind(_)))
            }
            Self::TaskPreview(_) => false,
        }
    }
}

/// Snapshot of theme state captured when opening `/theme` so `Esc` can revert live previews.
#[derive(Debug, Clone)]
pub(super) struct ThemeRestore {
    pub(super) theme: Theme,
    pub(super) theme_name: String,
    pub(super) tui_config: TuiConfig,
}

/// Interactive UI request forwarded from a plugin host callback (`host/select`,
/// `host/list_commands`) to the TUI event loop.
#[derive(Debug)]
pub enum PendingPluginUiRequest {
    /// Present an inline single-choice picker overlay and reply with the user's selection.
    Select {
        params: HostSelectParams,
        reply_tx: oneshot::Sender<HostSelectResult>,
    },
    /// Return the live slash-command and keymap-action catalog.
    ListCommands {
        reply_tx: oneshot::Sender<HostListCommandsResult>,
    },
}

#[derive(Debug)]
pub(super) enum OverlayKind {
    Generic,
    Palette {
        targets: Vec<PaletteTarget>,
    },
    HostSelect {
        item_ids: Vec<String>,
        reply_tx: oneshot::Sender<HostSelectResult>,
    },
    ReverseSearch {
        raw_entries: Vec<String>,
        all_projects: bool,
    },
    CopyCodeBlock {
        blocks: Vec<CodeBlockSnippet>,
    },
    SideQuestion,
    SideChatList {
        session_ids: Vec<String>,
    },
    ModelPicker {
        model_keys: Vec<String>,
    },
    ProfilePicker {
        profile_names: Vec<Option<String>>,
    },
    EffortPicker {
        levels: Vec<ReasoningEffort>,
    },
    ThemePicker {
        entries: Vec<ThemeEntry>,
        previous: Box<ThemeRestore>,
        previewed_index: Option<usize>,
    },
    SessionModeSelect {
        modes: Vec<SessionMode>,
    },
    RewindModeSelect {
        turn_index: usize,
        prefill: bool,
        plan: FileRestorePlan,
    },
    RewindConflictConfirm {
        turn_index: usize,
        prefill: bool,
        mode: RewindMode,
    },
    PermissionConfirm {
        guard_until: Option<Instant>,
    },
    QuitConfirm,
    PluginInspector,
    DoctorInspector,
    ContextBreakdown,
}

#[derive(Debug)]
pub(super) struct ActiveOverlay {
    pub(super) overlay: Overlay,
    pub(super) kind: OverlayKind,
}
