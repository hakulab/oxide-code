//! Value types, enums, and internal state wrappers for [`super::App`].

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ox_core::agent::{SteeringMessage, SteeringMode};
use ox_core::client::ReasoningEffort;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ox_core::session::{ForkPoint, SessionEpoch, SessionSummary};
use ox_protocol::display::ToolDisplay;

use super::state::ScrollState;
use crate::diff::DiffScope;
use crate::input::keymap::KeyChord;
use crate::input::overlay::Overlay;
use crate::render::hit_map::HitTarget;
use crate::render::markdown::CodeBlockSnippet;
use crate::render::plugin_view_types::CachedPluginView;

/// Default number of recent turns kept visible when clearing the screen.
pub const DEFAULT_CLEAR_KEEP_TURNS: usize = 2;

/// Confirmation window for double-pressing `Ctrl+C` or `Ctrl+D` to exit.
pub const QUIT_CONFIRM_WINDOW: Duration = Duration::from_millis(2000);

/// Execution status of a tool call displayed in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallStatus {
    /// Tool is currently running.
    Running,
    /// Tool completed successfully with textual output.
    Ok(String),
    /// Tool failed with an error message.
    Error(String),
}

/// A single rendered entry in the conversation transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    /// Prompt submitted by the user.
    User(String),
    /// Reasoning / thinking text streamed by the model.
    Thinking(String),
    /// Markdown response streamed by the model.
    Assistant(String),
    /// Tool invocation and its current status.
    ToolCall {
        /// Tool call identifier from the model.
        id: String,
        /// Tool name.
        name: String,
        /// Serialized tool arguments shown when expanded.
        arguments: String,
        /// Optional single-line header summary from tool invocation.
        summary: Option<String>,
        /// Current execution status.
        status: ToolCallStatus,
        /// Optional structured presentation payload returned by the tool.
        display: Option<ToolDisplay>,
        /// Timestamp when this tool call started, or `None` for replayed history.
        started_at: Option<Instant>,
        /// Elapsed execution duration once finished, or `None` while running or replayed.
        duration: Option<Duration>,
    },
    /// Informational notice or error from the harness.
    System(String),
    /// Formatted Markdown document produced by the harness (for example `/help`).
    Markdown(String),
    /// Local shell command executed via the `!` or `!!` prefix.
    Shell {
        /// Shell command string executed.
        command: String,
        /// Combined stdout and stderr output.
        output: String,
        /// Process exit code, or `None` if terminated by signal or spawn failure.
        exit_code: Option<i32>,
        /// Whether the output was injected into conversation context.
        injected: bool,
    },
}

impl TranscriptEntry {
    /// Returns whether this entry corresponds to a user turn in conversation history.
    #[must_use]
    pub const fn is_user_turn_entry(&self) -> bool {
        matches!(self, Self::User(_) | Self::Shell { injected: true, .. })
    }
}

/// High-level activity state shown in the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppStatus {
    /// Ready for user input.
    Idle,
    /// Waiting for model output or streaming reasoning text.
    Thinking,
    /// Streaming assistant response text.
    Streaming,
    /// Executing a tool call.
    RunningTool(String),
    /// Automatically compacting conversation history.
    Compacting {
        /// One-based attempt number (`1..=max_attempts`).
        attempt: u32,
        /// Maximum number of attempts configured for automatic compaction.
        max_attempts: u32,
    },
}

/// Stable identifier for a background task in the bottom strip and fullscreen preview.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskId {
    /// Background subagent or persistent teammate identified by unique agent name.
    Subagent(String),
    /// Plugin background task identified by `(plugin_name, task_id)`.
    Plugin {
        /// Host-attributed plugin name.
        plugin_name: String,
        /// Plugin-local task identifier.
        task_id: String,
    },
}

/// Execution state of a background task (subagent, teammate, or plugin task) shown in the live
/// status strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    /// Task is actively working (with optional current tool or activity label for subagents).
    Running(String),
    /// Persistent teammate is idle and waiting for input or a peer response.
    Waiting,
    /// Task finished cleanly.
    Completed,
    /// Task was cancelled before completion.
    Cancelled,
    /// Task terminated due to an error or non-zero exit status.
    Failed(String),
}

impl TaskState {
    /// Returns `true` while the task is running or waiting for peer messages.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Running(_) | Self::Waiting)
    }

    /// Returns `true` once the task has reached a terminal state.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        !self.is_active()
    }
}

/// Active automatic restart attempt for a crashed plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRestartStatus {
    /// Plugin manifest name.
    pub plugin: String,
    /// One-based restart attempt number.
    pub attempt: usize,
    /// Maximum restart attempts before marking the plugin unavailable.
    pub max_attempts: usize,
}

/// A staged file attachment displayed as a chip above the input box until submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAttachment {
    /// Compact display label shown in the chip strip.
    pub label: String,
    /// Loaded attachment content block included in the next user message.
    pub block: ContentBlock,
}

/// User prompt submission queued while background plugin loading is still in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSubmit {
    /// Prompt text submitted by the user (may be empty when attachments are present).
    pub text: String,
    /// Staged attachment blocks submitted alongside the prompt.
    pub attachments: Vec<ContentBlock>,
}

/// Kind of background plugin load currently in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginLoadKind {
    /// Initial startup load triggered automatically on TUI entry.
    Startup,
    /// Explicit reload triggered by `/plugin reload`.
    Reload,
}

/// Summary of active hooks and guard rules displayed in the `/mode` overlay.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ModePolicySummary {
    /// Active command and plugin hook descriptions (for example `"PreToolUse [bash]"`).
    pub hooks: Vec<String>,
    /// Active guard rule descriptions (for example `"block-rm (PreToolUse [bash])"`).
    pub guard_rules: Vec<String>,
}

/// Side-effect requested by [`super::App::handle_key`] or [`super::App::handle_mouse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    /// Submit a user prompt and any staged attachments to the agent.
    Submit {
        /// Prompt text submitted by the user (may be empty when attachments are present).
        text: String,
        /// Staged attachment blocks submitted alongside the prompt.
        attachments: Vec<ContentBlock>,
    },
    /// Inject a mid-stream steering message into the active agent run.
    Steer {
        /// Steering payload (text, attachments, or both) submitted by the user.
        message: SteeringMessage,
        /// Delivery mode (`Queue` or `Interrupt`).
        mode: SteeringMode,
    },
    /// Ask an ephemeral read-only side question over the current conversation snapshot.
    AskSideQuestion(String),
    /// Cancel any in-flight `/btw` side question stream.
    CancelSideQuestion,
    /// Rewind the conversation history to before the zero-based `turn_index`.
    Rewind {
        /// Zero-based user turn index to rewind before.
        turn_index: usize,
        /// Whether the input composer was prefilled with the rewound turn's prompt.
        prefill: bool,
    },
    /// Open the current input buffer in an external editor.
    OpenEditor,
    /// Clear and force a full terminal redraw.
    ClearScreen,
    /// Fork the active session, optionally up to a zero-based user turn index.
    Fork(Option<usize>),
    /// Open a new forked side-chat pane or load an existing child session into the pane.
    OpenSideChat {
        /// Optional topic title when forking a new side chat.
        topic: Option<String>,
        /// Existing child session identifier to load into the pane, or `None` to fork from main.
        session_id: Option<String>,
    },
    /// Submit a user prompt inside the concurrent Side Chat pane.
    SubmitSideChat {
        /// Prompt text submitted in the side-chat composer.
        prompt: String,
    },
    /// Cancel any in-flight Side Chat stream.
    CancelSideChat,
    /// Asynchronously refresh the `/diff` side pane using `git`.
    RefreshDiff {
        /// Comparison scope to inspect.
        scope: DiffScope,
        /// Monotonic request generation for stale-result filtering.
        generation: u64,
        /// Whether the user explicitly triggered this refresh (`r` or `/diff refresh`).
        manual: bool,
    },
    /// Cancel a running background task (subagent, teammate, or plugin task).
    CancelTask(TaskId),
    /// Send a follow-up message to an active background subagent or teammate via the mailbox.
    SendSubagentMessage {
        /// Recipient agent name registered in the shared mailbox.
        to: String,
        /// Non-empty message body to deliver.
        body: String,
    },
    /// List direct child side-chat branches of the active session (`/side list`).
    ListSideChats,
    /// List active in-process peers and other live `ox` sessions (`/peers`).
    ListPeers,
    /// Switch the active session to `session_id` and reload its transcript.
    SwitchSession(String),
    /// Fork `session_id` at `at` (optionally overriding the title) and switch to the fork.
    ForkSession {
        /// Source session identifier to fork from.
        session_id: String,
        /// Point in the source session at which to branch.
        at: ForkPoint,
        /// Optional title override for the forked session (`None` inherits the source title).
        title: Option<String>,
    },
    /// Compact conversation history, with an optional focus instruction.
    Compact(Option<String>),
    /// Execute a local shell command via `sh -c` in the active working directory.
    RunShell {
        /// Shell command string to execute.
        command: String,
        /// Whether to inject the output into conversation history.
        inject: bool,
    },
    /// Copy text to the system clipboard via OSC 52.
    CopyToClipboard(String),
    /// Read an image or text from the local OS clipboard.
    PasteClipboard,
    /// Write UTF-8 text content to a file on disk.
    WriteFile {
        /// Destination file path.
        path: PathBuf,
        /// UTF-8 file content to write.
        content: String,
    },
    /// Invoke a plugin-provided slash command asynchronously via `command/invoke`.
    InvokePluginCommand {
        /// Name of the plugin owning the command.
        plugin: String,
        /// Command name without the leading `/`.
        command: String,
        /// Raw argument string passed after the command name.
        args: String,
    },
    /// Restart and reload all configured plugins (`/plugin reload`).
    ReloadPlugins,
    /// Switch the active model for the current session (`/model [name]`, `Alt+M`).
    SwitchModel(String),
    /// Set the active reasoning effort level for the current session (`/effort [level]`, `Alt+T`).
    SetReasoningEffort(ReasoningEffort),
    /// Update the active [`SessionMode`] from direct human input (`Shift+Tab` or `/mode`).
    SetSessionMode(SessionMode),
    /// Interrupt the currently running agent turn without exiting the TUI.
    InterruptTurn,
    /// Suspend the TUI to the background (`SIGTSTP`).
    Suspend,
    /// Exit the TUI cleanly.
    Quit,
}

/// Key that armed the pending quit confirmation hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuitConfirmKey {
    CtrlC,
    CtrlD,
}

impl QuitConfirmKey {
    pub(super) const fn hint_text(self) -> &'static str {
        match self {
            Self::CtrlC => "Press Ctrl+C again to exit",
            Self::CtrlD => "Press Ctrl+D again to exit",
        }
    }
}

/// Armed quit confirmation awaiting a matching second keypress within [`QUIT_CONFIRM_WINDOW`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingQuit {
    pub(super) key: QuitConfirmKey,
    pub(super) armed_at: Instant,
}

/// Active prefix of a multi-key chord sequence awaiting the next key event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingChord {
    pub(super) chords: Vec<KeyChord>,
    pub(super) started_at: Instant,
}

/// Previous left-click target and timestamp used for double-click detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LastClick {
    pub(super) target: HitTarget,
    pub(super) at: Instant,
}

/// State for the fullscreen transcript rewind mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindState {
    /// Zero-based user turn index currently highlighted.
    pub selected_turn: usize,
    /// Total number of user turns in the transcript.
    pub turn_count: usize,
    /// Whether confirming a rewind or fork prefills the input composer with the turn's prompt.
    pub prefill: bool,
    /// Saved `transcript.expanded` state restored when leaving rewind mode.
    pub saved_expanded: bool,
    /// Lines scrolled upward from the bottom of the fullscreen transcript (`0` = bottom).
    pub scroll: Cell<u16>,
    /// Whether the next render should auto-scroll the selected turn into view.
    pub needs_scroll_to_selected: Cell<bool>,
}

/// Target currently loaded in [`ResumeState::preview_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumePreviewTarget {
    /// Active conversation preview for a session.
    Session(String),
    /// Archived pre-compaction epoch preview for a session.
    Epoch {
        /// Identifier of the owning session.
        session_id: String,
        /// One-based chronological epoch index within the session.
        epoch_index: usize,
    },
}

/// State for the fullscreen searchable `/resume` session picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    /// All persisted sessions loaded when opening the picker.
    pub sessions: Vec<SessionSummary>,
    /// Live search query filtering sessions by title, id, model, or working directory.
    pub query: String,
    /// Cursor byte offset within [`Self::query`].
    pub query_cursor: usize,
    /// Index of the currently highlighted row within the visible tree list.
    pub selected: usize,
    /// Whether to show sessions across all projects (`true`) or only the current folder (`false`).
    pub all_projects: bool,
    /// Whether the preview pane is toggled on for narrow terminals (`< 100` cols).
    pub show_preview: bool,
    /// Session identifiers currently expanded in the collapsible history tree.
    pub expanded_sessions: HashSet<String>,
    /// Lazily loaded chronological epochs keyed by session identifier.
    pub cached_epochs: HashMap<String, Vec<SessionEpoch>>,
    /// Session or epoch whose preview is currently cached in [`Self::preview_entries`].
    pub preview_target: Option<ResumePreviewTarget>,
    /// Recent transcript entries cached for the currently selected session or epoch.
    pub preview_entries: Vec<TranscriptEntry>,
    /// Vertical scroll offset in lines from the top of the preview pane (`0` = top).
    pub preview_scroll: Cell<u16>,
    /// Number of rows visible in the list viewport, updated on each render.
    pub list_page_size: Cell<usize>,
    /// Session identifier awaiting inline `y/n` delete confirmation, if any.
    pub confirm_delete: Option<String>,
    /// Active inline rename `(session_id, draft_title)`, if any.
    pub renaming: Option<(String, String)>,
    /// Cursor byte offset within the active inline rename draft.
    pub rename_cursor: usize,
    /// Transient footer notice (for example when blocking active-session delete).
    pub notice: Option<String>,
}

/// State for the fullscreen interactive plugin view mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginViewState {
    /// Name of the plugin that produced the view.
    pub plugin_name: String,
    /// Slash command name without the leading `/` used to refresh or re-filter.
    pub command_name: String,
    /// Sanitized and pre-parsed multi-tab view payload.
    pub view: CachedPluginView,
    /// Raw command arguments used to produce this view (replayed on refresh and resize).
    pub last_args: String,
    /// Terminal `(width, height)` for which the cached lines were rendered.
    pub rendered_viewport: (u16, u16),
    /// Monotonic generation counter incremented on each view update for stale-resize filtering.
    pub generation: u64,
    /// Zero-based index of the active tab within `view.tabs`.
    pub active_tab: usize,
    /// Vertical scroll offset in lines from the top of the body viewport (`0` = top).
    pub scroll_offset: u16,
    /// Maximum valid scroll offset computed during the last render frame.
    pub(crate) max_scroll: Cell<u16>,
    /// Number of body rows visible in the viewport, updated on each render.
    pub(crate) viewport_height: Cell<u16>,
}

/// Active right-hand side pane kind sharing the split-pane layout infrastructure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidePane {
    /// Concurrent multi-turn Side Chat pane (~42% width on wide terminals).
    Chat,
    /// Narrow in-TUI git diff inspector sidebar (~33% width, bounded by min/max columns).
    Diff,
}

/// Focused interactive region in the normal (non-fullscreen, non-overlay) layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NormalFocus {
    /// Main prompt composer.
    #[default]
    Composer,
    /// Concurrent Side Chat pane.
    SideChat,
    /// Right-hand `/diff` side pane.
    DiffPane,
    /// Bottom background task strip.
    TaskStrip,
}

/// Active keyboard focus target resolved by precedence (`Fullscreen > Overlay > Normal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    /// Active fullscreen mode (`Rewind`, `Resume`, `PluginView`, or `TaskPreview`).
    Fullscreen,
    /// Active inline overlay above the composer.
    Overlay,
    /// Normal layout focus target.
    Normal(NormalFocus),
}

/// State for the fullscreen live background task preview mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPreviewState {
    /// Stable identifier of the currently viewed [`super::BackgroundTaskRecord`].
    pub task_id: TaskId,
    /// Bottom-anchored vertical scroll offset and rendered viewport height.
    pub scroll: ScrollState,
    /// Whether tool call outputs, shell outputs, and thinking blocks are expanded inside this
    /// preview.
    pub expanded: bool,
    /// Inline follow-up message draft (`Some(draft)` while composing a mailbox message via `m`
    /// for an active subagent).
    pub message_draft: Option<String>,
    /// Cursor byte offset within [`Self::message_draft`].
    pub message_cursor: usize,
    /// Transient footer notice (for example delivery confirmation or error).
    pub notice: Option<String>,
}

/// Active fullscreen mode replacing the normal layout slots.
#[derive(Debug, Clone, PartialEq)]
pub enum FullscreenMode {
    /// Fullscreen transcript navigator for `/rewind` and `Esc Esc`.
    Rewind(RewindState),
    /// Fullscreen searchable session picker for `/resume`.
    Resume(ResumeState),
    /// Fullscreen interactive declarative view returned by a plugin slash command.
    PluginView(PluginViewState),
    /// Fullscreen live transcript / output preview for a background subagent, teammate, or plugin
    /// task.
    TaskPreview(TaskPreviewState),
}

/// Purpose-specific metadata attached to an active [`Overlay`].
#[derive(Debug, Clone)]
pub(super) enum OverlayKind {
    Generic,
    ReverseSearch,
    CopyCodeBlock { blocks: Vec<CodeBlockSnippet> },
    SideQuestion,
    SideChatList { session_ids: Vec<String> },
    ModelPicker { model_keys: Vec<String> },
    EffortPicker { levels: Vec<ReasoningEffort> },
    SessionModeSelect,
    PermissionConfirm,
}

/// Active inline overlay paired with its completion handler metadata.
#[derive(Debug, Clone)]
pub(super) struct ActiveOverlay {
    pub(super) overlay: Overlay,
    pub(super) kind: OverlayKind,
}
