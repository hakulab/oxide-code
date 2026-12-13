//! [`AppAction`] execution and background task helpers for the TUI runner.

use std::io;
use std::path::Path;
use std::process::Stdio;

use anyhow::Result;
use ox_core::agent::{Agent, AgentEvent, CancellationToken, steering_channel};
use ox_core::compaction::CompactionError;
use ox_core::message::Message;
use ox_core::plugin::PluginCommandOutputMode;
use ox_core::session::{ForkPoint, RewindTarget, SessionError};
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::{
    ActiveBtw, ActiveTurn, ClipboardPasteOutcome, CompactResult, EditorOutcome, LoopContext,
    LoopControl, PluginCommandOutcome, RunnerHost, ShellCommandOutcome,
};
use crate::app::{App, AppAction};
use crate::clipboard::{ClipboardContent, copy_to_clipboard, read_clipboard};
use crate::input::command::SideChatCmd;
use crate::render::plugin_view_types::CachedPluginView;
use crate::transcript::text_line_and_byte_counts;

/// Maximum bytes retained from a local `!` / `!!` shell command output (64 KiB).
pub(super) const MAX_SHELL_OUTPUT_BYTES: usize = 64 * 1024;

pub(super) async fn handle_app_action<B, H>(
    action: AppAction,
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    match action {
        AppAction::Submit { text, attachments } => {
            let messages = ctx.app.submit_user_message(text, attachments);
            start_agent_turn(ctx.app, messages, ctx.active_turn, ctx.host);
        }

        AppAction::Steer { message, mode } => {
            if let Some(ref tx) = ctx.active_turn.steering
                && tx.send(message, mode).is_err()
            {
                ctx.app
                    .push_system_message("failed to send steering message: agent turn ended");
            }
        }

        AppAction::AskSideQuestion(question) => {
            start_btw_question(ctx.app, &question, ctx.active_btw, ctx.host);
        }

        AppAction::CancelSideQuestion => {
            ctx.active_btw.cancel_and_clear();
        }

        AppAction::Rewind { turn_index, .. } => {
            if let Err(err) = ctx.host.on_rewind(turn_index) {
                ctx.app
                    .push_system_message(format!("failed to rewind session: {err}"));
            }
        }

        AppAction::OpenEditor => handle_open_editor(ctx)?,

        AppAction::ClearScreen => {
            ctx.terminal.clear()?;
        }

        AppAction::Fork(turn) => {
            apply_fork_result(ctx.app, ctx.host.fork_session(turn));
        }

        AppAction::SideChat(cmd) => {
            handle_side_chat(ctx.app, cmd, &mut |sid| ctx.host.switch_session(sid));
        }

        AppAction::SwitchSession(id) => {
            handle_switch_session(ctx.app, &id, &mut |sid| ctx.host.switch_session(sid));
        }

        AppAction::ForkSession {
            session_id,
            at,
            title,
        } => handle_fork_session(ctx.app, &session_id, at, title.as_deref(), &mut |sid| {
            ctx.host.switch_session(sid)
        }),

        AppAction::Compact(focus) => {
            let result = ctx
                .host
                .on_compact(focus, ctx.app.messages().to_vec())
                .await;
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
            ctx.host.on_suspend(ctx.terminal)?;
            let size = ctx.terminal.size()?;
            *ctx.terminal_size = (size.width, size.height);
        }

        AppAction::Quit => {
            ctx.active_btw.cancel_and_clear();
            ctx.shell_cancel.cancel();
            return Ok(LoopControl::Break);
        }
    }

    Ok(LoopControl::Continue)
}

fn start_agent_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    messages: Vec<Message>,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    let (tx, rx) = steering_channel();
    let cancel = CancellationToken::new();
    app.set_active_steering(Some(tx.clone()));
    active_turn.steering = Some(tx);
    active_turn.cancel = Some(cancel.clone());
    active_turn.tool_starts.clear();
    active_turn.reset_model_turn();
    active_turn.stream = Some(host.start_turn(messages, rx, cancel));
}

fn start_btw_question<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    question: &str,
    active_btw: &mut ActiveBtw,
    host: &mut H,
) {
    active_btw.cancel_and_clear();
    let cancel = CancellationToken::new();
    let history = app.messages().to_vec();
    match host.start_ephemeral_fork(history, question.to_owned(), cancel.clone()) {
        Ok(stream) => {
            app.open_side_question(question);
            active_btw.cancel = Some(cancel);
            active_btw.stream = Some(stream);
        }

        Err(err) => {
            app.push_system_message(format!("side question failed: {err}"));
        }
    }
}

fn handle_open_editor<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) -> Result<()> {
    match ctx
        .host
        .open_editor(ctx.terminal, &ctx.app.expanded_input())?
    {
        EditorOutcome::Updated(edited) => ctx.app.set_input(edited),
        EditorOutcome::Failed(err) => {
            ctx.app.push_system_message(format!("editor failed: {err}"));
        }
    }
    Ok(())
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
            app.clear_side_return_stack();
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

fn handle_side_chat<W>(app: &mut App, cmd: SideChatCmd, switch_session: &mut W)
where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    match cmd {
        SideChatCmd::Open(topic) => handle_side_open(app, topic.as_deref(), switch_session),
        SideChatCmd::Back => handle_side_back(app, switch_session),
        SideChatCmd::List => handle_side_list(app),
    }
}

fn handle_side_open<W>(app: &mut App, topic: Option<&str>, switch_session: &mut W)
where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    let Some(store) = app.session_store().cloned() else {
        app.push_system_message("Session persistence is disabled, cannot open a side chat.");
        return;
    };
    let Some(current_id) = app.session_id().map(ToOwned::to_owned) else {
        app.push_system_message("Session persistence is disabled, cannot open a side chat.");
        return;
    };
    let title = topic.unwrap_or("Side chat");
    let forked = store
        .lock()
        .map_err(|_| "session store lock poisoned".to_owned())
        .and_then(|guard| {
            guard
                .fork_session_with_title(&current_id, ForkPoint::Head, Some(title))
                .map(|record| record.id)
                .map_err(|err| err.to_string())
        });
    match forked {
        Ok(new_id) => match switch_session(&new_id) {
            Ok(messages) => {
                app.push_side_return(current_id);
                app.set_session_id(new_id.clone());
                app.replace_messages(messages);
                app.push_system_message(format!("Opened side chat '{title}' -> {new_id}"));
            }

            Err(err) => {
                app.push_system_message(format!(
                    "forked side chat {new_id}, but failed to switch: {err}"
                ));
            }
        },

        Err(err) => {
            app.push_system_message(format!("failed to open side chat: {err}"));
        }
    }
}

fn handle_side_back<W>(app: &mut App, switch_session: &mut W)
where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    let target_id = app.pop_side_return().or_else(|| {
        let store = app.session_store()?;
        let current_id = app.session_id()?;
        let guard = store.lock().ok()?;
        guard
            .get_session(current_id)
            .ok()
            .flatten()
            .and_then(|record| record.parent_session_id)
    });
    let Some(parent_id) = target_id else {
        app.push_system_message("No parent session to return to.");
        return;
    };
    switch_session_preserving_stack(app, &parent_id, false, switch_session);
}

fn handle_side_list(app: &mut App) {
    let Some(store) = app.session_store().cloned() else {
        app.push_system_message("Session persistence is disabled, cannot list side chats.");
        return;
    };
    let Some(current_id) = app.session_id().map(ToOwned::to_owned) else {
        app.push_system_message("Session persistence is disabled, cannot list side chats.");
        return;
    };
    let children = store
        .lock()
        .map_err(|_| "session store lock poisoned".to_owned())
        .and_then(|guard| {
            guard
                .list_child_sessions(&current_id)
                .map_err(|err| err.to_string())
        });
    match children {
        Ok(list) if list.is_empty() => {
            app.push_system_message("No side chats for this session.");
        }

        Ok(list) => {
            app.open_side_chat_list(&list);
        }

        Err(err) => {
            app.push_system_message(format!("failed to list side chats: {err}"));
        }
    }
}

pub(super) fn handle_switch_session<W>(app: &mut App, session_id: &str, switch_session: &mut W)
where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    switch_session_preserving_stack(app, session_id, true, switch_session);
}

fn switch_session_preserving_stack<W>(
    app: &mut App,
    session_id: &str,
    clear_side_stack: bool,
    switch_session: &mut W,
) where
    W: FnMut(&str) -> Result<Vec<Message>>,
{
    match switch_session(session_id) {
        Ok(messages) => {
            if clear_side_stack {
                app.clear_side_return_stack();
            }
            app.set_session_id(session_id.to_owned());
            app.replace_messages(messages);
            app.push_system_message(format!("Resumed session {session_id}"));
        }
        Err(err) => {
            app.push_system_message(format!("failed to resume session {session_id}: {err}"));
        }
    }
}

pub(super) fn handle_fork_session<W>(
    app: &mut App,
    source_id: &str,
    at: ForkPoint,
    title: Option<&str>,
    switch_session: &mut W,
) where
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
                .fork_session_with_title(source_id, at, title)
                .map(|record| record.id)
                .map_err(|err| err.to_string())
        });
    match forked {
        Ok(new_id) => match switch_session(&new_id) {
            Ok(messages) => {
                app.clear_side_return_stack();
                app.set_session_id(new_id.clone());
                app.replace_messages(messages);
                let notice = match title {
                    Some(fork_title) if matches!(at, ForkPoint::BeforeCompaction(_)) => {
                        format!("Forked '{fork_title}' -> {new_id}")
                    }
                    _ => format!("Forked session {source_id} -> {new_id}"),
                };
                app.push_system_message(notice);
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
    spawn_plugin_command_inner(app, tx, plugin, command, args, viewport, None);
}

pub(super) fn spawn_plugin_view_resize_refresh(
    app: &mut App,
    tx: &mpsc::UnboundedSender<PluginCommandOutcome>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: u64,
) {
    spawn_plugin_command_inner(
        app,
        tx,
        plugin,
        command,
        args,
        viewport,
        Some(resize_generation),
    );
}

fn spawn_plugin_command_inner(
    app: &mut App,
    tx: &mpsc::UnboundedSender<PluginCommandOutcome>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: Option<u64>,
) {
    let Some(client) = app.plugin_by_name(&plugin) else {
        if resize_generation.is_none() {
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
            resize_generation,
            parsed_view,
            result,
        });
    });
}

pub(super) fn apply_plugin_command_outcome<B: Backend, H: RunnerHost<B>>(
    outcome: PluginCommandOutcome,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    if let Some(expected_generation) = outcome.resize_generation {
        if outcome.result.is_ok()
            && let Some(view) = outcome.parsed_view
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
                        start_agent_turn(app, messages, active_turn, host);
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
