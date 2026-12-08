//! Async terminal runner driving [`App`] with Crossterm events and [`Agent`].

mod statusline;
mod terminal;

use std::fs;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::{FutureExt as _, Stream, StreamExt as _};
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
use tokio::time::Instant;

use self::statusline::StatuslineRefresher;
use self::terminal::{TerminalGuard, suspend_and_edit};
use crate::app::{App, AppAction};
use crate::input::command::{StatsRange, format_usage_summary_markdown};
use crate::render::ui::render;
use crate::style::theme::Theme;
use crate::transcript::text_line_and_byte_counts;

/// Maximum bytes retained from a local `!` / `!!` shell command output (64 KiB).
const MAX_SHELL_OUTPUT_BYTES: usize = 64 * 1024;
const SPINNER_TICK_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum interval between streaming-only redraws (~60 fps).
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Maximum number of additional immediately-ready agent events drained per tick.
const MAX_DRAIN_AGENT_EVENTS: usize = 256;

/// Backend extension for DEC Mode 2026 synchronized terminal output.
trait SyncOutputBackend: Backend {
    fn begin_synchronized_update(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn end_synchronized_update(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: io::Write> SyncOutputBackend for CrosstermBackend<W> {
    fn begin_synchronized_update(&mut self) -> io::Result<()> {
        crossterm::queue!(self, BeginSynchronizedUpdate)
    }

    fn end_synchronized_update(&mut self) -> io::Result<()> {
        crossterm::execute!(self, EndSynchronizedUpdate)
    }
}

#[cfg(test)]
impl SyncOutputBackend for ratatui::backend::TestBackend {}

fn draw_synchronized<B: SyncOutputBackend>(terminal: &mut Terminal<B>, app: &mut App) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    terminal.backend_mut().begin_synchronized_update()?;
    let draw_result = terminal.draw(|frame| render(app, frame)).map(|_| ());
    let end_result = terminal.backend_mut().end_synchronized_update();
    draw_result?;
    end_result?;
    Ok(())
}

type CompactResult = std::result::Result<(Vec<Message>, CompactionOutcome), CompactionError>;
type CompactFuture<'a> = Pin<Box<dyn Future<Output = CompactResult> + 'a>>;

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
    if app.session_store().is_none()
        && let Some(store) = agent.session_store()
    {
        app.set_session_store(Arc::clone(store));
    }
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
        LoopHandlers {
            start_turn: |messages, steering| {
                agent_ref
                    .try_lock()
                    .expect("agent is not concurrently locked")
                    .run_with_steering(messages, steering)
            },
            on_rewind: |turn_index, messages: &[Message]| {
                let mut agent = agent_ref
                    .try_lock()
                    .expect("agent is not concurrently locked");
                let result = agent.rewind_before_user_message(turn_index);
                agent.set_history(messages.to_vec());
                result.map(|_| ()).map_err(|err| err.to_string())
            },
            open_editor: |terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, initial: &str| {
                suspend_and_edit(terminal, initial, mouse_capture, keyboard_enhancement)
            },
            fork_session: |turn| {
                let mut agent = agent_ref
                    .try_lock()
                    .expect("agent is not concurrently locked");
                let new_id = agent.fork_session(turn)?;
                let synced_messages = turn.map(|_| agent.history().to_vec());
                Ok(new_id.map(|id| (id, synced_messages)))
            },
            switch_session: |session_id: &str| {
                let mut agent = agent_ref
                    .try_lock()
                    .expect("agent is not concurrently locked");
                agent.switch_session(session_id).map_err(Into::into)
            },
            on_compact: |focus: Option<String>, messages: Vec<Message>| -> CompactFuture<'_> {
                Box::pin(async move {
                    let mut agent = agent_ref.lock().await;
                    agent.set_history(messages);
                    let outcome = agent
                        .compact(CompactionTrigger::Manual, focus.as_deref())
                        .await?;
                    Ok((agent.history().to_vec(), outcome))
                })
            },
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

enum LoopControl {
    Continue,
    Break,
}

struct ActiveTurn {
    stream: Option<AgentEventStream>,
    steering: Option<SteeringSender>,
}

struct LoopHandlers<F, R, E, K, W, C> {
    start_turn: F,
    on_rewind: R,
    open_editor: E,
    fork_session: K,
    switch_session: W,
    on_compact: C,
}

struct ShellCommandOutcome {
    command: String,
    output: String,
    exit_code: Option<i32>,
    inject: bool,
}

type ClipboardPasteOutcome = std::result::Result<crate::clipboard::ClipboardContent, String>;

struct BackgroundSenders {
    plugin_cmd: mpsc::UnboundedSender<PluginCommandOutcome>,
    shell_cmd: mpsc::UnboundedSender<ShellCommandOutcome>,
    clipboard_paste: mpsc::UnboundedSender<ClipboardPasteOutcome>,
}

struct BackgroundReceivers {
    plugin_cmd: mpsc::UnboundedReceiver<PluginCommandOutcome>,
    shell_cmd: mpsc::UnboundedReceiver<ShellCommandOutcome>,
    clipboard_paste: mpsc::UnboundedReceiver<ClipboardPasteOutcome>,
}

impl BackgroundSenders {
    fn channel() -> (Self, BackgroundReceivers) {
        let (plugin_cmd_tx, plugin_cmd_rx) = mpsc::unbounded_channel();
        let (shell_cmd_tx, shell_cmd_rx) = mpsc::unbounded_channel();
        let (clipboard_paste_tx, clipboard_paste_rx) = mpsc::unbounded_channel();
        (
            Self {
                plugin_cmd: plugin_cmd_tx,
                shell_cmd: shell_cmd_tx,
                clipboard_paste: clipboard_paste_tx,
            },
            BackgroundReceivers {
                plugin_cmd: plugin_cmd_rx,
                shell_cmd: shell_cmd_rx,
                clipboard_paste: clipboard_paste_rx,
            },
        )
    }
}

struct LoopContext<'ctx, B: Backend, F, R, E, K, W, C> {
    terminal: &'ctx mut Terminal<B>,
    terminal_width: &'ctx mut u16,
    app: &'ctx mut App,
    active_turn: &'ctx mut ActiveTurn,
    handlers: &'ctx mut LoopHandlers<F, R, E, K, W, C>,
    background_tx: &'ctx BackgroundSenders,
}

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
    B: SyncOutputBackend,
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
        LoopHandlers {
            start_turn,
            on_rewind,
            open_editor,
            fork_session: |_| Ok(None),
            switch_session: |_: &str| anyhow::bail!("no session store configured"),
            on_compact: |_, _| -> CompactFuture<'_> {
                Box::pin(async { Err(CompactionError::NothingToCompact) })
            },
        },
    )
    .await
}

async fn run_loop_with_fork<'a, B, S, F, R, E, K, W, C>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    mut handlers: LoopHandlers<F, R, E, K, W, C>,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    W: FnMut(&str) -> Result<Vec<Message>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
{
    let mut terminal_width = terminal.size()?.width;
    let mut active_turn = ActiveTurn {
        stream: None,
        steering: None,
    };
    let mut refresher = StatuslineRefresher::new();
    let (background_tx, mut background_rx) = BackgroundSenders::channel();
    let mut plugin_hint_rx = app.take_plugin_hint_receiver();
    let mut spinner_tick: Option<tokio::time::Interval> = None;

    let mut needs_redraw = true;
    let mut last_draw: Option<Instant> = None;
    let mut redraw_pending = false;
    let redraw_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(redraw_timer);

    loop {
        sync_spinner_interval(app.needs_spinner(), &mut spinner_tick);

        if needs_redraw {
            refresher.poll_refresh(app, terminal_width);
            draw_synchronized(terminal, app)?;
            needs_redraw = false;
            redraw_pending = false;
            last_draw = Some(Instant::now());
        }
        if app.should_quit() {
            break;
        }

        let statusline_debounce = refresher.debounce_deadline();
        tokio::select! {
            maybe_event = events.next() => {
                let mut ctx = LoopContext {
                    terminal,
                    terminal_width: &mut terminal_width,
                    app,
                    active_turn: &mut active_turn,
                    handlers: &mut handlers,
                    background_tx: &background_tx,
                };
                let control = handle_terminal_event(maybe_event, &mut ctx).await?;
                if matches!(control, LoopControl::Break) {
                    if redraw_pending {
                        draw_synchronized(terminal, app)?;
                    }
                    break;
                }
                needs_redraw = true;
            }

            maybe_agent = next_agent_event(&mut active_turn.stream), if active_turn.stream.is_some() => {
                let immediate = drain_agent_events(maybe_agent, app, &mut active_turn);
                schedule_agent_redraw(
                    immediate,
                    last_draw,
                    &mut needs_redraw,
                    &mut redraw_pending,
                    redraw_timer.as_mut(),
                );
            }

            () = &mut redraw_timer, if redraw_pending => {
                redraw_pending = false;
                needs_redraw = true;
            }

            () = next_spinner_tick(&mut spinner_tick), if spinner_tick.is_some() => {
                app.tick_spinner();
                needs_redraw = true;
            }

            Some(outcome) = background_rx.plugin_cmd.recv() => {
                apply_plugin_command_outcome(outcome, app, &mut active_turn, &mut handlers);
                needs_redraw = true;
            }

            Some(outcome) = background_rx.shell_cmd.recv() => {
                app.record_shell_result(
                    outcome.command,
                    outcome.output,
                    outcome.exit_code,
                    outcome.inject,
                );
                needs_redraw = true;
            }

            Some(outcome) = background_rx.clipboard_paste.recv() => {
                apply_clipboard_paste_outcome(app, outcome);
                needs_redraw = true;
            }

            maybe_hint = next_plugin_hint(&mut plugin_hint_rx), if plugin_hint_rx.is_some() => {
                handle_plugin_hint_event(maybe_hint, app, &mut plugin_hint_rx);
                needs_redraw = true;
            }

            Some(lines) = refresher.result_rx.recv(), if refresher.in_flight => {
                if app.statusline_lines() != lines.as_slice() {
                    app.set_statusline_lines(lines);
                    needs_redraw = true;
                }
                refresher.complete_in_flight();
            }

            () = sleep_until_optional(statusline_debounce), if statusline_debounce.is_some() => {
                refresher.flush_resize_debounce();
            }
        }
    }

    Ok(())
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    if let Some(at) = deadline {
        tokio::time::sleep_until(at).await;
    }
}

async fn handle_terminal_event<'a, B, F, R, E, K, W, C>(
    maybe_event: Option<io::Result<Event>>,
    ctx: &mut LoopContext<'_, B, F, R, E, K, W, C>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    W: FnMut(&str) -> Result<Vec<Message>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
{
    let Some(event_result) = maybe_event else {
        return Ok(LoopControl::Break);
    };
    match event_result? {
        Event::Key(key) => {
            let Some(action) = ctx.app.handle_key(key) else {
                return Ok(LoopControl::Continue);
            };
            handle_app_action(action, ctx).await
        }

        Event::Mouse(mouse) => {
            let Some(action) = ctx.app.handle_mouse(mouse) else {
                return Ok(LoopControl::Continue);
            };
            handle_app_action(action, ctx).await
        }

        Event::Paste(text) => {
            ctx.app.handle_paste(text);
            Ok(LoopControl::Continue)
        }

        Event::Resize(width, _) => {
            *ctx.terminal_width = width;
            Ok(LoopControl::Continue)
        }

        _ => Ok(LoopControl::Continue),
    }
}

async fn handle_app_action<'a, B, F, R, E, K, W, C>(
    action: AppAction,
    ctx: &mut LoopContext<'_, B, F, R, E, K, W, C>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    W: FnMut(&str) -> Result<Vec<Message>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
{
    match action {
        AppAction::Submit { text, attachments } => {
            let messages = ctx.app.submit_user_message(text, attachments);
            start_agent_turn(messages, ctx.active_turn, &mut ctx.handlers.start_turn);
        }

        AppAction::Steer { text, mode } => {
            if let Some(ref tx) = ctx.active_turn.steering
                && let Err(err) = tx.send(text, mode)
            {
                ctx.app
                    .push_system_message(format!("failed to send steering message: {err}"));
            }
        }

        AppAction::Rewind { turn_index, .. } => {
            if let Err(err) = (ctx.handlers.on_rewind)(turn_index, ctx.app.messages()) {
                ctx.app
                    .push_system_message(format!("failed to rewind session: {err}"));
            }
        }

        AppAction::OpenEditor => {
            match (ctx.handlers.open_editor)(ctx.terminal, &ctx.app.expanded_input())? {
                EditorOutcome::Updated(edited) => ctx.app.set_input(edited),
                EditorOutcome::Failed(err) => {
                    ctx.app.push_system_message(format!("editor failed: {err}"));
                }
            }
        }

        AppAction::ClearScreen => {
            ctx.terminal.clear()?;
        }

        AppAction::Fork(turn) => {
            apply_fork_result(ctx.app, (ctx.handlers.fork_session)(turn));
        }

        AppAction::SwitchSession(id) => {
            handle_switch_session(ctx.app, &id, &mut ctx.handlers.switch_session);
        }

        AppAction::ForkSession(source_id) => {
            handle_fork_session(ctx.app, &source_id, &mut ctx.handlers.switch_session);
        }

        AppAction::Compact(focus) => {
            let result = (ctx.handlers.on_compact)(focus, ctx.app.messages().to_vec()).await;
            apply_compact_result(ctx.app, result);
        }

        AppAction::RunShell { command, inject } => {
            spawn_shell_command(ctx.app, &ctx.background_tx.shell_cmd, command, inject);
        }

        AppAction::ShowStats(range) => handle_show_stats(ctx.app, range),

        AppAction::CopyToClipboard(text) => copy_and_report(ctx.app, &text),

        AppAction::PasteClipboard => {
            spawn_clipboard_paste(&ctx.background_tx.clipboard_paste);
        }

        AppAction::WriteFile { path, content } => write_file_and_report(ctx.app, &path, &content),

        AppAction::InvokePluginCommand {
            plugin,
            command,
            args,
        } => spawn_plugin_command(
            ctx.app,
            &ctx.background_tx.plugin_cmd,
            plugin,
            command,
            args,
        ),

        AppAction::Quit => return Ok(LoopControl::Break),
    }

    Ok(LoopControl::Continue)
}

fn start_agent_turn<F>(messages: Vec<Message>, active_turn: &mut ActiveTurn, start_turn: &mut F)
where
    F: FnMut(Vec<Message>, SteeringReceiver) -> AgentEventStream,
{
    let (tx, rx) = steering_channel();
    active_turn.steering = Some(tx);
    active_turn.stream = Some(start_turn(messages, rx));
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

fn handle_switch_session<W>(app: &mut App, session_id: &str, switch_session: &mut W)
where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    match switch_session(session_id) {
        Ok(messages) => {
            app.set_session_id(session_id.to_owned());
            app.replace_messages(messages);
            app.push_system_message(format!("Resumed session {session_id}"));
        }
        Err(err) => {
            app.push_system_message(format!("failed to resume session {session_id}: {err}"));
        }
    }
}

fn handle_fork_session<W>(app: &mut App, source_id: &str, switch_session: &mut W)
where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    let forked = app
        .session_store()
        .cloned()
        .ok_or_else(|| "no session store configured".to_owned())
        .and_then(|store| {
            let guard = store
                .lock()
                .map_err(|_| "session store lock poisoned".to_owned())?;
            guard
                .fork_session(source_id, None)
                .map_err(|err| err.to_string())
        });
    match forked {
        Ok(new_id) => match switch_session(&new_id) {
            Ok(messages) => {
                app.set_session_id(new_id.clone());
                app.replace_messages(messages);
                app.push_system_message(format!("Forked session {source_id} -> {new_id}"));
            }
            Err(err) => {
                app.push_system_message(format!(
                    "forked session {new_id}, but failed to switch: {err}"
                ));
            }
        },
        Err(err) => {
            app.push_system_message(format!("failed to fork session {source_id}: {err}"));
        }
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

fn spawn_shell_command(
    app: &App,
    tx: &mpsc::UnboundedSender<ShellCommandOutcome>,
    command: String,
    inject: bool,
) {
    let cwd = app.cwd().map(ToOwned::to_owned);
    let tx = tx.clone();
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

fn copy_and_report(app: &mut App, text: &str) {
    copy_and_report_to(app, &mut io::stdout(), text);
}

fn spawn_clipboard_paste(tx: &mpsc::UnboundedSender<ClipboardPasteOutcome>) {
    spawn_clipboard_paste_with(tx, crate::clipboard::read_clipboard);
}

fn spawn_clipboard_paste_with<F>(
    tx: &mpsc::UnboundedSender<ClipboardPasteOutcome>,
    read_clipboard: F,
) where
    F: FnOnce() -> anyhow::Result<crate::clipboard::ClipboardContent> + Send + 'static,
{
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = match tokio::task::spawn_blocking(read_clipboard).await {
            Ok(Ok(content)) => Ok(content),
            Ok(Err(err)) => Err(format!("{err:#}")),
            Err(err) => Err(err.to_string()),
        };
        _ = tx.send(outcome);
    });
}

fn apply_clipboard_paste_outcome(app: &mut App, outcome: ClipboardPasteOutcome) {
    match outcome {
        Ok(crate::clipboard::ClipboardContent::Image { media_type, bytes }) => {
            app.attach_bytes(&bytes, media_type, None);
        }

        Ok(crate::clipboard::ClipboardContent::Text(text)) => {
            app.handle_paste(text);
        }

        Err(err) => {
            app.push_system_message(format!("clipboard paste failed: {err}"));
        }
    }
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

fn spawn_plugin_command(
    app: &mut App,
    tx: &mpsc::UnboundedSender<PluginCommandOutcome>,
    plugin: String,
    command: String,
    args: String,
) {
    let Some(client) = app.plugin_by_name(&plugin) else {
        app.push_system_message(format!("plugin `{plugin}` is not available"));
        return;
    };
    let cmd_ctx = app.plugin_command_context();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = client.invoke_command(&command, &args, &cmd_ctx).await;
        _ = tx.send(PluginCommandOutcome {
            plugin,
            command,
            result,
        });
    });
}

async fn next_agent_event(stream: &mut Option<AgentEventStream>) -> Option<AgentEvent> {
    match stream {
        Some(inner) => inner.next().await,
        None => None,
    }
}

/// Applies `first` and drains any additional immediately-ready agent events from the stream.
///
/// Returns `true` if any applied event requires an immediate redraw (turn completion, error, or
/// stream EOF).
fn drain_agent_events(
    first: Option<AgentEvent>,
    app: &mut App,
    active_turn: &mut ActiveTurn,
) -> bool {
    let mut immediate = handle_agent_event(first, app, active_turn);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(stream) = active_turn.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if handle_agent_event(next, app, active_turn) {
            immediate = true;
        }
    }
    immediate
}

fn sync_spinner_interval(active: bool, spinner_tick: &mut Option<tokio::time::Interval>) {
    if active && spinner_tick.is_none() {
        let mut interval = tokio::time::interval_at(
            Instant::now() + SPINNER_TICK_INTERVAL,
            SPINNER_TICK_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        *spinner_tick = Some(interval);
    } else if !active && spinner_tick.is_some() {
        *spinner_tick = None;
    }
}

fn schedule_agent_redraw(
    immediate: bool,
    last_draw: Option<Instant>,
    needs_redraw: &mut bool,
    redraw_pending: &mut bool,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    if immediate {
        *needs_redraw = true;
        return;
    }
    match last_draw {
        Some(prev) if prev.elapsed() < FRAME_INTERVAL => {
            if !*redraw_pending {
                redraw_timer.reset(prev + FRAME_INTERVAL);
                *redraw_pending = true;
            }
        }
        _ => {
            *needs_redraw = true;
        }
    }
}

async fn next_spinner_tick(interval: &mut Option<tokio::time::Interval>) {
    if let Some(inner) = interval {
        _ = inner.tick().await;
    }
}

fn handle_agent_event(
    maybe_agent: Option<AgentEvent>,
    app: &mut App,
    active_turn: &mut ActiveTurn,
) -> bool {
    let Some(event) = maybe_agent else {
        active_turn.stream = None;
        active_turn.steering = None;
        if app.is_busy() {
            app.apply_agent_event(AgentEvent::Error("agent stream ended unexpectedly".into()));
        }
        return true;
    };
    let immediate = matches!(event, AgentEvent::Done { .. } | AgentEvent::Error(_));
    if let AgentEvent::TurnUsage(usage) = &event {
        record_turn_usage(app, *usage);
    }
    app.apply_agent_event(event);
    immediate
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

fn apply_plugin_command_outcome<F, R, E, K, W, C>(
    outcome: PluginCommandOutcome,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    handlers: &mut LoopHandlers<F, R, E, K, W, C>,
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

async fn next_plugin_hint(
    rx: &mut Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
) -> Option<(String, PluginHint)> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => None,
    }
}

fn handle_plugin_hint_event(
    maybe_hint: Option<(String, PluginHint)>,
    app: &mut App,
    plugin_hint_rx: &mut Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
) {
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
            *plugin_hint_rx = None;
        }
    }
}

#[cfg(test)]
mod tests;
