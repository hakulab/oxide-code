use std::pin::Pin;

use ox_core::agent::AgentEvent;
use ox_core::mailbox::ROOT_PEER_ID;
use ox_core::subagent::{TeamEvent, TeammateState};
use ratatui::backend::Backend;
use tokio::sync::Notify;

use super::today_cost::request_today_cost_refresh;
use super::{drain_unbounded_events, schedule_agent_redraw};
use crate::app::App;
use crate::runner::actions::start_mailbox_turn;
use crate::runner::state::RedrawState;
use crate::runner::{ActiveBackgroundOp, ActiveTurn, LoopState, RunnerHost};

pub(in crate::runner) fn handle_team_select(
    maybe_team: Option<TeamEvent>,
    app: &mut App,
    state: &mut LoopState,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    let mut refresh_today_cost = false;
    if let Some(immediate) = drain_unbounded_events(
        maybe_team,
        &mut state.team_event_rx,
        is_immediate_team_event,
        |event| {
            if is_today_cost_team_trigger(&event) {
                refresh_today_cost = true;
            }
            app.apply_team_event(event);
        },
    ) {
        if refresh_today_cost {
            request_today_cost_refresh(app, state);
        }
        schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer);
    }
}

const fn is_immediate_team_event(event: &TeamEvent) -> bool {
    matches!(
        event,
        TeamEvent::Spawned(_) | TeamEvent::StateChanged { .. }
    )
}

const fn is_today_cost_team_trigger(event: &TeamEvent) -> bool {
    matches!(
        event,
        TeamEvent::AgentEvent {
            event: AgentEvent::Done { .. }
                | AgentEvent::Error(_)
                | AgentEvent::ToolCallStart { .. },
            ..
        } | TeamEvent::StateChanged {
            state: TeammateState::Waiting
                | TeammateState::Completed
                | TeammateState::Failed(_)
                | TeammateState::Cancelled,
            ..
        }
    )
}

pub(in crate::runner) async fn wait_for_mailbox_notify(notify: Option<&Notify>) {
    if let Some(inner) = notify {
        inner.notified().await;
    }
}

pub(in crate::runner) async fn handle_mailbox_notify<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_turn: &mut ActiveTurn,
    active_idle_compact: &mut ActiveBackgroundOp,
    host: &mut H,
    redraw: &mut RedrawState,
) {
    if let Some(mailbox) = app.mailbox().cloned() {
        let pending = mailbox.drain_inbox(ROOT_PEER_ID);
        if !pending.is_empty() {
            active_idle_compact.cancel_and_clear();
            start_mailbox_turn(app, &pending, active_turn, host).await;
            redraw.needs_redraw = true;
        }
    }
}
