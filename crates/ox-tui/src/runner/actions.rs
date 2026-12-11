//! [`AppAction`] execution and background task helpers for the TUI runner.

use std::io;
use std::path::Path;
use std::process::Stdio;

use anyhow::Result;
use ox_core::agent::{
    Agent, AgentEvent, AgentEventStream, CancellationToken, SteeringReceiver, steering_channel,
};
use ox_core::compaction::CompactionError;
use ox_core::message::Message;
use ox_core::plugin::PluginCommandOutputMode;
use ox_core::session::{ForkPoint, RewindTarget, SessionError};
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::{
    ActiveTurn, ClipboardPasteOutcome, CompactFuture, CompactResult, EditorOutcome, LoopContext,
    LoopControl, LoopHandlers, PluginCommandOutcome, ShellCommandOutcome,
};
use crate::app::{App, AppAction};
use crate::clipboard::{ClipboardContent, copy_to_clipboard, read_clipboard};
use crate::render::plugin_view_types::CachedPluginView;
use crate::transcript::text_line_and_byte_counts;

/// Maximum bytes retained from a local `!` / `!!` shell command output (64 KiB).
pub(super) const MAX_SHELL_OUTPUT_BYTES: usize = 64 * 1024;

pub(super) async fn handle_app_action<'a, B, F, R, E, K, W, C, U, M>(
    action: AppAction,
    ctx: &mut LoopContext<'_, B, F, R, E, K, W, C, U, M>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    F: FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> Result<EditorOutcome>,
    K: FnMut(Option<usize>) -> Result<Option<(String, Option<Vec<Message>>)>>,
    W: FnMut(&str) -> Result<Vec<Message>>,
    C: FnMut(Option<String>, Vec<Message>) -> CompactFuture<'a>,
    U: FnMut(&mut Terminal<B>) -> Result<()>,
{
    match action {
        AppAction::Submit { text, attachments } => {
            let messages = ctx.app.submit_user_message(text, attachments);
            start_agent_turn(
                ctx.app,
                messages,
                ctx.active_turn,
                &mut ctx.handlers.start_turn,
            );
        }

        AppAction::Steer { message, mode } => {
            if let Some(ref tx) = ctx.active_turn.steering
                && tx.send(message, mode).is_err()
            {
                ctx.app
                    .push_system_message("failed to send steering message: agent turn ended");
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
            spawn_shell_command(
                ctx.app,
                &ctx.background_tx.shell_cmd,
                ctx.shell_cancel.child_token(),
                command,
                inject,
            );
        }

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
            *ctx.terminal_size,
        ),

        AppAction::InterruptTurn => {
            ctx.active_turn.cancel_and_clear();
        }

        AppAction::Suspend => {
            (ctx.handlers.on_suspend)(ctx.terminal)?;
            let size = ctx.terminal.size()?;
            *ctx.terminal_size = (size.width, size.height);
        }

        AppAction::Quit => {
            ctx.shell_cancel.cancel();
            return Ok(LoopControl::Break);
        }
    }

    Ok(LoopControl::Continue)
}

fn start_agent_turn<F>(
    app: &mut App,
    messages: Vec<Message>,
    active_turn: &mut ActiveTurn,
    start_turn: &mut F,
) where
    F: FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream,
{
    let (tx, rx) = steering_channel();
    let cancel = CancellationToken::new();
    app.set_active_steering(Some(tx.clone()));
    active_turn.steering = Some(tx);
    active_turn.cancel = Some(cancel.clone());
    active_turn.tool_starts.clear();
    active_turn.reset_model_turn();
    active_turn.stream = Some(start_turn(messages, rx, cancel));
}

pub(super) fn rewind_agent_session(agent: &Agent, turn_index: usize) -> Result<(), String> {
    let Some((store, session_id)) = agent.session() else {
        return Ok(());
    };
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .rewind(session_id, RewindTarget::BeforeUserTurn(turn_index))
        .map(|_| ())
        .map_err(|err| err.to_string())
}

pub(super) fn fork_agent_session(
    agent: &mut Agent,
    turn: Option<usize>,
) -> Result<Option<(String, Option<Vec<Message>>)>> {
    let Some((store, session_id)) = agent.session() else {
        return Ok(None);
    };
    let at = turn.map_or(ForkPoint::Head, ForkPoint::UserTurn);
    let (new_id, synced_messages) = {
        let guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let new_id = guard.fork_session(session_id, at)?.id;
        let synced_messages = turn
            .map(|_| guard.load_hydrated_active_messages(&new_id))
            .transpose()?;
        (new_id, synced_messages)
    };
    agent.set_session_id(new_id.clone());
    Ok(Some((new_id, synced_messages)))
}

pub(super) fn switch_agent_session(agent: &mut Agent, session_id: &str) -> Result<Vec<Message>> {
    let Some((store, _)) = agent.session() else {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        }
        .into());
    };
    let active_messages = {
        let guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.get_session(session_id)?.is_none() {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            }
            .into());
        }
        guard.load_hydrated_active_messages(session_id)?
    };
    agent.set_session_id(session_id);
    Ok(active_messages)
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

pub(super) fn handle_switch_session<W>(app: &mut App, session_id: &str, switch_session: &mut W)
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

pub(super) fn handle_fork_session<W>(app: &mut App, source_id: &str, switch_session: &mut W)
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
                .fork_session(source_id, ForkPoint::Head)
                .map(|record| record.id)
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

pub(super) fn apply_compact_result(app: &mut App, result: CompactResult) {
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
    cancel: CancellationToken,
    command: String,
    inject: bool,
) {
    let cwd = app.cwd().map(ToOwned::to_owned);
    let tx = tx.clone();
    tokio::spawn(async move {
        let (output, exit_code) =
            run_local_shell_command_with_cancel(&command, cwd.as_deref(), cancel).await;
        _ = tx.send(ShellCommandOutcome {
            command,
            output,
            exit_code,
            inject,
        });
    });
}

#[cfg(test)]
pub(super) async fn run_local_shell_command(
    command: &str,
    cwd: Option<&str>,
) -> (String, Option<i32>) {
    let cancel = CancellationToken::new();
    run_local_shell_command_with_cancel(command, cwd, cancel).await
}

pub(super) async fn run_local_shell_command_with_cancel(
    command: &str,
    cwd: Option<&str>,
    cancel: CancellationToken,
) -> (String, Option<i32>) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = match ProcessGroupChild::spawn(&mut cmd) {
        Ok(child) => child,
        Err(err) => return (format!("failed to execute shell command: {err}"), None),
    };
    match child.wait_with_output(None, None, Some(&cancel)).await {
        Ok(ProcessOutput::Completed(output)) => (
            format_shell_output(&output.stdout, &output.stderr),
            output.status.code(),
        ),
        Ok(ProcessOutput::Cancelled | ProcessOutput::TimedOut) => ("[cancelled]".to_owned(), None),
        Err(err) => (format!("failed to execute shell command: {err}"), None),
    }
}

pub(super) fn format_shell_output(stdout: &[u8], stderr: &[u8]) -> String {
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
        &decoded[..decoded.floor_char_boundary(MAX_SHELL_OUTPUT_BYTES)]
    } else {
        decoded.as_ref()
    };
    let mut text = slice.trim_end().to_owned();
    if truncated {
        text.push_str("\n... [output truncated at 64 KiB]");
    }
    text
}

fn copy_and_report(app: &mut App, text: &str) {
    copy_and_report_to(app, &mut io::stdout(), text);
}

pub(super) fn copy_and_report_to<W: io::Write>(app: &mut App, writer: &mut W, text: &str) {
    match copy_to_clipboard(writer, text) {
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

fn spawn_clipboard_paste(tx: &mpsc::UnboundedSender<ClipboardPasteOutcome>) {
    spawn_clipboard_paste_with(tx, read_clipboard);
}

pub(super) fn spawn_clipboard_paste_with<F>(
    tx: &mpsc::UnboundedSender<ClipboardPasteOutcome>,
    read_fn: F,
) where
    F: FnOnce() -> Result<ClipboardContent> + Send + 'static,
{
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = match tokio::task::spawn_blocking(read_fn).await {
            Ok(Ok(content)) => Ok(content),
            Ok(Err(err)) => Err(format!("{err:#}")),
            Err(err) => Err(err.to_string()),
        };
        _ = tx.send(outcome);
    });
}

pub(super) fn apply_clipboard_paste_outcome(app: &mut App, outcome: ClipboardPasteOutcome) {
    match outcome {
        Ok(ClipboardContent::Image { media_type, bytes }) => {
            app.attach_bytes(&bytes, media_type, None);
        }

        Ok(ClipboardContent::Text(text)) => {
            app.handle_paste(text);
        }

        Err(err) => {
            app.push_system_message(format!("clipboard paste failed: {err}"));
        }
    }
}

pub(super) fn write_file_and_report(app: &mut App, path: &Path, content: &str) {
    match ox_sys::fs::atomic_write_private(path, content) {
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

pub(super) fn spawn_plugin_command(
    app: &mut App,
    tx: &mpsc::UnboundedSender<PluginCommandOutcome>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
) {
    spawn_plugin_command_inner(app, tx, plugin, command, args, viewport, false, None);
}

pub(super) fn spawn_plugin_view_resize_refresh(
    app: &mut App,
    tx: &mpsc::UnboundedSender<PluginCommandOutcome>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    expected_generation: u64,
) {
    spawn_plugin_command_inner(
        app,
        tx,
        plugin,
        command,
        args,
        viewport,
        true,
        Some(expected_generation),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "dispatches both interactive and resize-refresh plugin command invocations"
)]
fn spawn_plugin_command_inner(
    app: &mut App,
    tx: &mpsc::UnboundedSender<PluginCommandOutcome>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    is_resize_refresh: bool,
    expected_generation: Option<u64>,
) {
    let Some(client) = app.plugin_by_name(&plugin) else {
        if !is_resize_refresh {
            app.push_system_message(format!("plugin `{plugin}` is not available"));
        }
        return;
    };
    let cmd_ctx = app.plugin_command_context(Some(viewport));
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = client.invoke_command(&command, &args, &cmd_ctx).await;
        let parsed_view = match &result {
            Ok(output) => {
                output
                    .view
                    .clone()
                    .and_then(|raw| match CachedPluginView::from_value(raw) {
                        Ok(view) => Some(view),
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin,
                                command = %command,
                                error = %format_args!("{err:#}"),
                                "ignoring malformed plugin view payload"
                            );
                            None
                        }
                    })
            }
            Err(_) => None,
        };
        _ = tx.send(PluginCommandOutcome {
            plugin,
            command,
            args,
            viewport,
            is_resize_refresh,
            expected_generation,
            parsed_view,
            result,
        });
    });
}

pub(super) fn apply_plugin_command_outcome<F, R, E, K, W, C, U, M>(
    outcome: PluginCommandOutcome,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    handlers: &mut LoopHandlers<F, R, E, K, W, C, U, M>,
) where
    F: FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream,
{
    if outcome.is_resize_refresh {
        if outcome.result.is_ok()
            && let Some(view) = outcome.parsed_view
            && let Some(expected_generation) = outcome.expected_generation
        {
            _ = app.apply_plugin_view_resize(
                &outcome.plugin,
                &outcome.command,
                view,
                outcome.args,
                outcome.viewport,
                expected_generation,
            );
        }
        return;
    }

    match outcome.result {
        Ok(output) => {
            if let Some(view) = outcome.parsed_view
                && !view.tabs.is_empty()
            {
                app.open_plugin_view(
                    outcome.plugin,
                    outcome.command,
                    view,
                    outcome.args,
                    outcome.viewport,
                );
                return;
            }
            match output.mode {
                PluginCommandOutputMode::Markdown => app.push_markdown_message(output.content),

                PluginCommandOutputMode::System => app.push_system_message(output.content),

                PluginCommandOutputMode::Prompt => {
                    if app.is_busy() {
                        app.push_system_message(
                            "cannot submit plugin prompt while a turn is in progress",
                        );
                    } else {
                        let messages = app.submit_user_message(output.content, Vec::new());
                        start_agent_turn(app, messages, active_turn, &mut handlers.start_turn);
                    }
                }
            }
        }

        Err(err) => {
            app.push_system_message(format!(
                "plugin `{}` command `/{}` failed: {err}",
                outcome.plugin, outcome.command
            ));
        }
    }
}
