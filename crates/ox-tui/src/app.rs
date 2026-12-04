//! Pure Elm / TEA-style state machine for the terminal UI.

mod dispatch;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::mpsc;

use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::Usage;
use ox_core::config::AttachmentsConfig;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::plugin::{PluginClient, PluginCommandContext, PluginHint};
use ox_core::session::is_user_turn;
use ox_core::skills::SkillRegistry;
use ox_core::state::{StateStore, now_millis};

use crate::hints::{ActiveHint, HintContext, HintEngine};
use crate::input::command::{CommandRegistry, StatsRange};
use crate::input::keymap::{CommandId, KeyChord, Keymap};
use crate::input::overlay::{Overlay, OverlayOutcome, PaletteEntry, PaletteTarget};
use crate::input::paste::PasteStore;
use crate::input::text_input::TextInput;
use crate::input::trigger::ActiveTrigger;
use crate::render::markdown::{CodeBlockSnippet, MarkdownCache};
use crate::render::statusline::{StatusContext, StatusLineConfig, StatusLineInput};
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme};

/// Default number of recent turns kept visible when clearing the screen.
pub const DEFAULT_CLEAR_KEEP_TURNS: usize = 2;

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
        /// Current execution status.
        status: ToolCallStatus,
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
}

/// Execution state of an active subagent shown in the live status strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentState {
    /// Subagent is actively working on a task or tool call.
    Running(String),
    /// Subagent is idle and waiting for input or a peer response.
    Waiting,
}

/// Status entry for an active subagent displayed above the input box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentStatus {
    /// Stable subagent identifier.
    pub id: String,
    /// Human-readable role label.
    pub role: String,
    /// Current execution state.
    pub state: SubagentState,
}

/// A staged file attachment displayed as a chip above the input box until submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAttachment {
    /// Compact display label shown in the chip strip.
    pub label: String,
    /// Loaded attachment content block included in the next user message.
    pub block: ContentBlock,
}

/// Side-effect requested by [`App::handle_key`].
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
        /// Steering text submitted by the user.
        text: String,
        /// Delivery mode (`Queue` or `Interrupt`).
        mode: SteeringMode,
    },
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
    /// Compact conversation history, with an optional focus instruction.
    Compact(Option<String>),
    /// Execute a local shell command via `sh -c` in the active working directory.
    RunShell {
        /// Shell command string to execute.
        command: String,
        /// Whether to inject the output into conversation history.
        inject: bool,
    },
    /// Query and display usage statistics for the selected time window.
    ShowStats(StatsRange),
    /// Copy text to the system clipboard via OSC 52.
    CopyToClipboard(String),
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
    /// Exit the TUI cleanly.
    Quit,
}

/// Active prefix of a multi-key chord sequence awaiting the next key event.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingChord {
    chords: Vec<KeyChord>,
    started_at: Instant,
}

/// Purpose-specific metadata attached to an active [`Overlay`].
#[derive(Debug, Clone)]
enum OverlayKind {
    Generic,
    ReverseSearch,
    RewindPicker { prefill: bool },
    CopyCodeBlock { blocks: Vec<CodeBlockSnippet> },
}

/// Active inline overlay paired with its completion handler metadata.
#[derive(Debug, Clone)]
struct ActiveOverlay {
    overlay: Overlay,
    kind: OverlayKind,
}

/// State of the interactive terminal UI.
#[derive(Debug)]
pub struct App {
    model: String,
    model_display_name: Option<String>,
    provider: Option<String>,
    session_id: Option<String>,
    state_store: Option<Arc<Mutex<StateStore>>>,
    entries: Vec<TranscriptEntry>,
    visible_start: usize,
    hidden_turns: usize,
    clear_keep_turns: usize,
    messages: Vec<Message>,
    input: TextInput,
    paste_store: PasteStore,
    pending_attachments: Vec<PendingAttachment>,
    attachment_max_bytes: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    history_draft: Option<String>,
    scroll: u16,
    status: AppStatus,
    usage: Usage,
    latest_context_tokens: u64,
    context_window: Option<u64>,
    cwd: Option<String>,
    expanded: bool,
    theme: Theme,
    tui_config: TuiConfig,
    statusline: StatusLineConfig,
    external_statusline: Option<String>,
    command_segment_outputs: BTreeMap<Vec<String>, String>,
    keymap: Keymap,
    pending_chord: Option<PendingChord>,
    commands: CommandRegistry,
    plugins: Vec<Arc<PluginClient>>,
    skills: Option<Arc<SkillRegistry>>,
    active_trigger: Option<ActiveTrigger>,
    cached_trigger_files: Option<Vec<String>>,
    overlay: Option<ActiveOverlay>,
    last_overlay_outcome: Option<OverlayOutcome>,
    subagents: Vec<SubagentStatus>,
    hint_engine: HintEngine,
    plugin_hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    markdown_caches: RefCell<Vec<MarkdownCache>>,
    should_quit: bool,
}

impl App {
    /// Creates a new idle [`App`] for `model`.
    pub fn new(model: impl Into<String>) -> Self {
        let tui_config = TuiConfig::default();
        let hint_engine = HintEngine::new(tui_config.hints);
        Self {
            model: model.into(),
            model_display_name: None,
            provider: None,
            session_id: None,
            state_store: None,
            entries: Vec::new(),
            visible_start: 0,
            hidden_turns: 0,
            clear_keep_turns: DEFAULT_CLEAR_KEEP_TURNS,
            messages: Vec::new(),
            input: TextInput::default(),
            paste_store: PasteStore::default(),
            pending_attachments: Vec::new(),
            attachment_max_bytes: AttachmentsConfig::default().max_bytes,
            history: Vec::new(),
            history_index: None,
            history_draft: None,
            scroll: 0,
            status: AppStatus::Idle,
            usage: Usage::default(),
            latest_context_tokens: 0,
            context_window: None,
            cwd: None,
            expanded: false,
            theme: Theme::default(),
            tui_config,
            statusline: StatusLineConfig::default(),
            external_statusline: None,
            command_segment_outputs: BTreeMap::new(),
            keymap: Keymap::default(),
            pending_chord: None,
            commands: CommandRegistry::with_builtins(),
            plugins: Vec::new(),
            skills: None,
            active_trigger: None,
            cached_trigger_files: None,
            overlay: None,
            last_overlay_outcome: None,
            subagents: Vec::new(),
            hint_engine,
            plugin_hint_rx: None,
            markdown_caches: RefCell::new(Vec::new()),
            should_quit: false,
        }
    }

    /// Sets a human-friendly model display name shown in the TUI statusline and header.
    #[must_use]
    pub fn with_model_display_name(mut self, name: impl Into<String>) -> Self {
        self.model_display_name = Some(name.into());
        self
    }

    /// Sets the provider name recorded alongside usage events.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// Sets the active session identifier recorded alongside usage events.
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Attaches a shared [`StateStore`] for recording turn usage and serving `/stats`.
    #[must_use]
    pub fn with_state_store(mut self, store: Arc<Mutex<StateStore>>) -> Self {
        if let Ok(guard) = store.lock() {
            self.hint_engine.load_from_store(&guard);
        }
        self.state_store = Some(store);
        self
    }

    /// Updates the active session identifier (for example after `/fork`).
    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = Some(session_id.into());
    }

    /// Returns the configured provider name, if any.
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    /// Returns the active session identifier, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Returns the shared [`StateStore`], if attached.
    pub fn state_store(&self) -> Option<&Arc<Mutex<StateStore>>> {
        self.state_store.as_ref()
    }

    /// Returns the filesystem path of the attached [`StateStore`], if file-backed.
    #[must_use]
    pub fn state_db_path(&self) -> Option<PathBuf> {
        let store = self.state_store.as_ref()?;
        let guard = store.lock().ok()?;
        guard.path().map(Path::to_path_buf)
    }

    /// Attaches active [`PluginClient`]s and registers their advertised slash commands and hints.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<Arc<PluginClient>>) -> Self {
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
        self.plugins = plugins;
        self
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

    /// Takes the dynamic plugin hint receiver for polling in the TUI event loop.
    pub fn take_plugin_hint_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<(String, PluginHint)>> {
        self.plugin_hint_rx.take()
    }

    /// Validates, sanitizes, and queues a dynamic plugin hint for the next evaluation.
    pub fn push_plugin_hint(
        &mut self,
        plugin_name: &str,
        hint: &PluginHint,
    ) -> Result<(), &'static str> {
        self.hint_engine.push_plugin_hint(plugin_name, hint)
    }

    /// Finds an attached [`PluginClient`] by its manifest name.
    #[must_use]
    pub fn plugin_by_name(&self, name: &str) -> Option<Arc<PluginClient>> {
        self.plugins
            .iter()
            .find(|client| client.manifest().name == name)
            .cloned()
    }

    /// Builds a [`PluginCommandContext`] from the current application state.
    #[must_use]
    pub fn plugin_command_context(&self) -> PluginCommandContext {
        PluginCommandContext {
            state_db_path: self.state_db_path(),
            session_id: self.session_id.clone(),
            cwd: self.cwd.as_deref().map(PathBuf::from),
            model: Some(self.model.clone()),
            provider: self.provider.clone(),
        }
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

    /// Returns the currently active contextual hint, if any.
    #[must_use]
    pub const fn active_hint(&self) -> Option<&ActiveHint> {
        self.hint_engine.active()
    }

    /// Returns a mutable reference to the contextual [`HintEngine`].
    pub const fn hint_engine_mut(&mut self) -> &mut HintEngine {
        &mut self.hint_engine
    }

    /// Evaluates contextual hints against the current TUI state.
    pub fn evaluate_hints(&mut self) {
        let turn_count = self.messages.iter().filter(|msg| is_user_turn(msg)).count();
        let has_tool_error = self.entries.iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::ToolCall {
                    status: ToolCallStatus::Error(_),
                    ..
                }
            )
        });
        let has_collapsed_tools = !self.expanded
            && self
                .entries
                .iter()
                .any(|entry| matches!(entry, TranscriptEntry::ToolCall { .. }));
        let has_long_input = self.input.as_str().chars().count()
            >= self.tui_config.input.paste.fold_chars
            || self.input.as_str().lines().count() >= self.tui_config.input.paste.fold_lines;

        let ctx = HintContext {
            turn_count,
            has_tool_error,
            has_collapsed_tools,
            has_long_input,
            now_ms: u64::try_from(now_millis()).unwrap_or(0),
        };

        if let Some(store) = self.state_store.clone()
            && let Ok(guard) = store.lock()
        {
            _ = self.hint_engine.evaluate(&ctx, Some(&guard));
        } else {
            _ = self.hint_engine.evaluate(&ctx, None);
        }
    }

    /// Dismisses the currently active contextual hint, persisting the dismissal if a store is
    /// attached.
    pub fn dismiss_active_hint(&mut self) -> bool {
        if let Some(store) = self.state_store.clone()
            && let Ok(guard) = store.lock()
        {
            return self.hint_engine.dismiss_active(Some(&guard));
        }
        self.hint_engine.dismiss_active(None)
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
        self.context_window = Some(window);
        self
    }

    /// Sets the active working directory reported to external statusline commands.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Sets the [`StatusLineConfig`] controlling segment layout or external command replacement.
    #[must_use]
    pub fn with_statusline(mut self, statusline: StatusLineConfig) -> Self {
        self.statusline = statusline;
        self
    }

    /// Sets the maximum byte size allowed when loading pasted file attachments.
    #[must_use]
    pub const fn with_attachment_max_bytes(mut self, max_bytes: usize) -> Self {
        self.attachment_max_bytes = max_bytes;
        self
    }

    /// Returns the currently staged file attachments awaiting submission.
    pub fn pending_attachments(&self) -> &[PendingAttachment] {
        &self.pending_attachments
    }

    /// Stages a file attachment chip above the input composer.
    pub fn push_pending_attachment(&mut self, attachment: PendingAttachment) {
        self.pending_attachments.push(attachment);
    }

    /// Sets the default number of recent turns kept visible when clearing the screen.
    #[must_use]
    pub const fn with_clear_keep_turns(mut self, turns: usize) -> Self {
        self.clear_keep_turns = turns;
        self
    }

    /// Registers all `user_invocable` skills from `skills` as slash commands and inline triggers.
    #[must_use]
    pub fn with_skills(mut self, skills: &Arc<SkillRegistry>) -> Self {
        self.commands.register_skills(skills);
        self.skills = Some(Arc::clone(skills));
        self
    }

    /// Returns the currently active completion popup state, if any.
    #[must_use]
    pub const fn active_trigger(&self) -> Option<&ActiveTrigger> {
        self.active_trigger.as_ref()
    }

    /// Replaces the active inline trigger completion popup state.
    pub fn set_active_trigger(&mut self, trigger: Option<ActiveTrigger>) {
        self.active_trigger = trigger;
    }

    /// Records the result of a local `!` / `!!` shell command in the transcript and optionally
    /// injects its output into conversation history.
    pub fn record_shell_result(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected: bool,
    ) {
        if injected {
            let status = exit_code.map_or_else(|| "error".to_owned(), |code| code.to_string());
            let body = if output.is_empty() {
                format!("$ {command}\n(exit {status})")
            } else {
                format!("$ {command}\n(exit {status})\n{output}")
            };
            self.messages.push(Message::user(body));
        }
        self.entries.push(TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            injected,
        });
        self.scroll = 0;
    }

    /// Configures whether the terminal runner enables mouse capture for wheel scrolling.
    #[must_use]
    pub const fn with_mouse_capture(mut self, enabled: bool) -> Self {
        self.tui_config.input.mouse.capture = enabled;
        self
    }

    /// Returns `true` when terminal mouse capture is enabled for wheel scrolling.
    pub const fn mouse_capture(&self) -> bool {
        self.tui_config.input.mouse.capture
    }

    /// Returns the active model identifier.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the human-friendly model display name if set, falling back to [`Self::model`].
    pub fn model_display_name(&self) -> &str {
        self.model_display_name.as_deref().unwrap_or(&self.model)
    }

    /// Returns the transcript entries in chronological order.
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// Returns the currently visible slice of transcript entries.
    pub fn visible_entries(&self) -> &[TranscriptEntry] {
        &self.entries[self.visible_start.min(self.entries.len())..]
    }

    /// Returns the number of earlier turns hidden above the visible transcript window.
    pub const fn hidden_turns(&self) -> usize {
        self.hidden_turns
    }

    /// Returns the configured default number of recent turns kept visible on clear-screen.
    pub const fn clear_keep_turns(&self) -> usize {
        self.clear_keep_turns
    }

    /// Returns the full conversation history passed to the agent.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Populates conversation history and transcript entries from prior session messages.
    #[must_use]
    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.replace_messages(messages);
        self
    }

    /// Replaces conversation history and rebuilds transcript entries from `messages`.
    pub fn replace_messages(&mut self, messages: Vec<Message>) {
        self.entries.clear();
        self.visible_start = 0;
        self.hidden_turns = 0;
        self.scroll = 0;
        for msg in &messages {
            let text = message_text(msg);
            if text.is_empty() {
                continue;
            }
            match msg.role {
                Role::User => self.entries.push(TranscriptEntry::User(text)),
                Role::Assistant => self.entries.push(TranscriptEntry::Assistant(text)),
            }
        }
        self.messages = messages;
    }

    /// Returns the current input buffer contents.
    pub fn input(&self) -> &str {
        self.input.as_str()
    }

    /// Returns the cursor byte offset within [`Self::input`].
    pub const fn cursor(&self) -> usize {
        self.input.cursor()
    }

    /// Returns the session prompt history in chronological order.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Returns the current input buffer contents with any folded paste chips expanded.
    #[must_use]
    pub fn expanded_input(&self) -> String {
        self.paste_store.expand_all(self.input.as_str())
    }

    /// Replaces the input buffer contents, places the cursor at the end, and clears active history
    /// browsing, completion popup, and folded paste state.
    pub fn set_input(&mut self, text: String) {
        self.input.set_text(text);
        self.paste_store.clear();
        self.history_index = None;
        self.history_draft = None;
        self.active_trigger = None;
        self.cached_trigger_files = None;
    }

    /// Appends a system notice to the transcript and scrolls to the bottom.
    pub fn push_system_message(&mut self, msg: impl Into<String>) {
        self.entries.push(TranscriptEntry::System(msg.into()));
        self.scroll = 0;
    }

    /// Appends a Markdown document to the transcript and scrolls to the bottom.
    pub fn push_markdown_message(&mut self, msg: impl Into<String>) {
        self.entries.push(TranscriptEntry::Markdown(msg.into()));
        self.scroll = 0;
    }

    /// Returns the scroll offset in lines from the bottom of the transcript.
    pub const fn scroll(&self) -> u16 {
        self.scroll
    }

    /// Returns the current activity status.
    pub const fn status(&self) -> &AppStatus {
        &self.status
    }

    /// Returns the cumulative token usage across turns.
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    /// Returns the latest turn's context fill in tokens, or `0` before any turn or after reset.
    pub const fn latest_context_tokens(&self) -> u64 {
        self.latest_context_tokens
    }

    /// Returns the configured model context window size in tokens, if known.
    pub const fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    /// Returns the configured working directory path, if set.
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Returns the active [`StatusLineConfig`].
    pub const fn statusline(&self) -> &StatusLineConfig {
        &self.statusline
    }

    /// Returns the active [`TuiConfig`].
    pub const fn tui_config(&self) -> &TuiConfig {
        &self.tui_config
    }

    /// Returns the latest cached stdout from an external statusline command, if any.
    pub fn external_statusline(&self) -> Option<&str> {
        self.external_statusline.as_deref()
    }

    /// Updates the cached stdout rendered when `statusline.command` is configured.
    pub fn set_external_statusline(&mut self, output: Option<String>) {
        self.external_statusline = output;
    }

    /// Returns cached stdout values for configured `StatusSegment::Command` entries.
    pub const fn command_segment_outputs(&self) -> &BTreeMap<Vec<String>, String> {
        &self.command_segment_outputs
    }

    /// Updates or removes the cached stdout for a configured command statusline segment.
    pub fn set_command_segment_output(&mut self, command: Vec<String>, output: Option<String>) {
        match output {
            Some(text) => {
                self.command_segment_outputs.insert(command, text);
            }
            None => {
                self.command_segment_outputs.remove(&command);
            }
        }
    }

    /// Builds a [`StatusLineInput`] JSON payload describing the current UI state.
    pub fn statusline_input(&self) -> StatusLineInput {
        StatusContext::from_app(
            self,
            RenderCtx {
                width: 0,
                theme: &self.theme,
                expanded: self.expanded,
            },
            0,
        )
        .to_input()
    }

    /// Returns `true` when collapsible tool outputs are expanded.
    pub const fn expanded(&self) -> bool {
        self.expanded
    }

    /// Returns the active semantic [`Theme`].
    pub const fn theme(&self) -> &Theme {
        &self.theme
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

    /// Returns the active inline [`Overlay`], if any.
    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref().map(|active| &active.overlay)
    }

    /// Opens an inline [`Overlay`] above the input box.
    pub fn open_overlay(&mut self, overlay: Overlay) {
        self.open_overlay_with_kind(overlay, OverlayKind::Generic);
    }

    fn open_overlay_with_kind(&mut self, overlay: Overlay, kind: OverlayKind) {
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

    /// Returns the active subagent statuses displayed in the live strip.
    pub fn subagents(&self) -> &[SubagentStatus] {
        &self.subagents
    }

    /// Inserts or updates a subagent entry by its stable [`SubagentStatus::id`].
    pub fn upsert_subagent(&mut self, status: SubagentStatus) {
        if let Some(existing) = self.subagents.iter_mut().find(|s| s.id == status.id) {
            *existing = status;
        } else {
            self.subagents.push(status);
        }
    }

    /// Removes the subagent with `id` from the live strip, returning `true` if one was removed.
    pub fn remove_subagent(&mut self, id: &str) -> bool {
        let before = self.subagents.len();
        self.subagents.retain(|s| s.id != id);
        self.subagents.len() != before
    }

    /// Clears all active subagent entries from the live strip.
    pub fn clear_subagents(&mut self) {
        self.subagents.clear();
    }

    pub(crate) const fn markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.markdown_caches
    }

    /// Returns `true` once the user has requested to quit.
    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Returns `true` while an agent turn is in progress.
    pub const fn is_busy(&self) -> bool {
        !matches!(self.status, AppStatus::Idle)
    }

    /// Records a submitted user prompt and attachments, transitions to thinking, and returns the
    /// conversation messages to send to the agent.
    pub fn submit_user_message(
        &mut self,
        text: String,
        attachments: Vec<ContentBlock>,
    ) -> Vec<Message> {
        let mut content = Vec::with_capacity(usize::from(!text.is_empty()) + attachments.len());
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        content.extend(attachments);
        let msg = Message {
            role: Role::User,
            content,
        };
        let display = message_text(&msg);
        self.entries.push(TranscriptEntry::User(display));
        self.messages.push(msg);
        self.status = AppStatus::Thinking;
        self.scroll = 0;
        self.messages.clone()
    }

    /// Applies an incremental [`AgentEvent`] to the UI state.
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => {
                if text.is_empty() {
                    return;
                }
                self.status = AppStatus::Streaming;
                if let Some(TranscriptEntry::Assistant(existing)) = self.entries.last_mut() {
                    existing.push_str(&text);
                } else {
                    self.entries.push(TranscriptEntry::Assistant(text));
                }
            }

            AgentEvent::ThinkingDelta(text) => {
                if text.is_empty() {
                    return;
                }
                self.status = AppStatus::Thinking;
                if let Some(TranscriptEntry::Thinking(existing)) = self.entries.last_mut() {
                    existing.push_str(&text);
                } else {
                    self.entries.push(TranscriptEntry::Thinking(text));
                }
            }

            AgentEvent::ToolCallStart {
                id,
                name,
                arguments,
            } => {
                self.status = AppStatus::RunningTool(name.clone());
                self.entries.push(TranscriptEntry::ToolCall {
                    id,
                    name,
                    arguments: arguments.to_string(),
                    status: ToolCallStatus::Running,
                });
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => self.apply_tool_result(call_id, name, content, is_error),

            AgentEvent::TurnUsage(turn) => self.apply_turn_usage(turn),

            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                self.messages = messages;
                self.status = AppStatus::Idle;
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    self.entries.push(TranscriptEntry::System(format!(
                        "max turns ({turns}) reached"
                    )));
                }
                self.evaluate_hints();
            }

            AgentEvent::SteeringInjected { content, .. } => {
                self.entries.push(TranscriptEntry::User(content));
                self.scroll = 0;
            }

            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
            } => {
                self.latest_context_tokens = 0;
                let trigger_label = trigger.as_str();
                self.entries.push(TranscriptEntry::System(format!(
                    "Compacted context ({trigger_label}): {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
                )));
                self.scroll = 0;
            }

            AgentEvent::Error(err) => {
                self.status = AppStatus::Idle;
                self.entries
                    .push(TranscriptEntry::System(format!("error: {err}")));
                self.evaluate_hints();
            }
        }
    }

    fn apply_tool_result(
        &mut self,
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
    ) {
        let next_status = if is_error {
            ToolCallStatus::Error(content)
        } else {
            ToolCallStatus::Ok(content)
        };
        if let Some(TranscriptEntry::ToolCall { status, .. }) =
            self.entries.iter_mut().rev().find(
                |entry| matches!(entry, TranscriptEntry::ToolCall { id, .. } if id == &call_id),
            )
        {
            *status = next_status;
        } else {
            self.entries.push(TranscriptEntry::ToolCall {
                id: call_id,
                name,
                arguments: String::new(),
                status: next_status,
            });
        }
        self.status = AppStatus::Thinking;
    }

    fn apply_turn_usage(&mut self, turn: Usage) {
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(turn.input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(turn.output_tokens);
        self.usage.reasoning_tokens = self
            .usage
            .reasoning_tokens
            .saturating_add(turn.reasoning_tokens);
        self.usage.cache_read_tokens = self
            .usage
            .cache_read_tokens
            .saturating_add(turn.cache_read_tokens);
        self.usage.cache_write_tokens = self
            .usage
            .cache_write_tokens
            .saturating_add(turn.cache_write_tokens);
        self.latest_context_tokens = turn.context_fill();
    }

    /// Hides earlier turns above a visual divider without mutating session history.
    ///
    /// Keeps the most recent `keep_turns` user turns visible (or [`Self::clear_keep_turns`] when
    /// `None`) and resets the transcript scroll offset to the bottom.
    pub fn clear_screen(&mut self, keep_turns: Option<usize>) {
        let keep = keep_turns.unwrap_or(self.clear_keep_turns);
        let turn_starts: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| matches!(entry, TranscriptEntry::User(_)).then_some(idx))
            .collect();
        let total_turns = turn_starts.len();

        if keep == 0 {
            self.visible_start = self.entries.len();
            self.hidden_turns = total_turns;
        } else if total_turns > keep {
            let hidden = total_turns - keep;
            self.visible_start = turn_starts[hidden];
            self.hidden_turns = hidden;
        } else {
            self.visible_start = 0;
            self.hidden_turns = 0;
        }

        self.scroll = 0;
    }

    /// Rewinds the conversation history and transcript to before the zero-based `turn_index`.
    ///
    /// When `prefill` is `true`, the input composer is populated with the rewound turn's user
    /// prompt. Returns the removed user prompt text if `turn_index` matched a user turn.
    pub fn apply_rewind(&mut self, turn_index: usize, prefill: bool) -> Option<String> {
        let (msg_idx, msg) = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| is_user_turn(message))
            .nth(turn_index)?;
        let prompt = message_text(msg);

        self.messages.truncate(msg_idx);
        if let Some((entry_idx, _)) = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry, TranscriptEntry::User(_)))
            .nth(turn_index)
        {
            self.entries.truncate(entry_idx);
        }
        self.visible_start = self.visible_start.min(self.entries.len());
        self.hidden_turns = self
            .entries
            .iter()
            .take(self.visible_start)
            .filter(|entry| matches!(entry, TranscriptEntry::User(_)))
            .count();
        self.scroll = 0;

        if prefill {
            self.set_input(prompt.clone());
        }
        self.push_system_message(format!("rewound to before turn #{}", turn_index + 1));
        Some(prompt)
    }
}

pub(crate) fn format_attachment_label(media_type: &str, filename: Option<&str>) -> String {
    match filename {
        Some(name) => format!("[{media_type}: {name}]"),
        None => format!("[{media_type}]"),
    }
}

fn message_text(message: &Message) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => parts.push(text.clone()),
            ContentBlock::Attachment {
                media_type,
                filename,
                ..
            } => parts.push(format_attachment_label(media_type, filename.as_deref())),
            _ => {}
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::client::{StopReason, Usage};
    use ox_core::message::Message;

    use crate::input::command::CommandEffect;
    use crate::input::keymap::{CommandId, KeyChord};
    use crate::input::overlay::{Overlay, OverlayOutcome};
    use crate::style::theme::Theme;

    use super::{App, AppAction, AppStatus, ToolCallStatus, TranscriptEntry};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn with_theme_sets_active_theme() {
        let mocha = Theme::by_name("catppuccin-mocha").expect("builtin catppuccin-mocha theme");
        let app = App::new("gemini-4-hydrogen").with_theme(mocha.clone());
        assert_eq!(app.theme(), &mocha);
    }

    #[test]
    fn new_initializes_idle_state() {
        let app = App::new("gemini-4-hydrogen");
        assert_eq!(app.model(), "gemini-4-hydrogen");
        assert_eq!(app.entries(), []);
        assert_eq!(app.messages(), []);
        assert_eq!(app.input(), "");
        assert_eq!(app.cursor(), 0);
        assert_eq!(app.scroll(), 0);
        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(app.usage(), Usage::default());
        assert!(!app.expanded());
        assert!(app.overlay().is_none());
        assert!(app.last_overlay_outcome().is_none());
        assert!(!app.should_quit());
        assert!(!app.is_busy());
    }

    #[test]
    fn submit_user_message_records_entry_and_sets_thinking() {
        let mut app = App::new("gemini-4-hydrogen");
        app.handle_key(key(KeyCode::PageUp));
        assert!(app.scroll() > 0);

        let messages = app.submit_user_message("hello".into(), Vec::new());
        assert_eq!(messages.len(), 1);
        assert_eq!(app.entries(), &[TranscriptEntry::User("hello".into())]);
        assert_eq!(app.status(), &AppStatus::Thinking);
        assert_eq!(app.scroll(), 0);
        assert!(app.is_busy());
    }

    #[test]
    fn apply_agent_event_handles_streaming_tools_usage_and_done() {
        let mut app = App::new("gemini-4-hydrogen");

        app.apply_agent_event(AgentEvent::ThinkingDelta(String::new()));
        app.apply_agent_event(AgentEvent::ThinkingDelta("plan ".into()));
        app.apply_agent_event(AgentEvent::ThinkingDelta("steps".into()));
        assert_eq!(app.status(), &AppStatus::Thinking);

        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.txt"}),
        });
        assert_eq!(app.status(), &AppStatus::RunningTool("read".into()));

        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "contents".into(),
            is_error: false,
        });
        assert_eq!(app.status(), &AppStatus::Thinking);

        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "orphan".into(),
            name: "bash".into(),
            content: "boom".into(),
            is_error: true,
        });

        app.apply_agent_event(AgentEvent::TextDelta(String::new()));
        app.apply_agent_event(AgentEvent::TextDelta("Hello ".into()));
        app.apply_agent_event(AgentEvent::TextDelta("world".into()));
        assert_eq!(app.status(), &AppStatus::Streaming);

        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 100,
            output_tokens: 40,
            reasoning_tokens: 10,
            cache_read_tokens: 5,
            cache_write_tokens: 2,
        }));
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 50,
            output_tokens: 20,
            ..Usage::default()
        }));

        let history = vec![Message::user("hi"), Message::assistant("Hello world")];
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: history.clone(),
        });

        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(app.messages(), history.as_slice());
        assert_eq!(
            app.usage(),
            Usage {
                input_tokens: 150,
                output_tokens: 60,
                reasoning_tokens: 10,
                cache_read_tokens: 5,
                cache_write_tokens: 2,
            }
        );
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::Thinking("plan steps".into()),
                TranscriptEntry::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                    status: ToolCallStatus::Ok("contents".into()),
                },
                TranscriptEntry::ToolCall {
                    id: "orphan".into(),
                    name: "bash".into(),
                    arguments: String::new(),
                    status: ToolCallStatus::Error("boom".into()),
                },
                TranscriptEntry::Assistant("Hello world".into()),
            ]
        );
    }

    #[test]
    fn apply_agent_event_handles_max_turns_and_error() {
        let mut app = App::new("gemini-4-hydrogen");

        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 3,
            messages: Vec::new(),
        });
        app.apply_agent_event(AgentEvent::Error("wire timeout".into()));

        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::System("max turns (3) reached".into()),
                TranscriptEntry::System("error: wire timeout".into()),
            ]
        );
    }

    #[test]
    fn clear_screen_hides_earlier_turns_without_mutating_history() {
        let mut app = App::new("gemini-4-hydrogen").with_clear_keep_turns(2);
        assert_eq!(app.clear_keep_turns(), 2);

        let mut history = Vec::new();
        for i in 1..=4 {
            let prompt = format!("turn-{i}");
            let reply = format!("reply-{i}");
            app.submit_user_message(prompt.clone(), Vec::new());
            app.apply_agent_event(AgentEvent::TextDelta(reply.clone()));
            history.push(Message::user(prompt));
            history.push(Message::assistant(reply));
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: history.clone(),
            });
        }

        // Scroll up, then trigger Ctrl+L.
        app.handle_key(key(KeyCode::PageUp));
        assert!(app.scroll() > 0);

        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            Some(AppAction::ClearScreen)
        );
        assert_eq!(app.scroll(), 0);
        assert_eq!(app.hidden_turns(), 2);
        assert_eq!(app.entries().len(), 8);
        assert_eq!(app.messages().len(), 8);
        assert_eq!(
            app.visible_entries(),
            &[
                TranscriptEntry::User("turn-3".into()),
                TranscriptEntry::Assistant("reply-3".into()),
                TranscriptEntry::User("turn-4".into()),
                TranscriptEntry::Assistant("reply-4".into()),
            ]
        );

        // /clear-screen 1 keeps only the latest turn.
        type_text(&mut app, "/clear-screen 1");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::ClearScreen)
        );
        assert_eq!(app.hidden_turns(), 3);
        assert_eq!(
            app.visible_entries(),
            &[
                TranscriptEntry::User("turn-4".into()),
                TranscriptEntry::Assistant("reply-4".into()),
            ]
        );

        // /clear-screen 0 hides all turns while keeping history intact.
        type_text(&mut app, "/clear-screen 0");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::ClearScreen)
        );
        assert_eq!(app.hidden_turns(), 4);
        assert_eq!(app.visible_entries(), []);
        assert_eq!(app.messages().len(), 8);

        // Keeping more turns than exist shows everything.
        app.clear_screen(Some(10));
        assert_eq!(app.hidden_turns(), 0);
        assert_eq!(app.visible_entries().len(), 8);
    }

    #[test]
    fn handle_key_edits_input_and_submits() {
        let mut app = App::new("gemini-4-hydrogen");

        // Ignore non-press events
        let release = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };
        assert_eq!(app.handle_key(release), None);
        assert_eq!(app.input(), "");

        // Edit UTF-8 input
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('é')));
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.input(), "hié");

        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.input(), "hé");

        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Delete));
        assert_eq!(app.input(), "é");

        app.handle_key(key(KeyCode::End));
        app.handle_key(key(KeyCode::Right));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.input(), "é\n2");

        // Submit clears input and returns Submit action
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: "é\n2".into(),
                attachments: Vec::new()
            })
        );
        assert_eq!(app.input(), "");
        assert_eq!(app.cursor(), 0);

        // Empty or whitespace-only input does not submit
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

        // Submitting while busy queues a steering message
        app.submit_user_message("hi".into(), Vec::new());
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Steer {
                text: " a".into(),
                mode: ox_core::agent::SteeringMode::Queue,
            })
        );
    }

    #[test]
    fn handle_key_scrolls_toggles_expand_and_quits_safely() {
        let mut app = App::new("gemini-4-hydrogen");

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.scroll(), 1);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll(), 6);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.scroll(), 5);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll(), 0);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.scroll(), 0);

        // Ctrl+O toggles expanded tool output
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(app.expanded());
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(!app.expanded());

        // Esc does not quit
        assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
        assert!(!app.should_quit());

        // Ctrl+D quits only when input is empty
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            None
        );
        assert!(!app.should_quit());

        // Ctrl+C always quits
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(AppAction::Quit)
        );
        assert!(app.should_quit());

        // Ctrl+D on empty input quits
        let mut app2 = App::new("gemini-4-hydrogen");
        assert_eq!(
            app2.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(AppAction::Quit)
        );
        assert!(app2.should_quit());

        // User keymap override
        let mut app3 = App::new("gemini-4-hydrogen");
        app3.keymap_mut().bind(KeyChord::ctrl('q'), CommandId::Quit);
        assert_eq!(
            app3.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Some(AppAction::Quit)
        );
    }

    #[test]
    fn handle_key_routes_slash_commands_and_overlays() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("hello".into(), Vec::new());
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![Message::user("hello")],
        });

        // /help adds Markdown message
        type_text(&mut app, "/help");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(matches!(
            app.entries().last(),
            Some(TranscriptEntry::Markdown(msg)) if msg.contains("`/clear`")
        ));

        // /clear resets transcript and messages
        type_text(&mut app, "/clear");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(app.entries(), []);
        assert_eq!(app.messages(), []);

        // Custom command opens overlay and Esc dismisses it
        app.commands_mut().register("pick", "Pick an option", |_| {
            CommandEffect::OpenOverlay(Overlay::select(
                "Options",
                vec!["alpha".into(), "beta".into()],
            ))
        });
        type_text(&mut app, "/pick");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(app.overlay().is_some());

        assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
        assert!(app.overlay().is_none());
        assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));

        // Open overlay directly and select an item
        app.open_overlay(Overlay::select("Pick", vec!["one".into(), "two".into()]));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.overlay().is_none());
        assert_eq!(
            app.last_overlay_outcome(),
            Some(&OverlayOutcome::Selected {
                index: 1,
                value: "two".into(),
            })
        );

        // /quit exits cleanly
        type_text(&mut app, "/quit");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Quit));
        assert!(app.should_quit());
    }

    #[test]
    fn with_skills_submits_skill_prompt_when_idle_and_ignores_when_busy() {
        use std::sync::Arc;

        use indoc::indoc;
        use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
        use tempfile::TempDir;

        let temp = TempDir::new().expect("tempdir");
        let skill_dir = temp.path().join("review");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join(SKILL_FILENAME),
            indoc! {"
                ---
                name: review
                description: Review changes
                ---

                Check error handling.
            "},
        )
        .expect("write SKILL.md");

        let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
        let mut app = App::new("gemini-4-neon").with_skills(&skills);

        type_text(&mut app, "/review crates/ox-tui");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: indoc! {"
                    <skill name=\"review\">
                    Check error handling.
                    </skill>

                    crates/ox-tui
                "}
                .trim_end()
                .into(),
                attachments: Vec::new(),
            })
        );

        // Busy app ignores skill prompt submissions until the active turn completes.
        app.submit_user_message("in flight".into(), Vec::new());
        type_text(&mut app, "/review");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    }

    #[test]
    fn ctrl_d_deletes_at_cursor_when_non_empty_and_quits_when_empty() {
        let mut app = App::new("gemini-4-hydrogen");
        type_text(&mut app, "ab");

        // Move cursor onto `'b'` and press Ctrl+D.
        app.handle_key(key(KeyCode::Left));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(app.input(), "a");
        assert!(!app.should_quit());

        // Move cursor onto `'a'` and press Ctrl+D to empty the buffer without quitting.
        app.handle_key(key(KeyCode::Left));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(app.input(), "");
        assert!(!app.should_quit());

        // Ctrl+D on an empty buffer quits.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(AppAction::Quit)
        );
        assert!(app.should_quit());
    }

    #[test]
    fn unbound_alt_and_super_chords_do_not_insert_character() {
        let mut app = App::new("gemini-4-hydrogen");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            None
        );
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::SUPER)),
            None
        );
        assert_eq!(app.input(), "");
    }

    #[test]
    fn modern_editing_chords_edit_input_buffer() {
        let mut app = App::new("gemini-4-hydrogen");
        type_text(&mut app, "one two three");

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "one");

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "one two three");

        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "one two ");

        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT));
        assert_eq!(app.input(), "one  ");

        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), " ");
    }

    #[test]
    fn history_navigation_preserves_draft_deduplicates_and_resets_on_edit() {
        let mut app = App::new("gemini-4-hydrogen");

        // Empty history ignores Ctrl+P and Ctrl+N.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "");

        // Submit prompts with a consecutive duplicate.
        for prompt in ["first", "second", "second"] {
            type_text(&mut app, prompt);
            assert_eq!(
                app.handle_key(key(KeyCode::Enter)),
                Some(AppAction::Submit {
                    text: prompt.into(),
                    attachments: Vec::new()
                })
            );
        }
        assert_eq!(app.history(), &["first", "second"]);

        // Type a draft, navigate back and forth, and verify draft restoration.
        type_text(&mut app, "my draft");
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "second");
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "first");
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "first");

        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "second");
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "my draft");

        // Editing a recalled entry resets history browsing so Ctrl+N does not overwrite it.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "second");
        app.handle_key(key(KeyCode::Char('!')));
        assert_eq!(app.input(), "second!");
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.input(), "second!");
    }

    #[test]
    fn reverse_search_opens_newest_first_filters_cycles_and_applies_or_discards() {
        let mut app = App::new("gemini-4-hydrogen");

        // Empty history does not open reverse search.
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(app.overlay().is_none());

        for prompt in ["alpha one", "beta two", "alpha three"] {
            type_text(&mut app, prompt);
            assert_eq!(
                app.handle_key(key(KeyCode::Enter)),
                Some(AppAction::Submit {
                    text: prompt.into(),
                    attachments: Vec::new()
                })
            );
        }

        // Open reverse search and verify newest-first order.
        type_text(&mut app, "untouched");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(
            app.overlay().map(Overlay::filtered_items),
            Some(vec!["alpha three", "beta two", "alpha one"])
        );

        // Filter to "alpha", cycle with Ctrl+R, and accept with Enter.
        type_text(&mut app, "alpha");
        assert_eq!(
            app.overlay().map(Overlay::filtered_items),
            Some(vec!["alpha three", "alpha one"])
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.overlay().is_none());
        assert_eq!(app.input(), "alpha one");

        // Opening reverse search and pressing Esc leaves input untouched.
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(app.overlay().is_some());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.overlay().is_none());
        assert_eq!(app.input(), "alpha one");
    }

    #[test]
    fn ctrl_g_opens_editor_only_when_idle() {
        let mut app = App::new("gemini-4-hydrogen");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            Some(AppAction::OpenEditor)
        );

        app.submit_user_message("busy".into(), Vec::new());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            None
        );
    }

    #[test]
    fn mouse_wheel_scrolls_transcript_and_ignores_events_while_overlay_is_open() {
        use crossterm::event::{MouseEvent, MouseEventKind};

        let mut app = App::new("gemini-4-hydrogen");
        assert!(app.mouse_capture());
        let disabled = App::new("gemini-4-hydrogen").with_mouse_capture(false);
        assert!(!disabled.mouse_capture());
        let reenabled = disabled.with_mouse_capture(true);
        assert!(reenabled.mouse_capture());

        let scroll_up = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let scroll_down = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };

        app.handle_mouse(scroll_up);
        assert_eq!(app.scroll(), 3);
        app.handle_mouse(scroll_up);
        assert_eq!(app.scroll(), 6);
        app.handle_mouse(scroll_down);
        assert_eq!(app.scroll(), 3);
        app.handle_mouse(scroll_down);
        app.handle_mouse(scroll_down);
        assert_eq!(app.scroll(), 0);

        // Open an overlay and verify mouse wheel events are ignored.
        app.open_overlay(Overlay::confirm("Confirm", "Proceed?"));
        app.handle_mouse(scroll_up);
        assert_eq!(app.scroll(), 0);
    }

    #[test]
    fn tui_config_overrides_mouse_capture_and_scroll_lines() {
        use crossterm::event::{MouseEvent, MouseEventKind};

        use crate::style::config::{
            TuiConfigPatch, TuiInputPatch, TuiMousePatch, resolve_tui_config,
        };

        let patch = TuiConfigPatch {
            input: Some(TuiInputPatch {
                mouse: Some(TuiMousePatch {
                    capture: Some(false),
                    scroll_lines: Some(5),
                }),
                ..TuiInputPatch::default()
            }),
            ..TuiConfigPatch::default()
        };
        let tui_config = resolve_tui_config(None, None, &patch);
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(tui_config);

        assert!(!app.mouse_capture());
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.scroll(), 5);

        // Zero scroll_lines is clamped to 1.
        let clamped_patch = TuiConfigPatch {
            input: Some(TuiInputPatch {
                mouse: Some(TuiMousePatch {
                    scroll_lines: Some(0),
                    ..TuiMousePatch::default()
                }),
                ..TuiInputPatch::default()
            }),
            ..TuiConfigPatch::default()
        };
        let clamped = resolve_tui_config(None, None, &clamped_patch);
        assert_eq!(clamped.input.mouse.scroll_lines, 1);
    }

    #[test]
    fn subagent_status_upsert_remove_and_clear() {
        use super::{SubagentState, SubagentStatus};

        let mut app = App::new("gemini-4-hydrogen");
        assert_eq!(app.subagents(), []);

        app.upsert_subagent(SubagentStatus {
            id: "a1".into(),
            role: "reviewer".into(),
            state: SubagentState::Running("checking diff".into()),
        });
        app.upsert_subagent(SubagentStatus {
            id: "a2".into(),
            role: "tester".into(),
            state: SubagentState::Waiting,
        });
        assert_eq!(app.subagents().len(), 2);

        // Upsert updates existing entry in place without duplicating.
        app.upsert_subagent(SubagentStatus {
            id: "a1".into(),
            role: "reviewer".into(),
            state: SubagentState::Waiting,
        });
        assert_eq!(app.subagents().len(), 2);
        assert_eq!(app.subagents()[0].state, SubagentState::Waiting);

        assert!(app.remove_subagent("a1"));
        assert!(!app.remove_subagent("missing"));
        assert_eq!(app.subagents().len(), 1);
        assert_eq!(app.subagents()[0].id, "a2");

        app.clear_subagents();
        assert_eq!(app.subagents(), []);
    }

    #[test]
    fn command_palette_opens_filters_and_executes_slash_and_key_actions() {
        let mut keymap = crate::input::keymap::Keymap::default();
        keymap.unbind_command(CommandId::Quit);
        keymap.bind(KeyChord::ctrl('q'), CommandId::Quit);

        let mut app = App::new("gemini-4-hydrogen").with_keymap(keymap);
        assert_eq!(
            app.keymap().chords_for(CommandId::Quit),
            [KeyChord::ctrl('q')]
        );

        // Open via Ctrl+Shift+P, filter to /help, and execute SlashCommand target.
        assert_eq!(
            app.handle_key(KeyEvent::new(
                KeyCode::Char('P'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            None
        );
        assert!(matches!(app.overlay(), Some(Overlay::Palette { .. })));

        type_text(&mut app, "/help");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(app.overlay().is_none());
        assert!(matches!(
            app.entries().last(),
            Some(TranscriptEntry::Markdown(md)) if md.contains("| `quit` | `Ctrl+Q` | Quit |")
        ));

        // Open via /palette, filter to open-editor key action, and execute KeyAction target.
        type_text(&mut app, "/palette");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(matches!(app.overlay(), Some(Overlay::Palette { .. })));

        type_text(&mut app, "Ctrl+G");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::OpenEditor)
        );
        assert!(app.overlay().is_none());
    }

    #[test]
    fn fork_command_emits_action_when_idle_and_warns_when_busy() {
        let mut app = App::new("test-model")
            .with_messages(vec![Message::user("hello"), Message::assistant("hi there")]);
        assert_eq!(app.messages().len(), 2);
        assert_eq!(app.entries().len(), 2);

        type_text(&mut app, "/fork 0");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Fork(Some(0)))
        );

        _ = app.submit_user_message("in flight".into(), Vec::new());
        type_text(&mut app, "/fork");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(matches!(
            app.entries().last(),
            Some(TranscriptEntry::System(msg)) if msg.contains("Cannot fork while the agent is busy.")
        ));
    }

    #[test]
    fn submit_while_busy_emits_queue_steering_and_ctrl_enter_emits_interrupt() {
        use ox_core::agent::SteeringMode;

        let mut app = App::new("gemini-4-hydrogen");

        // Ctrl+Enter while idle does nothing.
        type_text(&mut app, "idle");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(app.input(), "idle");

        // Start a turn so the app becomes busy.
        app.set_input(String::new());
        app.submit_user_message("initial".into(), Vec::new());
        assert!(app.is_busy());

        // Enter while busy emits queued steering.
        type_text(&mut app, "follow up");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Steer {
                text: "follow up".into(),
                mode: SteeringMode::Queue,
            })
        );
        assert_eq!(app.input(), "");

        // Ctrl+Enter while busy emits interrupt steering.
        type_text(&mut app, "stop and switch");
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(AppAction::Steer {
                text: "stop and switch".into(),
                mode: SteeringMode::Interrupt,
            })
        );
        assert_eq!(app.input(), "");

        // SteeringInjected appends the user entry to the transcript.
        app.apply_agent_event(AgentEvent::SteeringInjected {
            content: "stop and switch".into(),
            mode: SteeringMode::Interrupt,
        });
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::User("stop and switch".into()))
        );
    }

    #[test]
    fn rewind_picker_navigates_and_rewinds_with_and_without_prefill() {
        let mut app = App::new("gemini-4-hydrogen");

        // Empty history shows a system notice.
        type_text(&mut app, "/rewind");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(app.overlay().is_none());
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "no user turns to rewind to".into()
            ))
        );

        // Populate two completed turns (second has a long prompt to exercise preview truncation).
        let long_prompt = "second turn prompt with enough words to exceed sixty characters easily";
        app.submit_user_message("first turn".into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("reply 1".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![Message::user("first turn"), Message::assistant("reply 1")],
        });

        app.submit_user_message(long_prompt.into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("reply 2".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("first turn"),
                Message::assistant("reply 1"),
                Message::user(long_prompt),
                Message::assistant("reply 2"),
            ],
        });

        // Open /rewind, dismiss with Esc, and verify no state changed.
        type_text(&mut app, "/rewind");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(matches!(app.overlay(), Some(Overlay::Select { .. })));
        assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
        assert!(app.overlay().is_none());
        assert_eq!(app.messages().len(), 4);

        // Open /rewind, move Down to turn #2, confirm -> truncates and prefills composer.
        type_text(&mut app, "/rewind");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(app.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Rewind {
                turn_index: 1,
                prefill: true,
            })
        );
        assert_eq!(app.messages().len(), 2);
        assert_eq!(app.input(), long_prompt);

        // Open /rewind --no-prefill, confirm turn #1 -> truncates without overwriting composer.
        app.set_input(String::new());
        type_text(&mut app, "/rewind --no-prefill");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Rewind {
                turn_index: 0,
                prefill: false,
            })
        );
        assert_eq!(app.messages(), []);
        assert_eq!(app.input(), "");

        // Busy guard blocks /rewind.
        app.submit_user_message("busy turn".into(), Vec::new());
        type_text(&mut app, "/rewind");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(app.overlay().is_none());
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Cannot rewind while the agent is busy.".into()
            ))
        );
    }

    #[test]
    fn bracketed_paste_inline_folded_atomic_backspace_expand_and_clear() {
        let mut app = App::new("gemini-4-hydrogen");

        // Short paste inserts inline with normalized line endings.
        app.handle_paste("hello\r\nworld\r!".into());
        assert_eq!(app.input(), "hello\nworld\n!");
        app.set_input(String::new());

        // Long paste folds into a chip and expands on submit.
        let long_paste = (1..=10)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let expected_expanded = (1..=10)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        type_text(&mut app, "see: ");
        app.handle_paste(long_paste.clone());
        assert_eq!(app.input(), "see: [Pasted text #1 +10 lines]");
        assert_eq!(app.expanded_input(), format!("see: {expected_expanded}"));

        // Atomic Backspace removes the entire folded chip in one keystroke.
        assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
        assert_eq!(app.input(), "see: ");

        // Atomic Delete removes the entire folded chip when cursor is at its start.
        app.handle_paste(long_paste.clone());
        assert_eq!(app.input(), "see: [Pasted text #2 +10 lines]");
        for _ in 0.."[Pasted text #2 +10 lines]".len() {
            assert_eq!(app.handle_key(key(KeyCode::Left)), None);
        }
        assert_eq!(app.handle_key(key(KeyCode::Delete)), None);
        assert_eq!(app.input(), "see: ");

        // Paste is ignored while an inline overlay is open.
        app.open_palette();
        app.handle_paste("ignored while overlay open".into());
        assert_eq!(app.input(), "see: ");
        assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

        // Re-paste and submit -> expands folded chip and clears paste store.
        app.handle_paste(long_paste.clone());
        assert_eq!(app.input(), "see: [Pasted text #3 +10 lines]");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: format!("see: {expected_expanded}"),
                attachments: Vec::new(),
            })
        );
        assert_eq!(app.input(), "");

        // set_input resets paste store and chip counter.
        app.handle_paste(long_paste);
        assert_eq!(app.input(), "[Pasted text #1 +10 lines]");
        app.set_input(String::new());
        assert_eq!(app.expanded_input(), "");
    }

    #[test]
    fn shell_prefix_dispatches_single_and_double_bang_and_records_result() {
        let mut app = App::new("gemini-4-hydrogen");

        type_text(&mut app, "!echo hi");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::RunShell {
                command: "echo hi".into(),
                inject: true,
            })
        );

        type_text(&mut app, "!!pwd");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::RunShell {
                command: "pwd".into(),
                inject: false,
            })
        );

        app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
        assert_eq!(app.messages().len(), 1);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::Shell {
                command: "echo hi".into(),
                output: "hi".into(),
                exit_code: Some(0),
                injected: true,
            })
        );

        app.record_shell_result("pwd".into(), "/tmp".into(), Some(0), false);
        assert_eq!(app.messages().len(), 1);
    }

    #[test]
    fn completion_popup_navigates_inserts_and_expands_inline_skills_on_submit() {
        use std::sync::Arc;

        use indoc::indoc;
        use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
        use tempfile::TempDir;

        let temp = TempDir::new().expect("tempdir");
        let skill_dir = temp.path().join("review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join(SKILL_FILENAME),
            indoc! {"
                ---
                name: review
                description: Review changes
                ---

                Check edge cases carefully.
            "},
        )
        .unwrap();
        let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
        let mut app = App::new("gemini-4-hydrogen").with_skills(&skills);

        type_text(&mut app, "please $rev");
        assert!(app.active_trigger().is_some());
        assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
        assert_eq!(app.input(), "please $review ");
        assert!(app.active_trigger().is_none());

        type_text(&mut app, "$HOME");
        let Some(AppAction::Submit {
            text: submitted, ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected submit action");
        };
        assert!(submitted.contains("<skill name=\"review\">"));
        assert!(submitted.contains("Check edge cases carefully."));
        assert!(submitted.ends_with("please $review $HOME"));
    }

    #[test]
    fn shell_prefix_empty_and_inverted_default_and_popup_navigation_and_set_input() {
        use crate::style::config::{
            TuiConfigPatch, TuiInputPatch, TuiTriggerPatch, resolve_tui_config,
        };

        let mut app = App::new("gemini-4-hydrogen");

        // Empty shell commands return None.
        for empty in ["!", "!!", "!   "] {
            app.set_input(empty.into());
            assert_eq!(app.handle_key(key(KeyCode::Enter)), None, "{empty:?}");
        }

        // shell_inject_default = false inverts `!` vs `!!`.
        let patch = TuiConfigPatch {
            input: Some(TuiInputPatch {
                triggers: Some(TuiTriggerPatch {
                    shell_inject_default: Some(false),
                    ..TuiTriggerPatch::default()
                }),
                ..TuiInputPatch::default()
            }),
            ..TuiConfigPatch::default()
        };
        let mut inverted =
            App::new("gemini-4-hydrogen").with_tui_config(resolve_tui_config(None, None, &patch));
        type_text(&mut inverted, "!echo local");
        assert_eq!(
            inverted.handle_key(key(KeyCode::Enter)),
            Some(AppAction::RunShell {
                command: "echo local".into(),
                inject: false,
            })
        );
        type_text(&mut inverted, "!!echo inject");
        assert_eq!(
            inverted.handle_key(key(KeyCode::Enter)),
            Some(AppAction::RunShell {
                command: "echo inject".into(),
                inject: true,
            })
        );

        // Completion popup Up/Down/Esc, non-blocking typing, and set_input clearing active_trigger.
        let mut popup_app = App::new("gemini-4-hydrogen");
        type_text(&mut popup_app, "/");
        assert!(popup_app.active_trigger().is_some());
        let first = popup_app.active_trigger().unwrap().selected;
        popup_app.handle_key(key(KeyCode::Down));
        assert_eq!(popup_app.active_trigger().unwrap().selected, first + 1);
        popup_app.handle_key(key(KeyCode::Up));
        assert_eq!(popup_app.active_trigger().unwrap().selected, first);
        // Non-blocking typing narrows the popup.
        popup_app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(popup_app.input(), "/h");
        assert!(popup_app.active_trigger().is_some());
        // Esc dismisses the popup.
        popup_app.handle_key(key(KeyCode::Esc));
        assert!(popup_app.active_trigger().is_none());

        // Re-open popup then call set_input -> clears active_trigger cleanly without panic.
        popup_app.handle_key(key(KeyCode::Char('e')));
        assert!(popup_app.active_trigger().is_some());
        popup_app.set_input("x".into());
        assert!(popup_app.active_trigger().is_none());
        assert_eq!(
            popup_app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: "x".into(),
                attachments: Vec::new()
            })
        );
    }

    #[test]
    fn copy_command_copies_last_assistant_message_or_reports_empty() {
        let mut app = App::new("test-model");
        app.set_input("/copy".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System("Nothing to copy yet".into()))
        );

        app.apply_agent_event(AgentEvent::TextDelta("First answer".into()));
        app.submit_user_message("follow up".into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("Second **answer**".into()));

        app.set_input("/copy".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::CopyToClipboard("Second **answer**".into()))
        );
    }

    #[test]
    fn copy_code_copies_single_block_directly_and_falls_back_to_earlier_assistant() {
        use indoc::indoc;

        let mut app = App::new("test-model");
        app.set_input("/copy code".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System("No code blocks found".into()))
        );

        app.apply_agent_event(AgentEvent::TextDelta(
            indoc! {"
                Here is code:
                ```rust
                let x = 42;
                ```
            "}
            .into(),
        ));
        app.submit_user_message("thanks".into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("You're welcome!".into()));

        app.set_input("/copy code".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::CopyToClipboard("let x = 42;\n".into()))
        );
    }

    #[test]
    fn copy_code_opens_picker_for_multiple_blocks_and_supports_direct_index() {
        use indoc::indoc;

        let mut app = App::new("test-model");
        app.apply_agent_event(AgentEvent::TextDelta(
            indoc! {"
                First:
                ```rust
                fn one() {}
                ```
                Second:
                ```python
                print(2)
                print(3)
                ```
            "}
            .into(),
        ));

        app.set_input("/copy code 2".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::CopyToClipboard("print(2)\nprint(3)\n".into()))
        );

        app.set_input("/copy code 9".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Code block #9 not found (available: 1..=2)".into()
            ))
        );

        app.set_input("/copy code".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(matches!(
            app.overlay(),
            Some(Overlay::Select { title, items, .. })
                if title == "Copy code block"
                    && items.len() == 2
                    && items[0].contains("[rust]")
                    && items[0].contains("fn one() {}")
                    && items[0].contains("(1 line)")
                    && items[1].contains("[python]")
                    && items[1].contains("print(2)")
                    && items[1].contains("(2 lines)")
        ));

        // Move selection to second block and confirm.
        assert_eq!(app.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::CopyToClipboard("print(2)\nprint(3)\n".into()))
        );
        assert!(app.overlay().is_none());
    }

    #[test]
    fn paste_media_file_stages_removes_and_submits_attachments() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let png = dir.path().join("diagram.png");
        let pdf = dir.path().join("spec.pdf");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
        std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");

        let mut app = App::new("gemini-4-hydrogen").with_attachment_max_bytes(1024);
        app.handle_paste(format!("{} {}", png.display(), pdf.display()));
        assert_eq!(app.input(), "");
        assert_eq!(app.pending_attachments().len(), 2);
        assert_eq!(
            app.pending_attachments()[0].label,
            "[image/png: diagram.png]"
        );
        assert_eq!(
            app.pending_attachments()[1].label,
            "[application/pdf: spec.pdf]"
        );

        // Ctrl+D must not quit while pending attachments remain.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            None
        );
        assert!(!app.should_quit());

        // Backspace at cursor 0 pops the last pending attachment.
        assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
        assert_eq!(app.pending_attachments().len(), 1);
        assert_eq!(
            app.pending_attachments()[0].label,
            "[image/png: diagram.png]"
        );

        // Attachment-only submit is allowed and clears pending attachments.
        let action = app.handle_key(key(KeyCode::Enter));
        let Some(AppAction::Submit { text, attachments }) = action else {
            panic!("expected attachment-only Submit action");
        };
        assert_eq!(text, "");
        assert_eq!(attachments.len(), 1);
        assert_eq!(app.pending_attachments(), []);

        let messages = app.submit_user_message(text, attachments);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            app.entries(),
            &[TranscriptEntry::User("[image/png: diagram.png]".into())]
        );

        // Submitting while busy with pending attachments warns and keeps them.
        app.handle_paste(pdf.display().to_string());
        assert_eq!(app.pending_attachments().len(), 1);
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(app.pending_attachments().len(), 1);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Cannot attach files while the agent is busy.".into()
            ))
        );

        // Resumed sessions format attachment labels in transcript entries.
        app.replace_messages(messages);
        assert_eq!(
            app.entries(),
            &[TranscriptEntry::User("[image/png: diagram.png]".into())]
        );

        // Oversized media paste surfaces a system error without staging a chip.
        let big_png = dir.path().join("huge.png");
        let mut big_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        big_bytes.resize(2048, 0);
        std::fs::write(&big_png, big_bytes).expect("write oversized png");
        let before_count = app.pending_attachments().len();
        app.handle_paste(big_png.display().to_string());
        assert_eq!(app.pending_attachments().len(), before_count);
        assert!(matches!(
            app.entries().last(),
            Some(TranscriptEntry::System(msg))
                if msg.contains("failed to attach") && msg.contains("exceeds max size")
        ));
    }

    #[test]
    fn compact_command_dispatches_when_idle_and_rejects_when_busy() {
        let mut app = App::new("test-model");
        app.set_input("/compact".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Compact(None))
        );

        app.set_input("/compact focus on tests".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Compact(Some("focus on tests".into())))
        );

        app.submit_user_message("working".into(), Vec::new());
        app.set_input("/compact".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Cannot compact while the agent is busy.".into()
            ))
        );
    }

    #[test]
    fn clear_command_rejects_when_busy() {
        let mut app = App::new("test-model");
        app.submit_user_message("working".into(), Vec::new());
        let entry_count = app.entries().len();

        app.set_input("/clear".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(app.entries().len(), entry_count + 1);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Cannot clear transcript while the agent is busy.".into()
            ))
        );
    }

    #[test]
    fn compacted_event_and_clear_transcript_reset_latest_context_tokens() {
        use ox_core::compaction::CompactionTrigger;

        let mut app = App::new("test-model");
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 12_000,
            output_tokens: 500,
            cache_read_tokens: 3_000,
            ..Usage::default()
        }));
        assert_eq!(app.latest_context_tokens(), 15_500);

        app.apply_agent_event(AgentEvent::Compacted {
            before_messages: 12,
            after_messages: 4,
            summary_chars: 256,
            trigger: CompactionTrigger::Auto,
        });
        assert_eq!(app.latest_context_tokens(), 0);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Compacted context (auto): 12 -> 4 messages (256 chars summary)".into()
            ))
        );

        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 4_000,
            ..Usage::default()
        }));
        assert_eq!(app.latest_context_tokens(), 4_000);

        app.set_input("/clear".into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(app.latest_context_tokens(), 0);
    }

    #[test]
    fn chord_sequence_esc_esc_opens_rewind_within_timeout_and_expires_after() {
        let mut app = App::new("test-model");
        app.replace_messages(vec![
            Message::user("first turn"),
            Message::assistant("first reply"),
        ]);

        let t0 = std::time::Instant::now();
        assert_eq!(app.handle_key_at(key(KeyCode::Esc), t0), None);
        assert!(app.overlay().is_none());

        // Second Esc within timeout opens the rewind picker.
        assert_eq!(
            app.handle_key_at(
                key(KeyCode::Esc),
                t0 + std::time::Duration::from_millis(200)
            ),
            None
        );
        assert!(app.overlay().is_some());

        // Single Esc dismisses the overlay immediately with zero delay.
        assert_eq!(
            app.handle_key_at(
                key(KeyCode::Esc),
                t0 + std::time::Duration::from_millis(210)
            ),
            None
        );
        assert!(app.overlay().is_none());

        // First Esc followed by another Esc past timeout does not open rewind.
        let t1 = t0 + std::time::Duration::from_secs(2);
        assert_eq!(app.handle_key_at(key(KeyCode::Esc), t1), None);
        assert_eq!(
            app.handle_key_at(
                key(KeyCode::Esc),
                t1 + std::time::Duration::from_millis(600)
            ),
            None
        );
        assert!(app.overlay().is_none());
    }

    #[test]
    fn chord_sequence_ctrl_x_ctrl_e_opens_editor_and_replays_mistyped_prefix() {
        let mut app = App::new("test-model");
        let t0 = std::time::Instant::now();
        let ctrl_key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

        // Ctrl+X Ctrl+E opens the external editor.
        assert_eq!(app.handle_key_at(ctrl_key('x'), t0), None);
        assert_eq!(
            app.handle_key_at(ctrl_key('e'), t0 + std::time::Duration::from_millis(100)),
            Some(AppAction::OpenEditor)
        );

        // Failed prefix Esc + 'a' replays 'a' into the input buffer.
        assert_eq!(app.handle_key_at(key(KeyCode::Esc), t0), None);
        assert_eq!(
            app.handle_key_at(
                key(KeyCode::Char('a')),
                t0 + std::time::Duration::from_millis(50)
            ),
            None
        );
        assert_eq!(app.input(), "a");

        // Failed prefix Ctrl+X + Ctrl+A replays Ctrl+A (MoveLineStart).
        assert_eq!(app.handle_key_at(ctrl_key('x'), t0), None);
        assert_eq!(
            app.handle_key_at(ctrl_key('a'), t0 + std::time::Duration::from_millis(50)),
            None
        );
        assert_eq!(app.cursor(), 0);
    }

    #[test]
    fn chord_sequence_trigger_esc_is_zero_latency_and_ctrl_c_fast_paths() {
        let mut app = App::new("test-model");
        let t0 = std::time::Instant::now();
        let ctrl_key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

        // Typing '/' opens the slash-command trigger popup.
        app.handle_key_at(key(KeyCode::Char('/')), t0);
        assert!(app.active_trigger().is_some());

        // Single Esc dismisses the trigger immediately with zero delay.
        app.handle_key_at(key(KeyCode::Esc), t0 + std::time::Duration::from_millis(10));
        assert!(app.active_trigger().is_none());

        // Pending prefix is cleared by paste and Ctrl+C fast-paths immediately.
        app.handle_key_at(ctrl_key('x'), t0);
        app.handle_paste("hi".into());
        assert_eq!(
            app.handle_key_at(ctrl_key('e'), t0 + std::time::Duration::from_millis(10)),
            None,
            "Ctrl+E after paste should not complete Ctrl+X Ctrl+E"
        );

        app.handle_key_at(ctrl_key('x'), t0);
        assert_eq!(
            app.handle_key_at(ctrl_key('c'), t0 + std::time::Duration::from_millis(10)),
            Some(AppAction::Quit)
        );
        assert!(app.should_quit());
    }

    #[test]
    fn disabled_hints_suppress_active_hint_on_done_and_paste() {
        let mut cfg = crate::style::config::TuiConfig::default();
        cfg.hints.enabled = false;
        let mut app = App::new("test-model").with_tui_config(cfg);

        app.submit_user_message("hello".into(), Vec::new());
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
        assert!(app.active_hint().is_none());

        app.handle_paste("pasted text".into());
        assert!(app.active_hint().is_none());
    }

    #[test]
    fn unbound_keybinding_ignores_former_default_and_shows_no_palette_shortcut() {
        let toml_src = format!("\"{}\" = []", CommandId::ToggleExpand.name());
        let cfg: ox_core::config::KeybindingsConfig =
            toml::from_str(&toml_src).expect("parse unbound keybinding");
        let keymap = crate::Keymap::from_config(&cfg).expect("build keymap with unbound action");
        let mut app = App::new("test-model").with_keymap(keymap);

        assert!(!app.expanded());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            None
        );
        assert!(!app.expanded());

        app.open_palette();
        let Some(Overlay::Palette { entries, .. }) = app.overlay() else {
            panic!("expected palette overlay");
        };
        let entry = entries
            .iter()
            .find(|entry| {
                entry.target
                    == crate::input::overlay::PaletteTarget::KeyAction(CommandId::ToggleExpand)
            })
            .expect("toggle_expand palette entry");
        assert_eq!(entry.shortcut, None);
    }
}
