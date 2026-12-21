//! [`AppAction`] execution and background task helpers for the TUI runner.

mod compact;
mod model;
mod plugins;
mod session;
mod shell_clipboard;
mod turns;

use anyhow::Result;
use ox_core::session::SessionError;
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
use self::session::{
    handle_archive_session_action, handle_clear_action, handle_fork_action,
    handle_fork_session_action, handle_rewind_action, handle_switch_session_action,
};
#[cfg(test)]
pub(super) use self::session::{handle_fork_session, handle_switch_session};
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
use crate::app::{App, AppAction, BUSY_COMMAND_NOTICE_KEY, with_session_store};
use crate::notices::NoticeSeverity;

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

fn guard_no_active_turn<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    action_label: &str,
) -> bool {
    let reason = if ctx.state.active_turn.stream.is_some() || ctx.app.is_busy() {
        "the agent is busy"
    } else if ctx.app.pending_submit().is_some() {
        "a prompt is queued"
    } else {
        return true;
    };
    ctx.app.push_notice(
        BUSY_COMMAND_NOTICE_KEY,
        NoticeSeverity::Warn,
        format!("Cannot {action_label} while {reason}."),
    );
    false
}

fn effective_persisted_prefix_len(app: &App, turn_persistence: TurnPersistence) -> Option<usize> {
    let base = turn_persistence.prefix_len();
    if !turn_persistence.has_unsaved_turn() {
        return Some(base);
    }
    let (Some(store), Some(session_id)) = (app.session_store(), app.session_id()) else {
        return Some(base);
    };
    with_session_store(store, |s| {
        Ok::<_, SessionError>(s.load_active_messages(session_id)?.len())
    })
    .ok()
    .map(|store_len| base.max(store_len))
}

fn retry_unsaved_turn_before_transition<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    notice_key: &'static str,
    action_gerund: &str,
) -> bool {
    let Some(compacted) = ctx.state.turn_persistence.unsaved_compacted() else {
        return true;
    };
    if ctx.app.messages().len() <= ctx.state.turn_persistence.prefix_len() {
        return true;
    }
    match ctx.host.persist_turn_messages(
        ctx.app.messages(),
        ctx.state.turn_persistence.prefix_len(),
        compacted,
    ) {
        Ok(()) => {
            ctx.state.turn_persistence.reset(ctx.app.messages().len());
            true
        }
        Err(err) => {
            ctx.app.push_notice(
                notice_key,
                NoticeSeverity::Error,
                format!("Failed to persist session before {action_gerund}: {err}"),
            );
            false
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
