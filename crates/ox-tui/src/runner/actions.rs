//! [`AppAction`] execution and background task helpers for the TUI runner.

mod compact;
mod model;
mod plugins;
mod session;
mod shell_clipboard;
mod turns;

use anyhow::Result;
use ratatui::backend::Backend;

#[cfg(test)]
pub(super) use self::compact::apply_compact_result;
pub(super) use self::compact::{
    apply_compact_outcome, apply_recap_outcome, cancel_active_recap, spawn_idle_compact,
    spawn_recap,
};
use self::compact::{handle_compact_action, handle_recap_action};
use self::model::{handle_set_reasoning_effort, handle_switch_model};
pub(super) use self::model::{set_agent_reasoning_effort, switch_agent_model};
pub(super) use self::plugins::{
    apply_plugin_command_outcome, apply_plugin_load_outcome, apply_service_restart_outcome,
    apply_single_plugin_task_outcome, spawn_plugin_load, spawn_plugin_view_resize_refresh,
};
#[cfg(test)]
pub(super) use self::plugins::{
    apply_plugin_reload_outcome, reconcile_session_mode_after_plugin_load, spawn_plugin_command,
    spawn_service_restart, spawn_single_plugin_reload,
};
use self::plugins::{
    handle_invoke_plugin_action, handle_reload_plugin, handle_reload_plugins,
    handle_restart_plugin_service,
};
#[cfg(test)]
pub(super) use self::session::{
    format_file_restore_summary, handle_fork_session, handle_switch_session,
};
use self::session::{
    handle_archive_session_action, handle_clear_action, handle_execute_rewind_action,
    handle_fork_action, handle_fork_session_action, handle_rewind_action,
    handle_switch_session_action,
};
pub(super) use self::session::{rewind_agent_session, switch_agent_session};
#[cfg(test)]
pub(super) use self::shell_clipboard::{
    MAX_SHELL_OUTPUT_BYTES, copy_and_report_to, format_shell_output, run_local_shell_command,
    run_local_shell_command_with_cancel, spawn_clipboard_paste_with,
};
pub(super) use self::shell_clipboard::{
    apply_clipboard_paste_outcome, spawn_diff_refresh, write_file_and_report,
};
use self::shell_clipboard::{
    copy_and_report, handle_run_doctor, handle_run_shell_action, spawn_clipboard_paste,
};
use self::turns::{
    handle_cancel_task, handle_list_peers, handle_open_side_chat, handle_send_subagent_message,
    handle_side_list, handle_steer_action, handle_submit_action, start_btw_question,
    start_side_chat_turn,
};
pub(super) use self::turns::{persist_agent_turn_messages, start_mailbox_turn};
use super::{
    ActiveBackgroundOp, ActiveTurn, EditorOutcome, LoopContext, LoopControl, RunnerHost,
    TurnPersistence, prune_injected_peer_mail, reconcile_persisted_history_after_incomplete_turn,
};
use crate::app::{App, AppAction, MOUSE_CAPTURE_NOTICE_KEY, MOUSE_CAPTURE_NOTICE_TTL};
use crate::notices::{Notice, NoticeSeverity};

pub(super) async fn handle_app_action<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    action: AppAction,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    match action {
        AppAction::Submit { text, attachments } => handle_submit_action(ctx, text, attachments),
        AppAction::Steer { message, mode } => handle_steer_action(ctx, message, mode),
        AppAction::AskSideQuestion(question) => {
            start_btw_question(ctx.app, &question, &mut ctx.state.active_btw, ctx.host);
        }
        AppAction::CancelSideQuestion => ctx.state.active_btw.cancel_and_clear(),
        AppAction::Rewind {
            turn_index,
            prefill,
        } => handle_rewind_action(ctx, turn_index, prefill),
        AppAction::ExecuteRewind {
            turn_index,
            prefill,
            mode,
            conflict_policy,
        } => handle_execute_rewind_action(ctx, turn_index, prefill, mode, conflict_policy),
        AppAction::OpenEditor => handle_open_editor(ctx)?,
        AppAction::Clear => handle_clear_action(ctx),
        AppAction::ClearScreen => ctx.terminal.clear()?,
        AppAction::Fork {
            turn_index,
            prefill,
        } => handle_fork_action(ctx, turn_index, prefill),
        AppAction::OpenSideChat { topic, session_id } => handle_open_side_chat(
            ctx.app,
            topic.as_deref(),
            session_id.as_deref(),
            &mut ctx.state.active_side,
            ctx.host,
        ),
        AppAction::SubmitSideChat { prompt } => {
            start_side_chat_turn(ctx.app, prompt, &mut ctx.state.active_side, ctx.host);
        }
        AppAction::CancelSideChat => ctx.state.active_side.cancel_and_clear(),
        AppAction::RefreshDiff {
            scope,
            generation,
            manual,
        } => spawn_diff_refresh(ctx.app, scope, generation, manual, &ctx.state.background_tx),
        AppAction::CancelTask(task_id) => {
            handle_cancel_task(ctx.app, task_id, &ctx.state.background_tx);
        }
        AppAction::SendSubagentMessage { to, body } => {
            handle_send_subagent_message(ctx.app, &to, &body);
        }
        AppAction::ListSideChats => handle_side_list(ctx.app),
        AppAction::ListPeers => handle_list_peers(ctx.app).await,
        AppAction::ArchiveSession => handle_archive_session_action(ctx),
        AppAction::SwitchSession(id) => handle_switch_session_action(ctx, &id),
        AppAction::ForkSession {
            session_id,
            at,
            title,
        } => handle_fork_session_action(ctx, &session_id, at, title.as_deref()),
        AppAction::Compact(focus) => handle_compact_action(ctx, focus),
        AppAction::RequestRecap { manual } => handle_recap_action(ctx, manual),
        AppAction::RunShell { command, inject } => handle_run_shell_action(ctx, command, inject),
        AppAction::CopyToClipboard(text) => copy_and_report(ctx.app, &text, None),
        AppAction::CopyCodeBlock { block, text } => copy_and_report(ctx.app, &text, Some(block)),
        AppAction::PasteClipboard => spawn_clipboard_paste(&ctx.state.background_tx),
        AppAction::WriteFile { path, content } => write_file_and_report(ctx.app, &path, &content),
        AppAction::InvokePluginCommand {
            plugin,
            command,
            args,
        } => handle_invoke_plugin_action(ctx, plugin, command, args),
        AppAction::ReloadPlugins => handle_reload_plugins(ctx),
        AppAction::ReloadPlugin(name) => handle_reload_plugin(ctx, name),
        AppAction::RestartPluginService { plugin, service } => {
            handle_restart_plugin_service(ctx, plugin, service);
        }
        AppAction::RunDoctor { generation } => handle_run_doctor(ctx, generation),
        AppAction::SwitchModel(target) => handle_switch_model(ctx, &target),
        AppAction::SetReasoningEffort(requested) => handle_set_reasoning_effort(ctx, requested),
        AppAction::SetSessionMode(mode) => ctx.host.set_session_mode(mode),
        AppAction::SetMouseCapture(enabled) => handle_set_mouse_capture(ctx, enabled),
        AppAction::InterruptTurn => {
            handle_interrupt_turn(
                ctx.app,
                &mut ctx.state.turn_persistence,
                &mut ctx.state.active_turn,
                &mut ctx.state.active_manual_compact,
            );
        }
        AppAction::Suspend => handle_suspend_action(ctx)?,
        AppAction::Quit => return Ok(handle_quit_action(ctx)),
    }

    Ok(LoopControl::Continue)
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

fn handle_set_mouse_capture<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    enabled: bool,
) {
    let (severity, msg) = match ctx.host.set_mouse_capture(ctx.terminal, enabled) {
        Ok(()) => {
            ctx.app.set_mouse_capture(enabled);
            let msg = if enabled {
                "Mouse capture: on (session only)"
            } else {
                "Mouse capture: off — native text selection enabled (session only)"
            };
            (NoticeSeverity::Info, msg.to_owned())
        }
        Err(err) => {
            let msg = match (enabled, ctx.app.mouse_capture()) {
                (true, true) => format!("Failed to enable mouse capture (still on): {err}"),
                (true, false) => format!("Failed to enable mouse capture (still off): {err}"),
                (false, true) => format!(
                    "Failed to disable mouse capture (still on, hold Shift to select): {err}"
                ),
                (false, false) => format!("Failed to disable mouse capture (still off): {err}"),
            };
            (NoticeSeverity::Error, msg)
        }
    };

    if ctx.app.fullscreen().is_some() {
        ctx.app.remove_notice(MOUSE_CAPTURE_NOTICE_KEY);
        ctx.app
            .set_fullscreen_notice(severity, msg, MOUSE_CAPTURE_NOTICE_TTL);
    } else {
        ctx.app.upsert_notice(
            Notice::new(MOUSE_CAPTURE_NOTICE_KEY, severity, msg)
                .queued_for(MOUSE_CAPTURE_NOTICE_TTL),
        );
    }
}

fn handle_interrupt_turn(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    active_manual_compact: &mut ActiveBackgroundOp,
) {
    prune_injected_peer_mail(app, active_turn);
    active_turn.cancel_and_clear();
    active_manual_compact.cancel_and_clear();
    app.clear_restarting_plugins();
    reconcile_persisted_history_after_incomplete_turn(app, turn_persistence);
}

fn handle_suspend_action<B, H>(ctx: &mut LoopContext<'_, B, H>) -> Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    ctx.host.on_suspend(ctx.terminal)?;
    let size = ctx.terminal.size()?;
    ctx.state.terminal_size = (size.width, size.height);
    Ok(())
}

fn handle_quit_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) -> LoopControl {
    ctx.cancel_all_active();
    LoopControl::Break
}
