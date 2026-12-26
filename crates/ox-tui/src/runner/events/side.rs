use std::pin::Pin;

use futures_util::{FutureExt as _, StreamExt as _};
use ox_core::agent::AgentEvent;
use ratatui::backend::Backend;

use super::today_cost::request_today_cost_refresh;
use super::{MAX_DRAIN_AGENT_EVENTS, schedule_agent_redraw};
use crate::app::{App, SideChatState};
use crate::runner::{ActiveBtw, ActiveSideTurn, LoopState, RunnerHost};

pub(in crate::runner) fn drain_btw_events(
    first: Option<AgentEvent>,
    app: &mut App,
    active_btw: &mut ActiveBtw,
) -> bool {
    let mut immediate = handle_btw_event(first, app, active_btw);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(stream) = active_btw.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if handle_btw_event(next, app, active_btw) {
            immediate = true;
        }
    }
    immediate
}

fn handle_btw_event(
    maybe_event: Option<AgentEvent>,
    app: &mut App,
    active_btw: &mut ActiveBtw,
) -> bool {
    if !app.has_side_question_overlay() {
        active_btw.cancel_and_clear();
        return false;
    }
    match maybe_event {
        None | Some(AgentEvent::Done { .. }) => {
            active_btw.stream = None;
            active_btw.cancel = None;
            app.finish_side_question(None);
            true
        }

        Some(AgentEvent::TextDelta(text)) => {
            app.append_side_question_delta(&text);
            false
        }

        Some(AgentEvent::PromptRejected { reason }) => {
            active_btw.stream = None;
            active_btw.cancel = None;
            app.finish_side_question(Some(&format!("Blocked by hook: {reason}")));
            true
        }

        Some(AgentEvent::Error(err)) => {
            active_btw.stream = None;
            active_btw.cancel = None;
            app.finish_side_question(Some(&err));
            true
        }

        Some(_) => false,
    }
}

pub(in crate::runner) fn handle_side_select<B, H>(
    maybe_side: Option<AgentEvent>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let (immediate, refresh_today_cost) =
        drain_side_events(maybe_side, app, &mut state.active_side, host);
    if refresh_today_cost {
        request_today_cost_refresh(app, state);
    }
    schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer);
}

/// Returns `(immediate_redraw, refresh_today_cost)`.
fn drain_side_events<B: Backend, H: RunnerHost<B>>(
    first: Option<AgentEvent>,
    app: &mut App,
    active_side: &mut ActiveSideTurn,
    host: &mut H,
) -> (bool, bool) {
    let mut refresh_today_cost =
        matches!(first, Some(AgentEvent::Done { .. } | AgentEvent::Error(_)));
    let mut immediate = handle_side_event(first, app, active_side, host);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(stream) = active_side.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if matches!(next, Some(AgentEvent::Done { .. } | AgentEvent::Error(_))) {
            refresh_today_cost = true;
        }
        if handle_side_event(next, app, active_side, host) {
            immediate = true;
        }
    }
    (immediate, refresh_today_cost)
}

fn handle_side_event<B: Backend, H: RunnerHost<B>>(
    maybe_event: Option<AgentEvent>,
    app: &mut App,
    active_side: &mut ActiveSideTurn,
    host: &mut H,
) -> bool {
    if app.side_chat().is_none() {
        active_side.cancel_and_clear();
        return false;
    }
    let Some(event) = maybe_event else {
        active_side.clear();
        if app.side_chat().is_some_and(SideChatState::is_streaming) {
            app.apply_side_chat_event(AgentEvent::Error(
                "side chat stream ended unexpectedly".into(),
            ));
        }
        return true;
    };

    if matches!(event, AgentEvent::Compacted { .. }) {
        active_side.compacted = true;
    }
    let is_done = matches!(event, AgentEvent::Done { .. });
    let is_error = matches!(
        event,
        AgentEvent::Error(_) | AgentEvent::PromptRejected { .. }
    );
    let immediate = is_done || is_error || matches!(event, AgentEvent::SteeringRejected { .. });
    app.apply_side_chat_event(event);
    if is_done {
        let session_id = active_side.session_id.take();
        let prefix_len = active_side.prefix_len;
        let compacted = active_side.compacted;
        active_side.clear();
        if let Some(side) = app.side_chat()
            && let Err(err) = host.persist_side_messages(
                session_id.as_deref(),
                &side.messages,
                prefix_len,
                compacted,
            )
        {
            app.push_side_system_message(format!("failed to persist side chat: {err}"));
        }
    } else if is_error {
        active_side.clear();
    }

    immediate
}
