use std::pin::Pin;

use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginLifecycleEvent, PluginTaskEvent};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::agent::persist_completed_turn;
use super::today_cost::{
    apply_today_cost_outcome, handle_plugin_lifecycle_today_cost, request_today_cost_refresh,
};
use super::{drain_unbounded_events, schedule_agent_redraw};
use crate::app::{App, format_injected_shell_body};
use crate::notices::NoticeSeverity;
use crate::runner::actions::{
    PluginCommandInvocation, apply_auth_login_outcome, apply_clipboard_paste_outcome,
    apply_compact_outcome, apply_plugin_command_outcome, apply_plugin_load_outcome,
    apply_recap_outcome, apply_service_restart_outcome, apply_single_plugin_task_outcome,
    spawn_diff_refresh, spawn_plugin_view_resize_refresh,
};
use crate::runner::{BackgroundEvent, LoopState, RunnerHost, ShellCommandOutcome, TurnPersistence};

pub(in crate::runner) const SHELL_INJECT_NOTICE_KEY: &str = "shell.inject";

pub(in crate::runner) fn format_shell_inject_error(err: &str) -> String {
    format!("Failed to inject shell output into daemon session: {err}")
}

pub(in crate::runner) async fn handle_background_event<B: Backend, H: RunnerHost<B>>(
    event: BackgroundEvent,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) {
    match event {
        BackgroundEvent::PluginCommand(outcome) => {
            let applied_view = apply_plugin_command_outcome(
                app,
                *outcome,
                &mut state.active_turn,
                &mut state.active_idle_compact,
                host,
                &state.background_tx,
            )
            .await;
            if applied_view && state.plugin_view_resize_deadline.is_none() {
                flush_plugin_view_resize_debounce(
                    app,
                    host,
                    state.terminal_size,
                    &state.background_tx,
                );
            }
        }
        BackgroundEvent::PluginLoad(outcome) => {
            state.active_plugin_load.clear();
            apply_plugin_load_outcome(app, outcome, &mut state.active_turn, host).await;
            request_today_cost_refresh(app, state);
        }
        BackgroundEvent::SinglePluginTask(outcome) => {
            apply_single_plugin_task_outcome(app, outcome, host);
            request_today_cost_refresh(app, state);
        }
        BackgroundEvent::ServiceRestart(outcome) => {
            apply_service_restart_outcome(app, outcome, host, &state.background_tx);
        }
        BackgroundEvent::AuthLogin(outcome) => {
            apply_auth_login_outcome(app, outcome, &mut state.active_auth_login);
        }
        BackgroundEvent::ShellCommand(outcome) => {
            if outcome.session_generation != state.session_generation {
                return;
            }
            if outcome.inject {
                state.pending_injected_shells.push(outcome);
                _ = flush_pending_injected_shells(app, state, host).await;
            } else {
                app.record_shell_result(outcome.command, outcome.output, outcome.exit_code, false);
            }
            spawn_diff_refresh_if_open(app, false, &state.background_tx);
        }
        BackgroundEvent::ClipboardPaste(outcome) => {
            apply_clipboard_paste_outcome(app, outcome);
        }
        BackgroundEvent::TaskCancelNotice(notice) => {
            app.report_task_cancel_error(notice);
        }
        BackgroundEvent::DiffRefresh(outcome) => {
            app.apply_diff_refresh_result(outcome.generation, outcome.manual, outcome.result);
        }
        BackgroundEvent::Doctor(outcome) => {
            app.apply_doctor_result(outcome.generation, outcome.result);
        }
        BackgroundEvent::Compact(outcome) => {
            apply_compact_outcome(app, *outcome, state, host).await;
        }
        BackgroundEvent::Recap(outcome) => {
            apply_recap_outcome(app, outcome, &mut state.active_recap);
        }
        BackgroundEvent::TodayCost(outcome) => {
            apply_today_cost_outcome(app, state, outcome);
        }
        BackgroundEvent::PromptSuggest {
            target,
            draft_seq,
            suggestion,
        } => {
            _ = app.apply_plugin_ghost_suggestion(&target, draft_seq, suggestion.as_deref());
        }
        BackgroundEvent::DaemonSessionsLoaded(sessions) => {
            app.merge_daemon_sessions(sessions);
        }
    }
}

pub(in crate::runner) async fn flush_pending_injected_shells<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> bool {
    if state.pending_injected_shells.is_empty()
        || app.root_is_busy()
        || state.active_turn.stream.is_some()
        || state.active_manual_compact.is_active()
    {
        return false;
    }
    let current_gen = state.session_generation;
    let pending = std::mem::take(&mut state.pending_injected_shells);
    let mut applied = false;
    for outcome in pending {
        if outcome.session_generation != current_gen {
            continue;
        }
        if !applied {
            state.active_idle_compact.cancel_and_clear();
        }
        apply_injected_shell_outcome(app, &mut state.turn_persistence, host, outcome).await;
        applied = true;
    }
    applied
}

async fn apply_injected_shell_outcome<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    host: &mut H,
    outcome: ShellCommandOutcome,
) {
    let body = format_injected_shell_body(&outcome.command, &outcome.output, outcome.exit_code);
    match host.inject_daemon_context(body.clone()) {
        Some(Ok(())) => {
            app.record_shell_result_with_body(
                outcome.command,
                outcome.output,
                outcome.exit_code,
                Some(body),
            );
        }
        Some(Err(err)) => {
            app.push_notice(
                SHELL_INJECT_NOTICE_KEY,
                NoticeSeverity::Error,
                format_shell_inject_error(&err),
            );
            app.record_shell_result_with_body(
                outcome.command,
                outcome.output,
                outcome.exit_code,
                None,
            );
        }
        None => {
            app.record_shell_result_with_body(
                outcome.command,
                outcome.output,
                outcome.exit_code,
                Some(body),
            );
            if app.root_session_id().is_some() {
                persist_completed_turn(app, turn_persistence, host, false).await;
            } else if app.session_store().is_some() {
                turn_persistence.mark_unsaved(false);
            }
        }
    }
}

pub(in crate::runner) fn handle_plugin_task_select(
    maybe_task: Option<PluginTaskEvent>,
    app: &mut App,
    state: &mut LoopState,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    if let Some(immediate) = drain_unbounded_events(
        maybe_task,
        &mut state.plugin_task_event_rx,
        is_immediate_plugin_task_event,
        |event| app.apply_plugin_task_event(event),
    ) {
        schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer);
    }
}

const fn is_immediate_plugin_task_event(event: &PluginTaskEvent) -> bool {
    matches!(
        event,
        PluginTaskEvent::Started { .. } | PluginTaskEvent::Finished { .. }
    )
}

pub(in crate::runner) fn flush_plugin_view_resize_debounce<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    host: &mut H,
    terminal_size: (u16, u16),
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    let Some((plugin, command, args, generation)) = app.begin_plugin_view_resize(terminal_size)
    else {
        return;
    };
    spawn_plugin_view_resize_refresh(
        app,
        host,
        tx,
        PluginCommandInvocation {
            plugin,
            command,
            args,
            viewport: terminal_size,
            resize_generation: Some(generation),
            recursion_depth: 0,
        },
    );
}

pub(in crate::runner) fn spawn_diff_refresh_if_open(
    app: &mut App,
    manual: bool,
    background_tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    if app.is_diff_pane_open() {
        let (scope, generation) = app.begin_diff_refresh();
        spawn_diff_refresh(app, scope, generation, manual, background_tx);
    }
}

pub(in crate::runner) fn handle_plugin_lifecycle_select<B, H>(
    maybe_lifecycle: Option<PluginLifecycleEvent>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let Some(event) = maybe_lifecycle else {
        state.plugin_lifecycle_rx = None;
        return;
    };
    let is_restarted = matches!(event, PluginLifecycleEvent::Restarted { .. });
    let is_unavailable = matches!(event, PluginLifecycleEvent::Unavailable { .. });
    handle_plugin_lifecycle_event(event, app, host);
    handle_plugin_lifecycle_today_cost(is_restarted, is_unavailable, app, state);
    state.redraw.needs_redraw = true;
}

pub(in crate::runner) fn handle_plugin_lifecycle_event<B, H>(
    event: PluginLifecycleEvent,
    app: &mut App,
    host: &mut H,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let sync_classifier = matches!(
        event,
        PluginLifecycleEvent::Unavailable { .. } | PluginLifecycleEvent::Restarted { .. }
    );
    app.apply_plugin_lifecycle_event(event);
    if sync_classifier {
        let has_classifier = host.has_permission_classifier();
        app.set_permission_classifier(has_classifier);
        if !has_classifier && app.session_mode() == SessionMode::Auto {
            host.set_session_mode(SessionMode::Manual);
            app.set_session_mode_silent(SessionMode::Manual);
        }
    }
}
