//! Out-of-band daemon host event dispatch for [`super::super::run_loop`].

use std::pin::Pin;

use anyhow::Result;
use futures_util::{FutureExt as _, StreamExt as _};
use ox_core::agent::AgentEvent;
use ratatui::Terminal;

use super::agent::handle_agent_select;
use crate::app::{App, MODEL_SWITCH_NOTICE_KEY};
use crate::notices::NoticeSeverity;
use crate::runner::actions::upsert_model_notice;
use crate::runner::daemon_host::{
    ConcurrencyUpdate, DaemonConfigUpdate, DaemonHostEvent, EffortUpdate,
};
use crate::runner::host::RunnerHost;
use crate::runner::{LoopControl, LoopState, SyncOutputBackend};

const DAEMON_NOTICE_KEY: &str = "daemon.notice";
const DAEMON_DISCONNECT_NOTICE_KEY: &str = "daemon.disconnected";

pub(in crate::runner) async fn handle_daemon_select<B, H>(
    maybe_event: Option<DaemonHostEvent>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
    mut redraw_timer: Pin<&mut tokio::time::Sleep>,
) -> Result<LoopControl>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let Some(event) = maybe_event else {
        state.daemon_event_rx = None;
        return Ok(LoopControl::Continue);
    };
    if matches!(event, DaemonHostEvent::TurnComplete)
        && (state.active_turn.stream.is_some() || state.active_manual_compact.is_active())
    {
        return Ok(LoopControl::Continue);
    }
    if matches!(event, DaemonHostEvent::SteeringQueueUpdated { .. }) {
        while let Some(maybe_agent) = state
            .active_turn
            .stream
            .as_mut()
            .and_then(|stream| stream.next().now_or_never())
        {
            handle_agent_select(
                maybe_agent,
                terminal,
                app,
                state,
                host,
                redraw_timer.as_mut(),
            )
            .await?;
        }
    }
    let control = apply_daemon_host_event(event, app);
    state.redraw.needs_redraw = true;
    Ok(control)
}

pub(in crate::runner) fn apply_daemon_host_event(
    event: DaemonHostEvent,
    app: &mut App,
) -> LoopControl {
    match event {
        DaemonHostEvent::SnapshotReset => {
            app.reset_transcript_for_snapshot();
            app.clear_plugin_notices();
            app.clear_daemon_commands();
        }

        DaemonHostEvent::ReplayComplete { is_busy } => {
            if !is_busy {
                app.clear_busy_status();
            }
        }

        DaemonHostEvent::UserMessageChunk {
            block,
            display,
            append,
        } => {
            app.append_replayed_user_chunk(block, display, append);
        }

        DaemonHostEvent::SteeringQueueUpdated { pending } => {
            app.set_daemon_pending_steering(pending);
        }

        DaemonHostEvent::SteeringRecalled { message } => {
            app.load_recalled_steering(message);
        }

        DaemonHostEvent::OutOfBandAgentEvent { event } => {
            if !matches!(event, AgentEvent::Done { .. }) {
                app.apply_agent_event(event);
            }
        }

        DaemonHostEvent::TurnComplete => {
            app.finish_out_of_band_daemon_turn();
        }

        DaemonHostEvent::UsageUpdate {
            used_tokens,
            context_window,
            cost_micros,
        } => apply_daemon_usage_update(app, used_tokens, context_window, cost_micros),

        DaemonHostEvent::Notice {
            key,
            level,
            message,
            started_at_ms,
        } => {
            apply_daemon_notice(
                app,
                key.as_deref(),
                &level,
                message.as_deref(),
                started_at_ms,
            );
        }

        DaemonHostEvent::ModeUpdated { mode } => {
            app.set_session_mode_silent(mode);
        }

        DaemonHostEvent::ConfigOptionsUpdated(update) => {
            apply_daemon_config_update(app, update);
        }

        DaemonHostEvent::ModelSwitchResult(result) => {
            apply_daemon_model_switch_result(app, result);
        }

        DaemonHostEvent::TeamEvent(team_event) => {
            app.apply_team_event(team_event);
        }

        DaemonHostEvent::SessionRewound {
            turn_index,
            files_only,
        } => {
            if !files_only {
                _ = app.apply_root_rewind(turn_index, false);
            }
        }

        DaemonHostEvent::AvailableCommands(commands) => {
            app.set_daemon_commands(commands);
        }

        DaemonHostEvent::ContextMetadata(meta) => {
            app.set_context_metadata(meta);
        }

        DaemonHostEvent::PermissionRequest(request) => {
            app.enqueue_permission_request(request);
        }

        DaemonHostEvent::CancelPermissionRequest { request_id } => {
            _ = app.dismiss_permission_by_request_id(&request_id);
        }

        DaemonHostEvent::SessionBound { session_id } => {
            app.set_session_id(session_id);
        }

        DaemonHostEvent::SideSessionBound { session_id } => {
            app.set_side_chat_session_id(session_id);
        }

        DaemonHostEvent::Disconnected(reason) => {
            app.push_notice(
                DAEMON_DISCONNECT_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Disconnected from ox daemon: {reason}"),
            );
            return LoopControl::Break;
        }
    }
    LoopControl::Continue
}

fn apply_daemon_usage_update(
    app: &mut App,
    used_tokens: u64,
    context_window: Option<u64>,
    cost_micros: Option<i64>,
) {
    if let Some(window) = context_window {
        app.set_context_window(Some(window));
    }
    app.set_daemon_usage(used_tokens, cost_micros);
}

fn apply_daemon_notice(
    app: &mut App,
    key: Option<&str>,
    level: &str,
    message: Option<&str>,
    started_at_ms: Option<i64>,
) {
    let severity = match level {
        "error" => NoticeSeverity::Error,
        "warning" | "warn" => NoticeSeverity::Warn,
        "accent" => NoticeSeverity::Accent,
        _ => NoticeSeverity::Info,
    };
    if key.is_some() || started_at_ms.is_some() {
        app.apply_keyed_notice(
            key.unwrap_or(DAEMON_NOTICE_KEY),
            severity,
            message,
            started_at_ms,
        );
    } else if let Some(msg) = message.map(str::trim).filter(|msg| !msg.is_empty()) {
        app.push_notice(DAEMON_NOTICE_KEY, severity, msg.to_owned());
    } else {
        app.remove_notice(DAEMON_NOTICE_KEY);
    }
}

pub(in crate::runner) fn apply_daemon_config_update(app: &mut App, update: DaemonConfigUpdate) {
    if !update.model_options.is_empty() {
        app.set_daemon_model_options(update.model_options);
    }
    let model_changed = update
        .model
        .as_deref()
        .is_some_and(|next| next != app.root_model());
    if let Some(model) = update.model {
        app.set_daemon_model(model, update.model_display_name);
    }
    if let Some(window) = update.context_window {
        app.set_context_window(Some(window));
    } else if model_changed {
        app.set_context_window(None);
    }
    match update.effort {
        EffortUpdate::Unchanged => {}
        EffortUpdate::Clear => app.set_reasoning_effort(None),
        EffortUpdate::Set(effort) => app.set_reasoning_effort(Some(effort)),
    }
    match update.max_parallel_tool_calls {
        ConcurrencyUpdate::Unchanged => {}
        ConcurrencyUpdate::Unlimited => app.set_max_parallel_tool_calls(None),
        ConcurrencyUpdate::Limit(limit) => app.set_max_parallel_tool_calls(Some(limit)),
    }
    if let Some(has_classifier) = update.has_permission_classifier {
        app.set_permission_classifier(has_classifier);
    }
    if let Some(mode) = update.mode {
        app.set_session_mode_silent(mode);
    }
}

fn apply_daemon_model_switch_result(app: &mut App, result: Result<String, String>) {
    match result {
        Ok(model) => {
            let display = app.resolve_model_display_name(&model);
            upsert_model_notice(
                app,
                MODEL_SWITCH_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("Model: {display}"),
            );
        }
        Err(err) => upsert_model_notice(
            app,
            MODEL_SWITCH_NOTICE_KEY,
            NoticeSeverity::Error,
            format!("Failed to switch model: {err}"),
        ),
    }
}
