//! Out-of-band daemon host event dispatch for [`super::super::run_loop`].

use ox_core::agent::AgentEvent;
use ox_core::message::Message;
use ratatui::backend::Backend;

use crate::app::App;
use crate::notices::{Notice, NoticeAction, NoticeSeverity, epoch_ms_to_instant};
use crate::runner::daemon_host::DaemonHostEvent;
use crate::runner::{LoopControl, LoopState, RunnerHost};

const DAEMON_NOTICE_KEY: &str = "daemon.notice";
const DAEMON_DISCONNECT_NOTICE_KEY: &str = "daemon.disconnected";

pub(in crate::runner) fn handle_daemon_select<B: Backend, H: RunnerHost<B>>(
    maybe_event: Option<DaemonHostEvent>,
    app: &mut App,
    state: &mut LoopState,
    _host: &mut H,
) -> LoopControl {
    let Some(event) = maybe_event else {
        state.daemon_event_rx = None;
        return LoopControl::Continue;
    };
    let control = apply_daemon_host_event(event, app);
    state.redraw.needs_redraw = true;
    control
}

pub(in crate::runner) fn apply_daemon_host_event(
    event: DaemonHostEvent,
    app: &mut App,
) -> LoopControl {
    match event {
        DaemonHostEvent::SnapshotReset => {
            app.reset_transcript_for_snapshot();
        }

        DaemonHostEvent::ReplayComplete { is_busy } => {
            if !is_busy {
                app.clear_busy_status();
            }
        }

        DaemonHostEvent::UserMessageChunk { text } => {
            app.append_replayed_user_message(Message::user(text));
        }

        DaemonHostEvent::OutOfBandAgentEvent { event } => {
            if !matches!(event, AgentEvent::Done { .. }) {
                app.apply_agent_event(event);
            }
        }

        DaemonHostEvent::UsageUpdate {
            used_tokens,
            context_window,
            cost_micros,
        } => {
            if let Some(window) = context_window {
                app.set_context_window(Some(window));
            }
            app.set_daemon_usage(used_tokens, cost_micros);
        }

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

        DaemonHostEvent::ConfigOptionsUpdated {
            model,
            effort,
            mode,
        } => {
            if let Some(model) = model {
                app.set_daemon_model(model);
            }
            if let Some(effort) = effort {
                app.set_reasoning_effort(Some(effort));
            }
            if let Some(mode) = mode {
                app.set_session_mode_silent(mode);
            }
        }

        DaemonHostEvent::TeamEvent(team_event) => {
            app.apply_team_event(team_event);
        }

        DaemonHostEvent::SessionRewound {
            turn_index,
            files_only,
        } => {
            if !files_only {
                _ = app.apply_rewind(turn_index, false);
            }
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

fn apply_daemon_notice(
    app: &mut App,
    key: Option<&str>,
    level: &str,
    message: Option<&str>,
    started_at_ms: Option<i64>,
) {
    let notice_key = key.unwrap_or(DAEMON_NOTICE_KEY);
    let Some(message) = message.map(str::trim).filter(|msg| !msg.is_empty()) else {
        app.remove_notice(notice_key);
        return;
    };
    let severity = match level {
        "error" => NoticeSeverity::Error,
        "warning" | "warn" => NoticeSeverity::Warn,
        "accent" => NoticeSeverity::Accent,
        _ => NoticeSeverity::Info,
    };
    let started_at = started_at_ms
        .map(|ms| epoch_ms_to_instant(ms, app.wall_clock_now_ms(), app.task_clock_now()));
    if key.is_some() || started_at.is_some() {
        app.upsert_notice(
            Notice::new(notice_key, severity, message.to_owned())
                .with_started_at(started_at)
                .with_action(NoticeAction::Dismiss),
        );
    } else {
        app.push_notice(DAEMON_NOTICE_KEY, severity, message.to_owned());
    }
}
