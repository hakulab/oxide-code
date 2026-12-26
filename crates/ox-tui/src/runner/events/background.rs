use std::pin::Pin;

use ox_core::plugin::{PluginCommandOutputMode, PluginHint, PluginTaskEvent};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::agent::persist_completed_turn;
use super::terminal::maybe_spawn_diff_refresh;
use super::today_cost::{apply_today_cost_outcome, request_today_cost_refresh};
use super::{drain_unbounded_events, schedule_agent_redraw};
use crate::app::App;
use crate::runner::actions::{
    apply_clipboard_paste_outcome, apply_compact_outcome, apply_plugin_command_outcome,
    apply_plugin_load_outcome, apply_recap_outcome, apply_service_restart_outcome,
    apply_single_plugin_task_outcome, spawn_plugin_view_resize_refresh,
};
use crate::runner::{BackgroundEvent, LoopState, RunnerHost, ShellCommandOutcome, TurnPersistence};

pub(in crate::runner) fn handle_background_event<B: Backend, H: RunnerHost<B>>(
    event: BackgroundEvent,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) {
    match event {
        BackgroundEvent::PluginCommand(outcome) => {
            if !app.is_busy()
                && matches!(
                    &outcome.result,
                    Ok(out) if out.mode == PluginCommandOutputMode::Prompt
                )
            {
                state.active_idle_compact.cancel_and_clear();
            }
            let applied_view =
                apply_plugin_command_outcome(app, *outcome, &mut state.active_turn, host);
            if applied_view && state.plugin_view_resize_deadline.is_none() {
                flush_plugin_view_resize_debounce(app, state.terminal_size, &state.background_tx);
            }
        }
        BackgroundEvent::PluginLoad(outcome) => {
            state.active_plugin_load.clear();
            apply_plugin_load_outcome(app, outcome, &mut state.active_turn, host);
            request_today_cost_refresh(app, state);
        }
        BackgroundEvent::SinglePluginTask(outcome) => {
            apply_single_plugin_task_outcome(app, outcome, host);
            request_today_cost_refresh(app, state);
        }
        BackgroundEvent::ServiceRestart(outcome) => {
            apply_service_restart_outcome(app, outcome, host, &state.background_tx);
        }
        BackgroundEvent::ShellCommand(outcome) => {
            if outcome.session_generation != state.session_generation {
                return;
            }
            if outcome.inject {
                state.pending_injected_shells.push(outcome);
                _ = flush_pending_injected_shells(app, state, host);
            } else {
                app.record_shell_result(outcome.command, outcome.output, outcome.exit_code, false);
            }
            if app.is_diff_pane_open() {
                let action = app.request_diff_refresh(false);
                maybe_spawn_diff_refresh(app, &action, &state.background_tx);
            }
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
            apply_compact_outcome(app, *outcome, state, host);
        }
        BackgroundEvent::Recap(outcome) => {
            apply_recap_outcome(app, outcome, &mut state.active_recap);
        }
        BackgroundEvent::TodayCost(outcome) => {
            apply_today_cost_outcome(app, state, outcome);
        }
    }
}

pub(in crate::runner) fn flush_pending_injected_shells<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> bool {
    if state.pending_injected_shells.is_empty()
        || app.is_busy()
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
        apply_injected_shell_outcome(app, &mut state.turn_persistence, host, outcome);
        applied = true;
    }
    applied
}

fn apply_injected_shell_outcome<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    host: &mut H,
    outcome: ShellCommandOutcome,
) {
    app.record_shell_result(outcome.command, outcome.output, outcome.exit_code, true);
    if app.session_id().is_some() {
        persist_completed_turn(app, turn_persistence, host, false);
    } else if app.session_store().is_some() {
        turn_persistence.mark_unsaved(false);
    }
}

pub(in crate::runner) fn handle_plugin_hint_event(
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

pub(in crate::runner) fn flush_plugin_view_resize_debounce(
    app: &mut App,
    terminal_size: (u16, u16),
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    let Some((plugin, command, args, generation)) = app.begin_plugin_view_resize(terminal_size)
    else {
        return;
    };
    spawn_plugin_view_resize_refresh(app, tx, plugin, command, args, terminal_size, generation);
}
