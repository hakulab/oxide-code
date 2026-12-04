//! Async terminal runner driving [`App`] with Crossterm events and [`Agent`].

use std::env;
use std::fs;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use futures_util::{Stream, StreamExt as _};
use ox_core::agent::{
    Agent, AgentEvent, AgentEventStream, SteeringReceiver, SteeringSender, steering_channel,
};
use ox_core::client::Usage;
use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
use ox_core::message::Message;
use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode, PluginError, PluginHint};
use ox_core::state::{UsageEvent, now_millis};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use tokio::sync::mpsc;

use crate::app::{App, AppAction};
use crate::input::command::{StatsRange, format_usage_summary_markdown};
use crate::render::statusline::{StatusLineInput, StatusSegment, run_statusline_command};
use crate::render::ui::render;
use crate::style::theme::Theme;
use crate::transcript::text_line_and_byte_counts;

/// Runs the interactive terminal UI until the user quits.
pub async fn run_tui(agent: Agent, model: impl Into<String>) -> Result<()> {
    run_tui_with_theme(agent, model, Theme::default()).await
}

/// Runs the interactive terminal UI with a custom [`Theme`] until the user quits.
pub async fn run_tui_with_theme(
    agent: Agent,
    model: impl Into<String>,
    theme: Theme,
) -> Result<()> {
    let app = App::new(model).with_theme(theme);
    run_tui_with_app(agent, app).await
}

/// Runs the interactive terminal UI with a preconfigured [`App`] until the user quits.
pub async fn run_tui_with_app(agent: Agent, mut app: App) -> Result<()> {
    let mouse_capture = app.mouse_capture();
    let mut guard = TerminalGuard::enter(mouse_capture)?;
    let keyboard_enhancement = guard.keyboard_enhancement();
    let mut events = EventStream::new();
    let agent = tokio::sync::Mutex::new(agent);
    let agent_ref = &agent;
    run_loop_with_fork(
        guard.terminal_mut(),
        &mut app,
        &mut events,
        |messages, steering| {
            agent_ref
                .try_lock()
                .expect("agent is not concurrently locked")
                .run_with_steering(messages, steering)
        },
        |turn_index, messages| {
            let mut agent = agent_ref
                .try_lock()
                .expect("agent is not concurrently locked");
            let result = agent.rewind_before_user_message(turn_index);
            agent.set_history(messages.to_vec());
            result.map(|_| ()).map_err(|err| err.to_string())
        },
        |terminal, initial| {
            suspend_and_edit(terminal, initial, mouse_capture, keyboard_enhancement)
        },
        |turn| {
            let mut agent = agent_ref
                .try_lock()
                .expect("agent is not concurrently locked");
            let new_id = agent.fork_session(turn)?;
            let synced_messages = turn.map(|_| agent.history().to_vec());
            Ok(new_id.map(|id| (id, synced_messages)))
        },
        |focus, messages| {
            Box::pin(async move {
                let mut agent = agent_ref.lock().await;
                agent.set_history(messages);
                let outcome = agent
                    .compact(CompactionTrigger::Manual, focus.as_deref())
                    .await?;
                Ok((agent.history().to_vec(), outcome))
            })
        },
    )
    .await
}

enum EditorOutcome {
    Updated(String),
    Failed(anyhow::Error),
}

struct PluginCommandOutcome {
    plugin: String,
    command: String,
    result: Result<PluginCommandOutput, PluginError>,
}

fn record_turn_usage(app: &App, usage: Usage) {
    let Some(store) = app.state_store() else {
        return;
    };
    let event = UsageEvent {
        ts_ms: now_millis(),
        session_id: app.session_id().map(str::to_owned),
        provider: app.provider().unwrap_or("unknown").to_owned(),
        model: app.model().to_owned(),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cost_micros: None,
        duration_ms: None,
    };
    if let Ok(guard) = store.lock() {
        _ = guard.record_usage(&event);
    }
}

fn handle_show_stats(app: &mut App, range: StatsRange) {
    let Some(store) = app.state_store().cloned() else {
        app.push_system_message("usage statistics are unavailable (no state store configured)");
        return;
    };
    let result = store
        .lock()
        .map_err(|_| "state store lock poisoned".to_owned())
        .and_then(|guard| {
            guard
                .query_usage_since(range.since_ms(now_millis()))
                .map_err(|err| err.to_string())
        });
    match result {
        Ok(summary) => app.push_markdown_message(format_usage_summary_markdown(range, &summary)),
        Err(err) => app.push_system_message(format!("failed to query usage statistics: {err}")),
    }
}

struct StatuslineRefresher {
    external_tx: mpsc::UnboundedSender<Option<String>>,
    external_rx: mpsc::UnboundedReceiver<Option<String>>,
    last_external_input: Option<StatusLineInput>,
    external_in_flight: bool,
    segment_tx: mpsc::UnboundedSender<(Vec<String>, Option<String>)>,
    segment_rx: mpsc::UnboundedReceiver<(Vec<String>, Option<String>)>,
    last_segment_input: Option<StatusLineInput>,
    segments_in_flight: usize,
}

impl StatuslineRefresher {
    fn new() -> Self {
        let (external_tx, external_rx) = mpsc::unbounded_channel();
        let (segment_tx, segment_rx) = mpsc::unbounded_channel();
        Self {
            external_tx,
            external_rx,
            last_external_input: None,
            external_in_flight: false,
            segment_tx,
            segment_rx,
            last_segment_input: None,
            segments_in_flight: 0,
        }
    }

    fn poll_refresh(&mut self, app: &App) {
        if let Some(command) = app.statusline().command.clone() {
            self.poll_external(app, command);
        } else {
            self.poll_segments(app);
        }
    }

    fn poll_external(&mut self, app: &App, command: Vec<String>) {
        if self.external_in_flight {
            return;
        }
        let input = app.statusline_input();
        if self.last_external_input.as_ref() == Some(&input) {
            return;
        }
        self.last_external_input = Some(input.clone());
        self.external_in_flight = true;
        let tx = self.external_tx.clone();
        tokio::task::spawn_blocking(move || {
            let output = run_statusline_command(&command, &input).ok();
            _ = tx.send(output);
        });
    }

    fn poll_segments(&mut self, app: &App) {
        if self.segments_in_flight > 0 {
            return;
        }
        let segment_commands: Vec<Vec<String>> = app
            .statusline()
            .left
            .iter()
            .chain(app.statusline().right.iter())
            .filter_map(|seg| match seg {
                StatusSegment::Command(cmd) => Some(cmd.clone()),
                _ => None,
            })
            .collect();
        if segment_commands.is_empty() {
            return;
        }
        let input = app.statusline_input();
        if self.last_segment_input.as_ref() == Some(&input) {
            return;
        }
        self.last_segment_input = Some(input.clone());
        for cmd in segment_commands {
            self.segments_in_flight += 1;
            let tx = self.segment_tx.clone();
            let input = input.clone();
            tokio::task::spawn_blocking(move || {
                let output = run_statusline_command(&cmd, &input).ok();
                _ = tx.send((cmd, output));
            });
        }
    }
}

type CompactResult = std::result::Result<(Vec<Message>, CompactionOutcome), CompactionError>;
type CompactFuture<'a> = Pin<Box<dyn Future<Output = CompactResult> + 'a>>;

#[cfg(test)]
async fn run_loop<B, S, F, R, E>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    start_turn: F,
    on_rewind: R,
    open_editor: E,
) -> Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
{
    run_loop_with_fork(
        terminal,
        app,
        events,
        start_turn,
        on_rewind,
        open_editor,
        |_| Ok(None),
        |_, _| Box::pin(async { Err(CompactionError::NothingToCompact) }),
    )
    .await
}

enum LoopControl {
    Continue,
    Break,
}

struct ActiveTurn {
    stream: Option<AgentEventStream>,
    steering: Option<SteeringSender>,
}

struct LoopHandlers<F, R, E, K, C> {
    start_turn: F,
    on_rewind: R,
    open_editor: E,
    fork_session: K,
    on_compact: C,
}

struct ShellCommandOutcome {
    command: String,
    output: String,
    exit_code: Option<i32>,
    inject: bool,
}

struct BackgroundSenders {
    plugin_cmd: mpsc::UnboundedSender<PluginCommandOutcome>,
    shell_cmd: mpsc::UnboundedSender<ShellCommandOutcome>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal loop driver accepting injected handlers for testability"
)]
async fn run_loop_with_fork<'a, B, S, F, R, E, K, C>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    start_turn: F,
    on_rewind: R,
    open_editor: E,
    fork_session: K,
    on_compact: C,
) -> Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
{
    let mut active_turn = ActiveTurn {
        stream: None,
        steering: None,
    };
    let mut handlers = LoopHandlers {
        start_turn,
        on_rewind,
        open_editor,
        fork_session,
        on_compact,
    };
    let mut refresher = StatuslineRefresher::new();
    let (plugin_cmd_tx, mut plugin_cmd_rx) = mpsc::unbounded_channel::<PluginCommandOutcome>();
    let (shell_cmd_tx, mut shell_cmd_rx) = mpsc::unbounded_channel::<ShellCommandOutcome>();
    let mut plugin_hint_rx = app.take_plugin_hint_receiver();
    let background_tx = BackgroundSenders {
        plugin_cmd: plugin_cmd_tx,
        shell_cmd: shell_cmd_tx,
    };

    loop {
        refresher.poll_refresh(app);

        terminal.draw(|frame| render(app, frame))?;
        if app.should_quit() {
            break;
        }

        tokio::select! {
            maybe_event = events.next() => {
                let control = handle_terminal_event(
                    maybe_event,
                    terminal,
                    app,
                    &mut active_turn,
                    &mut handlers,
                    &background_tx,
                )
                .await?;
                if matches!(control, LoopControl::Break) {
                    break;
                }
            }

            maybe_agent = next_agent_event(&mut active_turn.stream), if active_turn.stream.is_some() => {
                handle_agent_event(maybe_agent, app, &mut active_turn);
            }

            Some(outcome) = plugin_cmd_rx.recv() => {
                apply_plugin_command_outcome(outcome, app, &mut active_turn, &mut handlers);
            }

            Some(outcome) = shell_cmd_rx.recv() => {
                app.record_shell_result(
                    outcome.command,
                    outcome.output,
                    outcome.exit_code,
                    outcome.inject,
                );
            }

            maybe_hint = next_plugin_hint(&mut plugin_hint_rx), if plugin_hint_rx.is_some() => {
                match maybe_hint {
                    Some((plugin_name, hint)) => {
                        if let Err(reason) = app.push_plugin_hint(&plugin_name, &hint) {
                            tracing::warn!(
                                plugin = %plugin_name,
                                hint_id = %hint.id,
                                reason,
                                "ignoring dynamic plugin hint"
                            );
                        } else {
                            app.evaluate_hints();
                        }
                    }

                    None => {
                        plugin_hint_rx = None;
                    }
                }
            }

            Some(output) = refresher.external_rx.recv(), if refresher.external_in_flight => {
                refresher.external_in_flight = false;
                app.set_external_statusline(output);
            }

            Some((cmd, output)) = refresher.segment_rx.recv(), if refresher.segments_in_flight > 0 => {
                refresher.segments_in_flight = refresher.segments_in_flight.saturating_sub(1);
                app.set_command_segment_output(cmd, output);
            }
        }
    }

    Ok(())
}

async fn next_plugin_hint(
    rx: &mut Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
) -> Option<(String, PluginHint)> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => None,
    }
}

async fn handle_terminal_event<'a, B, F, R, E, K, C>(
    maybe_event: Option<io::Result<Event>>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    handlers: &mut LoopHandlers<F, R, E, K, C>,
    background_tx: &BackgroundSenders,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
{
    let Some(event_result) = maybe_event else {
        return Ok(LoopControl::Break);
    };
    match event_result? {
        Event::Key(key) => {
            let Some(action) = app.handle_key(key) else {
                return Ok(LoopControl::Continue);
            };
            handle_app_action(action, terminal, app, active_turn, handlers, background_tx).await
        }

        Event::Mouse(mouse) => {
            app.handle_mouse(mouse);
            Ok(LoopControl::Continue)
        }

        Event::Paste(text) => {
            app.handle_paste(text);
            Ok(LoopControl::Continue)
        }

        _ => Ok(LoopControl::Continue),
    }
}

async fn handle_app_action<'a, B, F, R, E, K, C>(
    action: AppAction,
    terminal: &mut Terminal<B>,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    handlers: &mut LoopHandlers<F, R, E, K, C>,
    background_tx: &BackgroundSenders,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
{
    match action {
        AppAction::Submit { text, attachments } => {
            let messages = app.submit_user_message(text, attachments);
            start_agent_turn(messages, active_turn, &mut handlers.start_turn);
        }

        AppAction::Steer { text, mode } => {
            if let Some(ref tx) = active_turn.steering
                && let Err(err) = tx.send(text, mode)
            {
                app.push_system_message(format!("failed to send steering message: {err}"));
            }
        }

        AppAction::Rewind { turn_index, .. } => {
            if let Err(err) = (handlers.on_rewind)(turn_index, app.messages()) {
                app.push_system_message(format!("failed to rewind session: {err}"));
            }
        }

        AppAction::OpenEditor => match (handlers.open_editor)(terminal, &app.expanded_input())? {
            EditorOutcome::Updated(edited) => app.set_input(edited),
            EditorOutcome::Failed(err) => {
                app.push_system_message(format!("editor failed: {err}"));
            }
        },

        AppAction::ClearScreen => {
            terminal.clear()?;
        }

        AppAction::Fork(turn) => {
            apply_fork_result(app, (handlers.fork_session)(turn));
        }

        AppAction::Compact(focus) => {
            let result = (handlers.on_compact)(focus, app.messages().to_vec()).await;
            apply_compact_result(app, result);
        }

        AppAction::RunShell { command, inject } => {
            let cwd = app.cwd().map(ToOwned::to_owned);
            let tx = background_tx.shell_cmd.clone();
            tokio::spawn(async move {
                let (output, exit_code) = run_local_shell_command(&command, cwd.as_deref()).await;
                _ = tx.send(ShellCommandOutcome {
                    command,
                    output,
                    exit_code,
                    inject,
                });
            });
        }

        AppAction::ShowStats(range) => handle_show_stats(app, range),

        AppAction::CopyToClipboard(text) => copy_and_report(app, &text),

        AppAction::WriteFile { path, content } => write_file_and_report(app, &path, &content),

        AppAction::InvokePluginCommand {
            plugin,
            command,
            args,
        } => {
            let Some(client) = app.plugin_by_name(&plugin) else {
                app.push_system_message(format!("plugin `{plugin}` is not available"));
                return Ok(LoopControl::Continue);
            };
            let ctx = app.plugin_command_context();
            let tx = background_tx.plugin_cmd.clone();
            tokio::spawn(async move {
                let result = client.invoke_command(&command, &args, &ctx).await;
                _ = tx.send(PluginCommandOutcome {
                    plugin,
                    command,
                    result,
                });
            });
        }

        AppAction::Quit => return Ok(LoopControl::Break),
    }

    Ok(LoopControl::Continue)
}

fn write_file_and_report(app: &mut App, path: &Path, content: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        app.push_system_message(format!("failed to write {}: {err}", path.display()));
        return;
    }

    match fs::write(path, content) {
        Ok(()) => {
            let (lines, bytes) = text_line_and_byte_counts(content);
            let line_word = if lines == 1 { "line" } else { "lines" };
            app.push_system_message(format!(
                "Exported {lines} {line_word} ({bytes} bytes) to {}",
                path.display()
            ));
        }

        Err(err) => {
            app.push_system_message(format!("failed to write {}: {err}", path.display()));
        }
    }
}

fn apply_plugin_command_outcome<F, R, E, K, C>(
    outcome: PluginCommandOutcome,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    handlers: &mut LoopHandlers<F, R, E, K, C>,
) where
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
{
    match outcome.result {
        Ok(output) => match output.mode {
            PluginCommandOutputMode::Markdown => app.push_markdown_message(output.content),

            PluginCommandOutputMode::System => app.push_system_message(output.content),

            PluginCommandOutputMode::Prompt => {
                if app.is_busy() {
                    app.push_system_message(
                        "cannot submit plugin prompt while a turn is in progress",
                    );
                } else {
                    let messages = app.submit_user_message(output.content, Vec::new());
                    start_agent_turn(messages, active_turn, &mut handlers.start_turn);
                }
            }
        },

        Err(err) => {
            app.push_system_message(format!(
                "plugin `{}` command `/{}` failed: {err}",
                outcome.plugin, outcome.command
            ));
        }
    }
}

fn start_agent_turn<F>(messages: Vec<Message>, active_turn: &mut ActiveTurn, start_turn: &mut F)
where
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
{
    let (tx, rx) = steering_channel();
    active_turn.steering = Some(tx);
    active_turn.stream = Some(start_turn(messages, rx));
}

fn handle_agent_event(
    maybe_agent: Option<AgentEvent>,
    app: &mut App,
    active_turn: &mut ActiveTurn,
) {
    let Some(event) = maybe_agent else {
        active_turn.stream = None;
        active_turn.steering = None;
        if app.is_busy() {
            app.apply_agent_event(AgentEvent::Error("agent stream ended unexpectedly".into()));
        }
        return;
    };
    if let AgentEvent::TurnUsage(usage) = &event {
        record_turn_usage(app, *usage);
    }
    app.apply_agent_event(event);
}

fn copy_and_report(app: &mut App, text: &str) {
    copy_and_report_to(app, &mut io::stdout(), text);
}

fn copy_and_report_to<W: io::Write>(app: &mut App, writer: &mut W, text: &str) {
    match crate::clipboard::copy_to_clipboard(writer, text) {
        Ok(summary) => {
            let line_word = if summary.lines == 1 { "line" } else { "lines" };
            let mut msg = format!(
                "Copied {} {line_word} ({} bytes) to clipboard",
                summary.lines, summary.bytes
            );
            if summary.exceeds_limit {
                msg.push_str(" (large payload may be truncated by terminal)");
            }
            app.push_system_message(msg);
        }

        Err(err) => {
            app.push_system_message(format!("failed to copy to clipboard: {err}"));
        }
    }
}

async fn next_agent_event(stream: &mut Option<AgentEventStream>) -> Option<AgentEvent> {
    match stream {
        Some(inner) => inner.next().await,
        None => None,
    }
}

fn apply_compact_result(app: &mut App, result: CompactResult) {
    match result {
        Ok((messages, outcome)) => {
            app.replace_messages(messages);
            app.apply_agent_event(AgentEvent::Compacted {
                before_messages: outcome.before_messages,
                after_messages: outcome.after_messages,
                summary_chars: outcome.summary.chars().count(),
                trigger: outcome.trigger,
            });
        }

        Err(CompactionError::NothingToCompact) => {
            app.push_system_message("Nothing to compact yet.");
        }

        Err(err) => {
            app.push_system_message(format!("compaction failed: {err}"));
        }
    }
}

fn apply_fork_result(app: &mut App, result: Result<Option<(String, Option<Vec<Message>>)>>) {
    match result {
        Ok(Some((new_id, synced_messages))) => {
            if let Some(messages) = synced_messages {
                app.replace_messages(messages);
            }
            app.set_session_id(&new_id);
            app.push_system_message(format!("Forked session -> {new_id}"));
        }

        Ok(None) => {
            app.push_system_message("Session persistence is disabled, cannot fork.");
        }

        Err(err) => {
            app.push_system_message(format!("fork failed: {err}"));
        }
    }
}

/// Maximum bytes retained from a local `!` / `!!` shell command output (64 KiB).
const MAX_SHELL_OUTPUT_BYTES: usize = 64 * 1024;

async fn run_local_shell_command(command: &str, cwd: Option<&str>) -> (String, Option<i32>) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    match cmd.output().await {
        Ok(output) => (
            format_shell_output(&output.stdout, &output.stderr),
            output.status.code(),
        ),
        Err(err) => (format!("failed to execute shell command: {err}"), None),
    }
}

fn format_shell_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = Vec::with_capacity(stdout.len() + stderr.len());
    combined.extend_from_slice(stdout);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(stderr);
    }
    let decoded = String::from_utf8_lossy(&combined);
    let truncated = decoded.len() > MAX_SHELL_OUTPUT_BYTES;
    let slice = if truncated {
        let mut end = MAX_SHELL_OUTPUT_BYTES;
        while end > 0 && !decoded.is_char_boundary(end) {
            end -= 1;
        }
        &decoded[..end]
    } else {
        decoded.as_ref()
    };
    let mut text = slice.trim_end().to_owned();
    if truncated {
        text.push_str("\n... [output truncated at 64 KiB]");
    }
    text
}

fn resolve_editor_command() -> String {
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(value) = env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "vi".to_owned()
}

fn open_in_external_editor_with(editor_cmd: &str, initial: &str) -> Result<String> {
    let mut parts = editor_cmd.split_whitespace();
    let Some(program) = parts.next() else {
        bail!("editor command is empty");
    };

    let temp = tempfile::Builder::new()
        .prefix("ox-prompt-")
        .suffix(".md")
        .tempfile()
        .context("create temporary prompt file")?;
    fs::write(temp.path(), initial).context("write initial prompt to temporary file")?;

    let status = Command::new(program)
        .args(parts)
        .arg(temp.path())
        .status()
        .with_context(|| format!("launch external editor `{program}`"))?;
    if !status.success() {
        bail!("external editor `{program}` exited with status {status}");
    }

    let content = fs::read_to_string(temp.path()).context("read edited prompt")?;
    let trimmed = content
        .strip_suffix("\r\n")
        .or_else(|| content.strip_suffix('\n'))
        .unwrap_or(&content);
    Ok(trimmed.to_owned())
}

fn enter_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    execute!(writer, EnterAlternateScreen, EnableBracketedPaste)?;
    if mouse_capture {
        execute!(writer, EnableMouseCapture)?;
    }
    if keyboard_enhancement {
        execute!(
            writer,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

fn leave_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    if keyboard_enhancement {
        execute!(writer, PopKeyboardEnhancementFlags)?;
    }
    if mouse_capture {
        execute!(writer, DisableMouseCapture)?;
    }
    execute!(writer, DisableBracketedPaste, LeaveAlternateScreen)
}

fn suspend_and_edit(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    initial: &str,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> Result<EditorOutcome> {
    disable_raw_mode()?;
    if let Err(err) = leave_screen(terminal.backend_mut(), mouse_capture, keyboard_enhancement) {
        _ = enable_raw_mode();
        return Err(err.into());
    }
    _ = terminal.show_cursor();

    let editor_cmd = resolve_editor_command();
    let edit_result = open_in_external_editor_with(&editor_cmd, initial);

    let enter_err = enter_screen(terminal.backend_mut(), mouse_capture, keyboard_enhancement).err();
    let raw_err = enable_raw_mode().err();
    let clear_err = terminal.clear().err();

    if let Some(err) = enter_err.or(raw_err).or(clear_err) {
        return Err(err.into());
    }
    Ok(match edit_result {
        Ok(edited) => EditorOutcome::Updated(edited),
        Err(err) => EditorOutcome::Failed(err),
    })
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    mouse_capture: bool,
    keyboard_enhancement: bool,
}

impl TerminalGuard {
    fn enter(mouse_capture: bool) -> Result<Self> {
        enable_raw_mode()?;
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        let mut stdout = io::stdout();
        if let Err(err) = enter_screen(&mut stdout, mouse_capture, keyboard_enhancement) {
            _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self {
                terminal,
                mouse_capture,
                keyboard_enhancement,
            }),

            Err(err) => {
                _ = leave_screen(&mut io::stdout(), mouse_capture, keyboard_enhancement);
                _ = disable_raw_mode();
                Err(err.into())
            }
        }
    }

    const fn keyboard_enhancement(&self) -> bool {
        self.keyboard_enhancement
    }

    fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<io::Stdout>> {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        _ = disable_raw_mode();
        _ = leave_screen(
            self.terminal.backend_mut(),
            self.mouse_capture,
            self.keyboard_enhancement,
        );
        _ = self.terminal.show_cursor();
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use futures_util::stream;
    use ox_core::agent::{Agent, AgentConfig};
    use ox_core::client::{
        ClientError, EventStream as WireEventStream, Request, ResponseEvent, StopReason, Usage,
        Wire,
    };
    use ox_core::tools::{ToolContext, ToolRegistry};
    use ratatui::Terminal;
    use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Size};
    use tokio::sync::mpsc;

    use crate::app::{App, AppStatus, TranscriptEntry};

    use super::{
        EditorOutcome, enter_screen, leave_screen, open_in_external_editor_with, run_loop,
    };

    const RUN_LOOP_TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// [`TestBackend`] wrapper that sends `Ctrl+C` once the rendered buffer satisfies `predicate`.
    struct QuitOnRenderBackend<P> {
        inner: TestBackend,
        predicate: P,
        quit_tx: Option<mpsc::UnboundedSender<io::Result<Event>>>,
    }

    impl<P: Fn(&str) -> bool> QuitOnRenderBackend<P> {
        fn new(
            width: u16,
            height: u16,
            quit_tx: mpsc::UnboundedSender<io::Result<Event>>,
            predicate: P,
        ) -> Self {
            Self {
                inner: TestBackend::new(width, height),
                predicate,
                quit_tx: Some(quit_tx),
            }
        }

        fn buffer_text(&self) -> String {
            let buf = self.inner.buffer();
            let mut out = String::new();
            for y in 0..buf.area.height {
                for x in 0..buf.area.width {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        }
    }

    impl<P: Fn(&str) -> bool> Backend for QuitOnRenderBackend<P> {
        type Error = <TestBackend as Backend>::Error;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.inner.draw(content)
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.hide_cursor()
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.show_cursor()
        }

        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            self.inner.get_cursor_position()
        }

        fn set_cursor_position<Pos: Into<Position>>(
            &mut self,
            position: Pos,
        ) -> Result<(), Self::Error> {
            self.inner.set_cursor_position(position)
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            self.inner.clear()
        }

        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
            self.inner.clear_region(clear_type)
        }

        fn size(&self) -> Result<Size, Self::Error> {
            self.inner.size()
        }

        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            self.inner.window_size()
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.inner.flush()?;
            if self.quit_tx.is_some()
                && (self.predicate)(&self.buffer_text())
                && let Some(tx) = self.quit_tx.take()
            {
                _ = tx.send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                ))));
            }
            Ok(())
        }
    }

    struct StaticWire;

    #[async_trait]
    impl Wire for StaticWire {
        async fn stream(&self, _req: Request) -> Result<WireEventStream, ClientError> {
            let events = vec![
                Ok(ResponseEvent::TextDelta("pong".into())),
                Ok(ResponseEvent::Usage(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Usage::default()
                })),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn run_loop_submits_prompt_streams_response_and_quits() {
        let mut app = App::new("gemini-4-hydrogen");

        let agent = Agent::new(
            Arc::new(StaticWire),
            Arc::new(ToolRegistry::new()),
            ToolContext::new(PathBuf::from(".")),
            AgentConfig::new("gemini-4-hydrogen"),
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
            text.contains("pong") && !text.contains("streaming") && !text.contains("thinking")
        });
        let mut terminal = Terminal::new(backend).expect("create test terminal");

        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send enter");

        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                |messages, steering| agent.run_with_steering(messages, steering),
                |_, _| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
        )
        .await
        .expect("run_loop should quit once response finishes")
        .expect("run_loop should succeed");

        assert!(app.should_quit());
        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::User("p".into()),
                TranscriptEntry::Assistant("pong".into()),
            ]
        );
        assert_eq!(app.usage().input_tokens, 10);
        assert_eq!(app.usage().output_tokens, 5);
    }

    #[tokio::test]
    async fn run_loop_recovers_to_idle_on_unexpected_stream_close() {
        let mut app = App::new("gpt-6.2");

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
            text.contains("agent stream ended unexpectedly")
        });
        let mut terminal = Terminal::new(backend).expect("create test terminal");

        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send enter");

        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                |_, _| Box::pin(stream::empty()),
                |_, _| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
        )
        .await
        .expect("run_loop should quit once stream error renders")
        .expect("run_loop should succeed");

        assert_eq!(app.status(), &AppStatus::Idle);
        assert!(!app.is_busy());
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::User("a".into()),
                TranscriptEntry::System("error: agent stream ended unexpectedly".into()),
            ]
        );
    }

    #[tokio::test]
    async fn run_loop_handles_non_key_eof_and_event_errors() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("claude-sonnet-5-5");

        let mut events = Box::pin(stream::iter(vec![Ok(Event::Resize(80, 12))]));
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        )
        .await
        .expect("EOF on event stream should exit cleanly");

        let mut err_events = Box::pin(stream::iter(vec![Err(io::Error::other("tty closed"))]));
        let err = run_loop(
            &mut terminal,
            &mut app,
            &mut err_events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        )
        .await
        .expect_err("event stream error should propagate");
        assert!(err.to_string().contains("tty closed"));
    }

    #[tokio::test]
    async fn run_loop_clears_terminal_on_ctrl_l() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        for i in 1..=3 {
            app.submit_user_message(format!("turn-{i}"), Vec::new());
            app.apply_agent_event(ox_core::agent::AgentEvent::Done {
                reason: ox_core::agent::AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            });
        }

        let mut events = Box::pin(stream::iter(vec![
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('l'),
                KeyModifiers::CONTROL,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]));

        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        )
        .await
        .expect("run_loop should handle Ctrl+L cleanly");

        assert_eq!(app.hidden_turns(), 1);
        assert!(app.should_quit());
    }

    #[tokio::test]
    async fn run_loop_updates_external_statusline_asynchronously() {
        let mut app = App::new("gemini-4-hydrogen").with_statusline(
            crate::render::statusline::StatusLineConfig::with_command(vec![
                "sh".into(),
                "-c".into(),
                "printf 'async-status-ok'".into(),
            ]),
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let backend = QuitOnRenderBackend::new(80, 12, tx, |text| text.contains("async-status-ok"));
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                |_, _| Box::pin(stream::empty()),
                |_, _| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
        )
        .await
        .expect("run_loop should quit once external statusline renders")
        .expect("run_loop should succeed");

        assert_eq!(app.external_statusline(), Some("async-status-ok"));
    }

    #[tokio::test]
    async fn run_loop_updates_command_status_segments_asynchronously() {
        let cmd = vec!["sh".into(), "-c".into(), "printf 'async-seg-ok'".into()];
        let mut app = App::new("gemini-4-hydrogen").with_statusline(
            crate::render::statusline::StatusLineConfig::with_segments(
                vec![crate::render::statusline::StatusSegment::Command(
                    cmd.clone(),
                )],
                vec![],
            ),
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let backend = QuitOnRenderBackend::new(80, 12, tx, |text| text.contains("async-seg-ok"));
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                |_, _| Box::pin(stream::empty()),
                |_, _| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
        )
        .await
        .expect("run_loop should quit once command segment renders")
        .expect("run_loop should succeed");

        assert_eq!(
            app.command_segment_outputs().get(&cmd).map(String::as_str),
            Some("async-seg-ok")
        );
    }

    #[test]
    fn open_in_external_editor_with_round_trips_strips_newline_and_reports_errors() {
        let temp = tempfile::TempDir::new().expect("create tempdir");

        // Script appends " updated\n" to the file passed as $1.
        let lf_script = temp.path().join("edit_lf.sh");
        std::fs::write(
            &lf_script,
            "content=$(cat \"$1\")\nprintf '%s updated\\n' \"$content\" > \"$1\"\n",
        )
        .expect("write lf script");
        let edited = open_in_external_editor_with(&format!("sh {}", lf_script.display()), "draft")
            .expect("LF editor round-trip should succeed");
        assert_eq!(edited, "draft updated");

        // Script writes CRLF trailing newline.
        let crlf_script = temp.path().join("edit_crlf.sh");
        std::fs::write(&crlf_script, "printf 'hello\\r\\n' > \"$1\"\n").expect("write crlf script");
        let edited_crlf =
            open_in_external_editor_with(&format!("sh {}", crlf_script.display()), "")
                .expect("CRLF editor round-trip should succeed");
        assert_eq!(edited_crlf, "hello");

        // Non-zero exit status returns an error.
        let fail_script = temp.path().join("edit_fail.sh");
        std::fs::write(&fail_script, "exit 1\n").expect("write fail script");
        let err = open_in_external_editor_with(&format!("sh {}", fail_script.display()), "draft")
            .expect_err("non-zero editor exit should error");
        assert!(err.to_string().contains("exited with status"));

        // Empty editor command returns an error.
        let empty_err =
            open_in_external_editor_with("   ", "draft").expect_err("empty command should error");
        assert!(empty_err.to_string().contains("empty"));
    }

    #[tokio::test]
    async fn run_loop_handles_open_editor_ok_and_err() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        // Ok path updates the input buffer with the edited text.
        let mut ok_events = Box::pin(stream::iter(vec![
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]));
        run_loop(
            &mut terminal,
            &mut app,
            &mut ok_events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(format!("{initial}from editor"))),
        )
        .await
        .expect("run_loop should handle Ok editor result");
        assert_eq!(app.input(), "from editor");

        // Recoverable editor failure appends a system message without crashing.
        let mut err_app = App::new("gemini-4-hydrogen");
        let mut err_events = Box::pin(stream::iter(vec![
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]));
        run_loop(
            &mut terminal,
            &mut err_app,
            &mut err_events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, _| Ok(EditorOutcome::Failed(anyhow::anyhow!("editor crashed"))),
        )
        .await
        .expect("run_loop should handle recoverable editor error");
        assert_eq!(
            err_app.entries(),
            &[TranscriptEntry::System(
                "editor failed: editor crashed".into()
            )]
        );

        // Fatal terminal restore error propagates out of run_loop.
        let mut fatal_app = App::new("gemini-4-hydrogen");
        let mut fatal_events = Box::pin(stream::iter(vec![Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        )))]));
        let fatal_err = run_loop(
            &mut terminal,
            &mut fatal_app,
            &mut fatal_events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, _| anyhow::bail!("failed to restore terminal"),
        )
        .await
        .expect_err("fatal terminal error should propagate");
        assert!(fatal_err.to_string().contains("failed to restore terminal"));
    }

    #[tokio::test]
    async fn run_loop_forwards_mouse_wheel_events_to_app() {
        use crossterm::event::{MouseEvent, MouseEventKind};

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        let mut events = Box::pin(stream::iter(vec![
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('h'),
                KeyModifiers::NONE,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('i'),
                KeyModifiers::NONE,
            ))),
            Ok(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })),
            Ok(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })),
            Ok(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]));

        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        )
        .await
        .expect("run_loop should handle mouse wheel events");

        assert_eq!(app.input(), "hi");
        assert_eq!(app.scroll(), 3);
        assert!(app.should_quit());
    }

    #[test]
    fn enter_and_leave_screen_toggle_keyboard_enhancement() {
        let mut enabled = Vec::new();
        enter_screen(&mut enabled, false, true).expect("enter_screen should succeed");
        let enter_seq = String::from_utf8(enabled).expect("valid utf-8");
        assert!(
            enter_seq.contains("\x1b[>1u"),
            "expected Kitty keyboard enhancement push sequence, got: {enter_seq:?}"
        );

        let mut leave_enabled = Vec::new();
        leave_screen(&mut leave_enabled, false, true).expect("leave_screen should succeed");
        let leave_seq = String::from_utf8(leave_enabled).expect("valid utf-8");
        assert!(
            leave_seq.contains("\x1b[<1u"),
            "expected Kitty keyboard enhancement pop sequence, got: {leave_seq:?}"
        );

        let mut disabled = Vec::new();
        enter_screen(&mut disabled, false, false).expect("enter_screen should succeed");
        leave_screen(&mut disabled, false, false).expect("leave_screen should succeed");
        let disabled_seq = String::from_utf8(disabled).expect("valid utf-8");
        assert!(!disabled_seq.contains("\x1b[>1u"));
        assert!(!disabled_seq.contains("\x1b[<1u"));
    }

    #[tokio::test]
    async fn run_loop_with_fork_handles_ok_none_and_error() {
        use ox_core::message::Message;

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("test-model").with_messages(vec![
            Message::user("turn 0"),
            Message::assistant("reply 0"),
            Message::user("turn 1"),
        ]);

        let mut raw_events = Vec::new();
        for cmd in ["/fork 0", "/fork", "/fork"] {
            for ch in cmd.chars() {
                raw_events.push(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                ))));
            }
            raw_events.push(Ok(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            ))));
        }
        let mut events = futures_util::stream::iter(raw_events);

        let mut call_idx = 0usize;
        super::run_loop_with_fork(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(futures_util::stream::empty()),
            |_, _| Ok(()),
            |_, _| Ok(EditorOutcome::Updated(String::new())),
            |turn| {
                let current = call_idx;
                call_idx += 1;
                match current {
                    0 => {
                        assert_eq!(turn, Some(0));
                        Ok(Some(("fork-1".into(), Some(vec![Message::user("turn 0")]))))
                    }
                    1 => Ok(None),
                    _ => Err(anyhow::anyhow!("sqlite busy")),
                }
            },
            |_, _| Box::pin(async { Err(ox_core::compaction::CompactionError::NothingToCompact) }),
        )
        .await
        .expect("run_loop_with_fork should succeed");

        assert_eq!(app.messages(), &[Message::user("turn 0")]);
        let system_msgs: Vec<&str> = app
            .entries()
            .iter()
            .filter_map(|e| match e {
                crate::app::TranscriptEntry::System(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            system_msgs
                .iter()
                .any(|s| s.contains("Forked session -> fork-1"))
        );
        assert!(system_msgs.iter().any(|s| s.contains("cannot fork")));
        assert!(
            system_msgs
                .iter()
                .any(|s| s.contains("fork failed: sqlite busy"))
        );
    }

    #[tokio::test]
    async fn run_loop_forwards_queue_and_interrupt_steering_while_busy() {
        use ox_core::agent::{AgentEvent, SteeringMode};

        let mut app = App::new("gemini-4-hydrogen");
        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<(String, SteeringMode)>();

        let backend =
            QuitOnRenderBackend::new(80, 12, tx.clone(), |text| text.contains("steered ok"));
        let mut terminal = Terminal::new(backend).expect("create test terminal");

        // Submit initial prompt to start an in-flight turn.
        for ch in "go".chars() {
            tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            ))))
            .expect("send key");
        }
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send enter");

        // While busy, send queued steering via Enter and interrupt steering via Ctrl+Enter.
        for ch in "q".chars() {
            tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            ))))
            .expect("send key");
        }
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send queue steer");

        for ch in "i".chars() {
            tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            ))))
            .expect("send key");
        }
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        ))))
        .expect("send interrupt steer");

        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                move |_messages, mut steering| {
                    let steer_tx = steer_tx.clone();
                    Box::pin(stream::once(async move {
                        for _ in 0..2 {
                            if let Some(item) = steering.recv().await {
                                _ = steer_tx.send(item);
                            }
                        }
                        AgentEvent::TextDelta("steered ok".into())
                    }))
                },
                |_, _| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
        )
        .await
        .expect("run_loop should quit once steered response renders")
        .expect("run_loop should succeed");

        assert_eq!(
            steer_rx.try_recv().ok(),
            Some(("q".into(), SteeringMode::Queue))
        );
        assert_eq!(
            steer_rx.try_recv().ok(),
            Some(("i".into(), SteeringMode::Interrupt))
        );
        assert!(steer_rx.try_recv().is_err());
        assert_eq!(app.history(), &["go", "q", "i"]);
    }

    #[tokio::test]
    async fn run_loop_invokes_rewind_callback_and_surfaces_errors() {
        use ox_core::agent::{AgentEvent, AgentStopReason};
        use ox_core::message::Message;

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        app.submit_user_message("first".into(), Vec::new());
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![Message::user("first"), Message::assistant("reply 1")],
        });
        app.submit_user_message("second".into(), Vec::new());
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("first"),
                Message::assistant("reply 1"),
                Message::user("second"),
                Message::assistant("reply 2"),
            ],
        });

        let mut key_events: Vec<io::Result<Event>> = "/rewind"
            .chars()
            .map(|ch| {
                Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )))
            })
            .collect();
        key_events.push(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        key_events.push(Ok(Event::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        ))));
        key_events.push(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        key_events.push(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))));

        let mut events = Box::pin(stream::iter(key_events));
        let mut observed: Option<(usize, usize)> = None;

        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |turn_index, messages| {
                observed = Some((turn_index, messages.len()));
                Err("sqlite locked".into())
            },
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        )
        .await
        .expect("run_loop should handle rewind cleanly");

        assert_eq!(observed, Some((1, 2)));
        assert_eq!(app.input(), "second");
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "failed to rewind session: sqlite locked".into()
            ))
        );
    }

    #[tokio::test]
    async fn run_loop_routes_paste_and_expands_chips_for_external_editor() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        let pasted = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let expected_expanded = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut events = Box::pin(stream::iter(vec![
            Ok(Event::Paste(pasted)),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]));

        let mut editor_seen: Option<String> = None;
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| {
                editor_seen = Some(initial.to_owned());
                Ok(EditorOutcome::Updated("edited".into()))
            },
        )
        .await
        .expect("run_loop should handle paste and external editor cleanly");

        assert_eq!(editor_seen.as_deref(), Some(expected_expanded.as_str()));
        assert_eq!(app.input(), "edited");
    }

    #[tokio::test]
    async fn run_local_shell_command_merges_stderr_preserves_exit_code_and_truncates_utf8() {
        use super::{MAX_SHELL_OUTPUT_BYTES, format_shell_output, run_local_shell_command};

        let (output, code) =
            run_local_shell_command("printf 'out'; printf 'err' >&2; exit 7", None).await;
        assert_eq!(code, Some(7));
        assert_eq!(output, "out\nerr");

        // Multi-byte UTF-8 char ('é' = 2 bytes) straddling the 64 KiB boundary must not emit
        // Unicode replacement characters.
        let mut payload = vec![b'a'; MAX_SHELL_OUTPUT_BYTES - 1];
        payload.extend_from_slice("é tail".as_bytes());
        let formatted = format_shell_output(&payload, b"");
        assert!(!formatted.contains(char::REPLACEMENT_CHARACTER));
        assert!(formatted.ends_with("\n... [output truncated at 64 KiB]"));
    }

    #[test]
    fn record_turn_usage_and_handle_show_stats_cover_store_and_fallback() {
        use std::sync::{Arc, Mutex};

        use ox_core::client::Usage;
        use ox_core::state::StateStore;

        use crate::app::TranscriptEntry;
        use crate::input::command::StatsRange;

        use super::{handle_show_stats, record_turn_usage};

        let mut no_store_app = App::new("gemini-4-hydrogen");
        record_turn_usage(
            &no_store_app,
            Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
        );
        handle_show_stats(&mut no_store_app, StatsRange::All);
        assert!(matches!(
            no_store_app.entries().last(),
            Some(TranscriptEntry::System(msg)) if msg.contains("no state store configured")
        ));

        let store = Arc::new(Mutex::new(
            StateStore::open_in_memory().expect("open in-memory state store"),
        ));
        let mut app = App::new("gemini-4-hydrogen")
            .with_provider("google")
            .with_session_id("session-1")
            .with_state_store(Arc::clone(&store));
        record_turn_usage(
            &app,
            Usage {
                input_tokens: 120,
                output_tokens: 45,
                cache_read_tokens: 10,
                cache_write_tokens: 5,
                ..Usage::default()
            },
        );
        handle_show_stats(&mut app, StatsRange::Day);
        let Some(TranscriptEntry::Markdown(rendered)) = app.entries().last() else {
            panic!("expected markdown stats summary entry");
        };
        assert!(rendered.contains("## Usage Statistics (Last 24 hours)"));
        assert!(rendered.contains("| Turns | 1 |"));
        assert!(rendered.contains("| `gemini-4-hydrogen` | 1 | 120 | 45 | 10 | 5 |"));
    }

    #[test]
    fn copy_and_report_to_formats_singular_plural_large_and_error() {
        struct FailingWriter;
        impl io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("broken pipe"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut app = App::new("test-model");
        let mut buf = Vec::new();
        super::copy_and_report_to(&mut app, &mut buf, "one line");
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Copied 1 line (8 bytes) to clipboard".into()
            ))
        );

        buf.clear();
        super::copy_and_report_to(&mut app, &mut buf, "first\nsecond");
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Copied 2 lines (12 bytes) to clipboard".into()
            ))
        );

        buf.clear();
        let large = "x".repeat(crate::clipboard::OSC52_LARGE_PAYLOAD_BYTES + 1);
        super::copy_and_report_to(&mut app, &mut buf, &large);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(format!(
                "Copied 1 line ({} bytes) to clipboard (large payload may be truncated by terminal)",
                large.len()
            )))
        );

        let mut failing = FailingWriter;
        super::copy_and_report_to(&mut app, &mut failing, "hello");
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "failed to copy to clipboard: broken pipe".into()
            ))
        );
    }

    #[test]
    fn write_file_and_report_creates_parents_and_reports_counts() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("nested").join("export.md");
        let mut app = App::new("test-model");

        super::write_file_and_report(&mut app, &path, "line 1\nline 2\n");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read exported file"),
            "line 1\nline 2\n"
        );
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(format!(
                "Exported 2 lines (14 bytes) to {}",
                path.display()
            )))
        );
    }

    #[test]
    fn apply_plugin_command_outcome_handles_markdown_system_prompt_and_error() {
        use ox_core::agent::{AgentEventStream, SteeringReceiver};
        use ox_core::message::Message;
        use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode, PluginError};

        use super::{ActiveTurn, LoopHandlers};

        let mut app = App::new("test-model");
        let mut active_turn = ActiveTurn {
            stream: None,
            steering: None,
        };
        let mut started = Vec::new();
        let mut handlers = LoopHandlers {
            start_turn: |messages: Vec<Message>, _rx: SteeringReceiver| {
                started.push(messages);
                Box::pin(futures_util::stream::empty()) as AgentEventStream
            },
            on_rewind: |_: usize, _: &[Message]| Ok::<(), String>(()),
            open_editor: |_: &mut Terminal<TestBackend>, _: &str| {
                Ok::<_, anyhow::Error>(EditorOutcome::Updated(String::new()))
            },
            fork_session: |_: Option<usize>| {
                Ok::<Option<(String, Option<Vec<Message>>)>, anyhow::Error>(None)
            },
            on_compact: |_: Option<String>, _: Vec<Message>| {
                Box::pin(async { Err(ox_core::compaction::CompactionError::NothingToCompact) })
                    as super::CompactFuture<'_>
            },
        };

        super::apply_plugin_command_outcome(
            super::PluginCommandOutcome {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                result: Ok(PluginCommandOutput {
                    content: "## Custom Stats".into(),
                    description: None,
                    mode: PluginCommandOutputMode::Markdown,
                }),
            },
            &mut app,
            &mut active_turn,
            &mut handlers,
        );
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::Markdown("## Custom Stats".into()))
        );

        super::apply_plugin_command_outcome(
            super::PluginCommandOutcome {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                result: Ok(PluginCommandOutput {
                    content: "done".into(),
                    description: None,
                    mode: PluginCommandOutputMode::System,
                }),
            },
            &mut app,
            &mut active_turn,
            &mut handlers,
        );
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System("done".into()))
        );

        super::apply_plugin_command_outcome(
            super::PluginCommandOutcome {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                result: Err(PluginError::Closed),
            },
            &mut app,
            &mut active_turn,
            &mut handlers,
        );
        assert!(matches!(
            app.entries().last(),
            Some(TranscriptEntry::System(msg)) if msg.contains("plugin `ox-stats` command `/stats` failed")
        ));

        super::apply_plugin_command_outcome(
            super::PluginCommandOutcome {
                plugin: "ox-prompts".into(),
                command: "review".into(),
                result: Ok(PluginCommandOutput {
                    content: "Review this PR".into(),
                    description: None,
                    mode: PluginCommandOutputMode::Prompt,
                }),
            },
            &mut app,
            &mut active_turn,
            &mut handlers,
        );
        assert_eq!(started.len(), 1);
        assert!(active_turn.stream.is_some());
    }

    #[test]
    fn apply_compact_result_replaces_messages_and_handles_errors() {
        use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
        use ox_core::message::Message;

        let mut app = App::new("test-model").with_messages(vec![
            Message::user("first"),
            Message::assistant("reply"),
            Message::user("second"),
        ]);
        app.apply_agent_event(ox_core::agent::AgentEvent::TurnUsage(Usage {
            input_tokens: 9_000,
            ..Usage::default()
        }));
        assert_eq!(app.latest_context_tokens(), 9_000);

        let compacted_messages = vec![
            Message::user("<compaction-summary>\nSummary body\n</compaction-summary>"),
            Message::user("second"),
        ];
        let outcome = CompactionOutcome {
            before_messages: 3,
            after_messages: 2,
            summary: "<compaction-summary>\nSummary body\n</compaction-summary>".into(),
            trigger: CompactionTrigger::Manual,
            compacted_prefix_len: 2,
        };
        super::apply_compact_result(&mut app, Ok((compacted_messages.clone(), outcome)));
        assert_eq!(app.messages(), compacted_messages.as_slice());
        assert_eq!(app.latest_context_tokens(), 0);
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(
                "Compacted context (manual): 3 -> 2 messages (55 chars summary)".into()
            ))
        );

        super::apply_compact_result(&mut app, Err(CompactionError::NothingToCompact));
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System("Nothing to compact yet.".into()))
        );

        super::apply_compact_result(&mut app, Err(CompactionError::EmptySummary));
        assert!(matches!(
            app.entries().last(),
            Some(TranscriptEntry::System(msg)) if msg.contains("compaction failed:")
        ));
    }

    #[test]
    fn enter_and_leave_screen_omit_mouse_capture_when_disabled() {
        let mut enable_mouse_seq = Vec::new();
        crossterm::execute!(&mut enable_mouse_seq, super::EnableMouseCapture)
            .expect("encode EnableMouseCapture");
        let mut disable_mouse_seq = Vec::new();
        crossterm::execute!(&mut disable_mouse_seq, super::DisableMouseCapture)
            .expect("encode DisableMouseCapture");

        let mut entered_without_mouse = Vec::new();
        super::enter_screen(&mut entered_without_mouse, false, false)
            .expect("enter_screen without mouse");
        assert!(
            !entered_without_mouse
                .windows(enable_mouse_seq.len())
                .any(|w| w == enable_mouse_seq.as_slice()),
            "enter_screen with mouse_capture=false must omit EnableMouseCapture"
        );

        let mut entered_with_mouse = Vec::new();
        super::enter_screen(&mut entered_with_mouse, true, false).expect("enter_screen with mouse");
        assert!(
            entered_with_mouse
                .windows(enable_mouse_seq.len())
                .any(|w| w == enable_mouse_seq.as_slice()),
            "enter_screen with mouse_capture=true must emit EnableMouseCapture"
        );

        let mut left_without_mouse = Vec::new();
        super::leave_screen(&mut left_without_mouse, false, false)
            .expect("leave_screen without mouse");
        assert!(
            !left_without_mouse
                .windows(disable_mouse_seq.len())
                .any(|w| w == disable_mouse_seq.as_slice()),
            "leave_screen with mouse_capture=false must omit DisableMouseCapture"
        );

        let mut left_with_mouse = Vec::new();
        super::leave_screen(&mut left_with_mouse, true, false).expect("leave_screen with mouse");
        assert!(
            left_with_mouse
                .windows(disable_mouse_seq.len())
                .any(|w| w == disable_mouse_seq.as_slice()),
            "leave_screen with mouse_capture=true must emit DisableMouseCapture"
        );
    }

    #[tokio::test]
    async fn run_loop_forwards_dynamic_plugin_hints_into_active_hint() {
        let (hint_tx, hint_rx) = mpsc::unbounded_channel();
        let mut app = App::new("gemini-4-hydrogen").with_plugin_hint_receiver(hint_rx);

        hint_tx
            .send((
                "git-helper".to_owned(),
                ox_core::plugin::PluginHint {
                    id: "diff-tip".to_owned(),
                    text: "\x1b[32mRun /diff\x1b[0m\nto inspect changes".to_owned(),
                    priority: 50,
                },
            ))
            .expect("send dynamic hint");
        drop(hint_tx);

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let backend = QuitOnRenderBackend::new(80, 12, tx, |text| {
            text.contains("Run /diff to inspect changes")
        });
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                |_, _| Box::pin(stream::empty()),
                |_, _| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
        )
        .await
        .expect("run_loop should quit once plugin hint renders")
        .expect("run_loop should succeed");

        let active = app.active_hint().expect("plugin hint should be active");
        assert_eq!(active.id, "git-helper:diff-tip");
        assert_eq!(active.text, "Run /diff to inspect changes");
    }
}
