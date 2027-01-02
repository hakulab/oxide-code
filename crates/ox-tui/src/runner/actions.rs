//! [`AppAction`] execution and background task helpers for the TUI runner.

mod compact;
mod model;
mod plugins;
mod profile;
mod session;
mod shell_clipboard;
mod turns;

use std::time::Duration;

use anyhow::Result;
use ox_core::config::format_max_parallel_tool_calls;
use ox_core::message::Message;
use ox_core::session::with_session_store;
use ratatui::backend::Backend;

#[cfg(test)]
pub(super) use self::compact::apply_compact_result;
pub(super) use self::compact::{
    apply_compact_outcome, apply_recap_outcome, cancel_active_recap, spawn_idle_compact,
    spawn_recap,
};
use self::compact::{handle_compact_action, handle_recap_action};
use self::model::{handle_set_reasoning_effort, handle_switch_model};
pub(super) use self::model::{set_agent_reasoning_effort, switch_agent_model, upsert_model_notice};
pub(super) use self::plugins::{
    PluginCommandInvocation, apply_auth_login_outcome, apply_plugin_command_outcome,
    apply_plugin_load_outcome, apply_service_restart_outcome, apply_single_plugin_task_outcome,
    handle_auth_login, handle_cancel_auth_login, parse_plugin_view, spawn_plugin_load,
    spawn_plugin_view_resize_refresh,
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
use self::profile::handle_switch_profile;
pub(super) use self::profile::switch_agent_profile;
pub(super) use self::session::{ensure_agent_session, rewind_agent_session, switch_agent_session};
#[cfg(test)]
pub(super) use self::session::{
    format_file_restore_summary, handle_fork_session, handle_switch_session,
};
use self::session::{
    handle_archive_session_action, handle_clear_action, handle_execute_rewind_action,
    handle_fork_action, handle_fork_session_action, handle_rewind_action,
    handle_switch_session_action,
};
#[cfg(test)]
pub(super) use self::shell_clipboard::{
    MAX_SHELL_OUTPUT_BYTES, copy_and_report_to, format_shell_output, run_local_shell_command,
    run_local_shell_command_with_cancel, spawn_clipboard_paste_with,
};
pub(super) use self::shell_clipboard::{
    apply_clipboard_paste_outcome, copy_to_system_clipboard, spawn_diff_refresh,
    write_file_and_report,
};
use self::shell_clipboard::{
    handle_copy_action, handle_run_doctor, handle_run_shell_action, spawn_clipboard_paste,
};
use self::turns::{
    handle_cancel_task, handle_list_peers, handle_open_side_chat, handle_side_list,
    handle_steer_action, handle_submit_action, start_btw_question, start_side_chat_turn,
};
pub(super) use self::turns::{
    handle_send_subagent_message, persist_agent_turn_messages, start_mailbox_turn,
};
use super::{
    EditorOutcome, LoopContext, LoopControl, RunnerHost, flush_pending_injected_shells,
    prune_injected_peer_mail, reconcile_persisted_history_after_incomplete_turn,
};
use crate::app::{
    AppAction, BackgroundTaskRecord, CONCURRENCY_SWITCH_NOTICE_KEY, TaskId, TaskKind,
};
use crate::notices::{Notice, NoticeSeverity};

pub(super) const MOUSE_CAPTURE_NOTICE_KEY: &str = "tui.mouse_capture";
const QUIT_TASK_CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

#[expect(
    clippy::too_many_lines,
    reason = "central AppAction dispatch table routing each variant to its handler"
)]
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
        AppAction::Submit {
            content,
            context_tags,
            display_content,
        } => handle_submit_action(ctx, content, context_tags, display_content).await,
        AppAction::Steer { message, mode } => handle_steer_action(ctx, message, mode),
        AppAction::RecallPendingSteering => ctx.host.recall_daemon_steering(),
        AppAction::PromotePendingSteering => ctx.host.promote_daemon_steering(),
        AppAction::AskSideQuestion(question) => {
            start_btw_question(ctx.app, &question, &mut ctx.state.active_btw, ctx.host);
        }
        AppAction::CancelSideQuestion => ctx.state.active_btw.cancel_and_clear(),
        AppAction::Rewind {
            turn_index,
            prefill,
        } => handle_rewind_action(ctx, turn_index, prefill).await,
        AppAction::ExecuteRewind {
            turn_index,
            prefill,
            mode,
            conflict_policy,
        } => handle_execute_rewind_action(ctx, turn_index, prefill, mode, conflict_policy).await,
        AppAction::OpenEditor => handle_open_editor(ctx)?,
        AppAction::Clear => handle_clear_action(ctx).await,
        AppAction::ClearScreen => ctx.terminal.clear()?,
        AppAction::Fork {
            turn_index,
            prefill,
        } => handle_fork_action(ctx, turn_index, prefill).await,
        AppAction::OpenSideChat { topic, session_id } => {
            handle_open_side_chat(ctx, topic.as_deref(), session_id.as_deref()).await;
        }
        AppAction::SubmitSideChat { prompt } => {
            start_side_chat_turn(ctx.app, prompt, &mut ctx.state.active_side, ctx.host).await;
        }
        AppAction::CancelSideChat => ctx.state.active_side.cancel_and_clear(),
        AppAction::CloseSideChat { session_id } => {
            ctx.state.active_side.cancel_and_clear();
            ctx.host.close_side_session(session_id.as_deref());
        }
        AppAction::RefreshDiff {
            scope,
            generation,
            manual,
        } => spawn_diff_refresh(ctx.app, scope, generation, manual, &ctx.state.background_tx),
        AppAction::CancelTask(task_id) => {
            handle_cancel_task(ctx.app, task_id, &ctx.state.background_tx);
        }
        AppAction::SendSubagentMessage { to, body } => {
            ctx.host.send_subagent_message(ctx.app, &to, &body);
        }
        AppAction::ListSideChats => handle_side_list(ctx.app).await,
        AppAction::ListPeers => handle_list_peers(ctx.app).await,
        AppAction::ArchiveSession => handle_archive_session_action(ctx).await,
        AppAction::SwitchSession(id) => handle_switch_session_action(ctx, &id).await,
        AppAction::ForkSession {
            session_id,
            at,
            title,
        } => handle_fork_session_action(ctx, &session_id, at, title.as_deref()).await,
        AppAction::Compact(focus) => handle_compact_action(ctx, focus),
        AppAction::RequestRecap { manual } => handle_recap_action(ctx, manual),
        AppAction::RunShell { command, inject } => handle_run_shell_action(ctx, command, inject),
        AppAction::CopyToClipboard(text) => handle_copy_action(ctx, &text, None),
        AppAction::CopyCodeBlock { block, text } => handle_copy_action(ctx, &text, Some(block)),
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
        AppAction::AuthLogin {
            provider,
            device,
            no_browser,
        } => handle_auth_login(ctx, provider.as_deref(), device, no_browser),
        AppAction::CancelAuthLogin => handle_cancel_auth_login(ctx),
        AppAction::SwitchModel(target) => handle_switch_model(ctx, &target),
        AppAction::SwitchProfile(target) => handle_switch_profile(ctx, target.as_deref()).await,
        AppAction::SetReasoningEffort(requested) => handle_set_reasoning_effort(ctx, requested),
        AppAction::SetMaxParallelToolCalls(limit) => handle_set_max_parallel_tool_calls(ctx, limit),
        AppAction::SetSessionMode(mode) => handle_set_session_mode(ctx, mode),
        AppAction::SetMouseCapture(enabled) => handle_set_mouse_capture(ctx, enabled),
        AppAction::DetachRunningTask => handle_detach_running_task(ctx),
        AppAction::DetachSession => return Ok(handle_detach_session(ctx)),
        AppAction::FetchDaemonSessions => handle_fetch_daemon_sessions(ctx),
        AppAction::InterruptTurn => handle_interrupt_turn(ctx).await,
        AppAction::Suspend => handle_suspend_action(ctx)?,
        AppAction::Quit => return Ok(Box::pin(handle_quit_action(ctx)).await),
    }

    Ok(LoopControl::Continue)
}

fn handle_open_editor<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) -> Result<()> {
    match ctx.host.open_editor(ctx.terminal, ctx.app.input())? {
        EditorOutcome::Updated(edited) => ctx.app.set_input(edited),
        EditorOutcome::Failed(err) => {
            ctx.app.push_system_message(format!("editor failed: {err}"));
        }
    }
    Ok(())
}

fn handle_set_max_parallel_tool_calls<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    limit: Option<usize>,
) {
    ctx.host.set_max_parallel_tool_calls(limit);
    ctx.app.set_max_parallel_tool_calls(limit);
    let formatted = format_max_parallel_tool_calls(ctx.app.max_parallel_tool_calls());
    ctx.app.notify_session_only_switch(
        CONCURRENCY_SWITCH_NOTICE_KEY,
        NoticeSeverity::Info,
        format!("Parallel tool concurrency: {formatted}"),
        None,
        None,
    );
}

fn handle_set_session_mode<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    mode: ox_core::permissions::SessionMode,
) {
    ctx.host.set_session_mode(mode);
    ctx.host.sync_context_metadata(ctx.app);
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
                "Mouse capture: off, native text selection enabled (session only)"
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

    ctx.app
        .notify_active_surface(Notice::new(MOUSE_CAPTURE_NOTICE_KEY, severity, msg).queued());
}

fn handle_detach_running_task<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    if !ctx.host.detach_daemon_task()
        && let Some(detach) = &ctx.state.active_turn.detach
    {
        _ = detach.request_detach();
    }
}

fn handle_detach_session<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) -> LoopControl {
    if ctx.host.detach_from_daemon() {
        ctx.detach_all_active();
        ctx.app.set_active_detach(None);
        return LoopControl::Break;
    }
    ctx.app.push_system_message(
        "Cannot detach in standalone mode (run without --no-daemon / OX_NO_DAEMON, or start with --daemon).",
    );
    LoopControl::Continue
}

fn handle_fetch_daemon_sessions<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    let cwd = ctx.app.cwd().map(std::path::PathBuf::from);
    ctx.host
        .fetch_daemon_sessions(cwd, &ctx.state.background_tx);
}

async fn handle_interrupt_turn<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    prune_injected_peer_mail(ctx.app, &mut ctx.state.active_turn);
    let had_local_cancel = ctx.state.active_turn.cancel.is_some();
    ctx.state.active_turn.cancel_and_clear();
    if !had_local_cancel {
        ctx.host.cancel_active_turn();
    }
    ctx.app.set_active_detach(None);
    ctx.state.active_manual_compact.cancel_and_clear();
    ctx.app.clear_restarting_plugins();
    reconcile_persisted_history_after_incomplete_turn(ctx.app, &mut ctx.state.turn_persistence)
        .await;
    _ = flush_pending_injected_shells(ctx.app, ctx.state, ctx.host).await;
    ctx.host.sync_context_metadata(ctx.app);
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

async fn handle_quit_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) -> LoopControl {
    if ctx.host.is_daemon_mode() {
        let side_session_id = ctx.app.close_side_chat();
        ctx.detach_all_active();
        ctx.app.set_active_detach(None);
        if side_session_id.is_some() {
            ctx.host.close_side_session(side_session_id.as_deref());
        }
        _ = ctx.host.quit_daemon_session();
        return LoopControl::Break;
    }

    let running_summaries = collect_running_task_summaries(ctx.app.background_tasks());
    let active_plugin_tasks: Vec<(String, String)> = ctx
        .app
        .background_tasks()
        .iter()
        .filter(|task| task.is_active())
        .filter_map(|task| match &task.id {
            TaskId::Plugin {
                plugin_name,
                task_id,
            } => Some((plugin_name.clone(), task_id.clone())),
            TaskId::Subagent(_) => None,
        })
        .collect();

    ctx.cancel_all_active();
    ctx.app.set_active_detach(None);

    let team = ctx.app.team().cloned();
    let plugin_cancels: Vec<_> = if active_plugin_tasks.is_empty() {
        Vec::new()
    } else {
        let plugins = ctx.app.plugins().to_vec();
        active_plugin_tasks
            .into_iter()
            .filter_map(|(plugin_name, task_id)| {
                let client = plugins
                    .iter()
                    .find(|client| client.manifest().name == plugin_name)?
                    .clone();
                Some(async move {
                    _ = client.cancel_task(&task_id).await;
                })
            })
            .collect()
    };

    if team.is_some() || !plugin_cancels.is_empty() {
        let team_fut = async move {
            if let Some(team) = team {
                _ = team.shutdown_all().await;
            }
        };
        let plugins_fut = futures_util::future::join_all(plugin_cancels);
        _ = tokio::time::timeout(
            QUIT_TASK_CANCEL_TIMEOUT,
            futures_util::future::join(team_fut, plugins_fut),
        )
        .await;
    }

    if !running_summaries.is_empty()
        && let (Some(store), Some(session_id)) = (
            ctx.app.session_store().cloned(),
            ctx.app.session_id().map(str::to_owned),
        )
    {
        let record = format_parent_cancellation_record(&running_summaries);
        let id = session_id.clone();
        if let Err(err) = with_session_store(&store, move |guard| {
            guard.append_message(&id, &Message::user(record))
        })
        .await
        {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to append background task cancellation record to parent session"
            );
        }
    }

    LoopControl::Break
}

pub(super) fn collect_running_task_summaries(records: &[BackgroundTaskRecord]) -> Vec<String> {
    records
        .iter()
        .filter(|task| task.is_active())
        .map(format_running_task_summary)
        .collect()
}

fn format_running_task_summary(task: &BackgroundTaskRecord) -> String {
    match (&task.id, &task.kind) {
        (
            TaskId::Subagent(name),
            TaskKind::Subagent {
                profile,
                session_id,
                ..
            },
        ) => {
            let mut meta = Vec::new();
            if let Some(profile) = profile.as_deref().filter(|p| !p.is_empty()) {
                meta.push(format!("profile: {profile}"));
            }
            if let Some(session_id) = session_id.as_deref().filter(|id| !id.is_empty()) {
                meta.push(format!("session: {session_id}"));
            }
            let summary = task.live_summary().filter(|s| !s.is_empty()).or_else(|| {
                let trimmed = task.description.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });
            let meta_str = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(", "))
            };
            match summary {
                Some(summary) => format!("- Subagent `{name}`{meta_str}: {summary}"),
                None => format!("- Subagent `{name}`{meta_str}"),
            }
        }
        (
            TaskId::Plugin { task_id, .. },
            TaskKind::PluginTask {
                kind, output_path, ..
            },
        ) => {
            let kind_label = if kind.is_empty() {
                "task"
            } else {
                kind.as_str()
            };
            let summary = if task.name.trim().is_empty() {
                task.description.trim()
            } else {
                task.name.trim()
            };
            let log_suffix = output_path
                .as_ref()
                .map(|path| format!(" (output: {})", path.display()))
                .unwrap_or_default();
            if summary.is_empty() {
                format!("- {kind_label} task `{task_id}`{log_suffix}")
            } else {
                format!("- {kind_label} task `{task_id}`: {summary}{log_suffix}")
            }
        }
        _ => format!("- Task `{}`", task.name),
    }
}

pub(super) fn format_parent_cancellation_record(summaries: &[String]) -> String {
    let items = summaries.join("\n");
    format!(
        "Session exited while the following background tasks were running (cancelled on exit):\n{items}"
    )
}
