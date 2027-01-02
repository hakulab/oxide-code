use std::pin::Pin;

use anyhow::Result;
use futures_util::{FutureExt as _, StreamExt as _};
use ox_core::agent::{AgentEvent, SteeringOrigin};
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::session::with_session_store;
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::background::{flush_pending_injected_shells, spawn_diff_refresh_if_open};
use super::today_cost::request_today_cost_refresh;
use super::{MAX_DRAIN_AGENT_EVENTS, schedule_agent_redraw};
use crate::app::{App, AppAction};
use crate::runner::actions::{handle_app_action, start_mailbox_turn};
use crate::runner::{
    ActiveTurn, BackgroundEvent, LoopState, RunnerHost, SyncOutputBackend, TurnPersistence,
    draw_synchronized,
};

pub(in crate::runner) async fn handle_agent_select<B, H>(
    maybe_agent: Option<AgentEvent>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let (immediate, refresh_today_cost) = drain_agent_events(
        maybe_agent,
        app,
        &mut state.turn_persistence,
        &mut state.active_turn,
        host,
        &state.background_tx,
    )
    .await;
    if refresh_today_cost {
        request_today_cost_refresh(app, state);
    }
    let flushed_shells = flush_pending_injected_shells(app, state, host).await;
    if !app.root_is_busy()
        && state.active_turn.stream.is_none()
        && let Some(pending) = app.take_pending_compact()
    {
        draw_synchronized(terminal, app)?;
        let mut ctx = state.context(terminal, app, host);
        _ = handle_app_action(&mut ctx, AppAction::Compact(pending.focus)).await?;
        state.redraw.needs_redraw = true;
    } else {
        schedule_agent_redraw(immediate || flushed_shells, &mut state.redraw, redraw_timer);
    }
    Ok(())
}

/// Returns `(immediate_redraw, refresh_today_cost)`.
async fn drain_agent_events<B: Backend, H: RunnerHost<B>>(
    first: Option<AgentEvent>,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    host: &mut H,
    background_tx: &mpsc::UnboundedSender<BackgroundEvent>,
) -> (bool, bool) {
    let mut compacted = false;
    let mut diff_mutated = false;
    let mut refresh_today_cost = false;
    let mut immediate = false;
    let mut pending_mail = Vec::new();
    let mut next = first;
    let mut remaining = MAX_DRAIN_AGENT_EVENTS;
    loop {
        compacted |= matches!(next, Some(AgentEvent::Compacted { .. }));
        diff_mutated |= is_diff_mutating_event(next.as_ref());
        refresh_today_cost |= is_today_cost_agent_trigger(next.as_ref(), active_turn);
        let (event_immediate, event_mail) =
            handle_agent_event(next, app, turn_persistence, active_turn, host).await;
        immediate |= event_immediate;
        if !event_mail.is_empty() {
            pending_mail = event_mail;
            break;
        }
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        let Some(stream) = active_turn.stream.as_mut() else {
            break;
        };
        let Some(polled) = stream.next().now_or_never() else {
            break;
        };
        next = polled;
    }
    if compacted {
        host.on_auto_compacted(app);
    }
    if diff_mutated {
        spawn_diff_refresh_if_open(app, false, background_tx);
    }
    if !pending_mail.is_empty() {
        start_mailbox_turn(app, &pending_mail, active_turn, host).await;
        immediate = true;
    }
    (immediate, refresh_today_cost)
}

fn is_diff_mutating_event(event: Option<&AgentEvent>) -> bool {
    matches!(
        event,
        Some(AgentEvent::ToolResult { name, .. })
            if matches!(name.as_str(), "write" | "edit" | "bash")
    )
}

pub(in crate::runner) fn is_today_cost_agent_trigger(
    event: Option<&AgentEvent>,
    active_turn: &ActiveTurn,
) -> bool {
    matches!(event, Some(AgentEvent::Done { .. } | AgentEvent::Error(_)))
        || (matches!(event, Some(AgentEvent::ToolCallStart { .. }))
            && active_turn.active_tool_calls.is_empty())
}

pub(in crate::runner) async fn handle_agent_event<B: Backend, H: RunnerHost<B>>(
    maybe_agent: Option<AgentEvent>,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) -> (bool, Vec<PeerMessage>) {
    let Some(event) = maybe_agent else {
        finish_turn(app, active_turn);
        host.sync_context_metadata(app);
        reconcile_persisted_history_after_incomplete_turn(app, turn_persistence).await;
        if app.root_is_busy() {
            app.apply_agent_event(AgentEvent::Error("agent stream ended unexpectedly".into()));
        }
        return (true, Vec::new());
    };
    let immediate = matches!(
        event,
        AgentEvent::SteeringInjected { .. }
            | AgentEvent::SteeringRejected { .. }
            | AgentEvent::PromptRejected { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::Compacted { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::SessionModeChanged(_)
            | AgentEvent::Done { .. }
            | AgentEvent::Error(_)
    );
    let mut pending_mail = Vec::new();
    let mut done_compacted = None;
    let mut reconcile_after_incomplete = false;
    let mut sync_context = false;
    match &event {
        AgentEvent::ToolCallStart { id, .. } => {
            _ = active_turn.active_tool_calls.insert(id.clone());
        }

        AgentEvent::ToolResult { call_id, .. } => {
            _ = active_turn.active_tool_calls.remove(call_id);
            if active_turn.active_tool_calls.is_empty() {
                active_turn.reset_model_turn();
            }
            sync_context = true;
        }

        AgentEvent::TurnUsage(usage) => {
            let duration_ms = elapsed_model_turn_ms(active_turn.model_turn_started_at, app);
            app.record_turn_throughput(usage.output_tokens, duration_ms);
        }

        AgentEvent::SteeringInjected { origin, .. } => {
            if *origin == SteeringOrigin::PeerMail {
                active_turn.peer_steering_injected += 1;
            }
            active_turn.reset_model_turn();
        }

        AgentEvent::Compacted { messages, .. } => {
            active_turn.compacted = true;
            sync_context = true;
            if !messages.is_empty()
                && (app.session_store().is_none() || app.root_session_id().is_some())
            {
                turn_persistence.reset(messages.len());
            }
        }

        AgentEvent::TextDelta(_)
        | AgentEvent::ThinkingDelta(_)
        | AgentEvent::ToolProgress { .. }
        | AgentEvent::SteeringRejected { .. }
        | AgentEvent::Compacting { .. }
        | AgentEvent::CompactionFailed { .. }
        | AgentEvent::CompactionWarning(_)
        | AgentEvent::ServerToolUse { .. }
        | AgentEvent::ServerToolResult { .. }
        | AgentEvent::Citation(_) => {}

        AgentEvent::SessionModeChanged(_) => sync_context = true,

        AgentEvent::Done { .. } => {
            done_compacted = Some(active_turn.compacted);
            sync_context = true;
            finish_turn(app, active_turn);
            if let Some(mailbox) = app.mailbox() {
                pending_mail = mailbox.drain_inbox(ROOT_PEER_ID);
            }
        }

        AgentEvent::PromptRejected { .. } => {
            reconcile_after_incomplete = true;
            finish_turn(app, active_turn);
        }

        AgentEvent::Error(_) => {
            reconcile_after_incomplete = true;
            sync_context = true;
            finish_turn(app, active_turn);
        }
    }
    app.apply_agent_event(event);
    if sync_context {
        host.sync_context_metadata(app);
    }
    if reconcile_after_incomplete {
        reconcile_persisted_history_after_incomplete_turn(app, turn_persistence).await;
    }
    if let Some(compacted) = done_compacted {
        persist_completed_turn(app, turn_persistence, host, compacted).await;
    }
    (immediate, pending_mail)
}

fn finish_turn(app: &mut App, active_turn: &mut ActiveTurn) {
    prune_injected_peer_mail(app, active_turn);
    active_turn.stream = None;
    app.set_root_busy(false);
    active_turn.steering = None;
    active_turn.cancel = None;
    active_turn.detach = None;
    active_turn.clear_turn_metrics();
    app.set_active_detach(None);
    app.restore_root_pending_steering();
    app.record_activity(Instant::now().into_std());
}

pub(in crate::runner) fn prune_injected_peer_mail(app: &App, active_turn: &mut ActiveTurn) {
    let injected = std::mem::take(&mut active_turn.peer_steering_injected);
    if injected > 0
        && let Some(mailbox) = app.mailbox()
    {
        mailbox.prune_inbox_prefix(ROOT_PEER_ID, injected);
    }
}

pub(in crate::runner) async fn reconcile_persisted_history_after_incomplete_turn(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
) {
    let (Some(store), Some(session_id)) = (
        app.session_store().cloned(),
        app.root_session_id().map(str::to_owned),
    ) else {
        return;
    };
    match with_session_store(&store, move |s| {
        s.load_hydrated_active_messages(&session_id)
    })
    .await
    {
        Ok(persisted) if persisted.len() > turn_persistence.prefix_len() => {
            turn_persistence.reset(persisted.len());
            app.replace_root_messages(persisted);
        }
        Ok(_) => {}
        Err(err) => {
            app.push_root_system_message(format!("failed to reload session history: {err}"));
        }
    }
}

fn elapsed_model_turn_ms(model_turn_started_at: Option<Instant>, app: &App) -> Option<i64> {
    if let Some(started) = model_turn_started_at {
        return Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX));
    }
    app.root_turn_started_at()
        .map(|started| i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX))
}

pub(super) async fn persist_completed_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    host: &mut H,
    compacted: bool,
) {
    let persist_compacted = turn_persistence.unsaved_compacted().unwrap_or(false) || compacted;
    if app.session_store().is_some() && app.root_session_id().is_none() {
        turn_persistence.mark_unsaved(persist_compacted);
        return;
    }
    match host
        .persist_turn_messages(
            app.root_messages(),
            turn_persistence.prefix_len(),
            persist_compacted,
        )
        .await
    {
        Ok(()) => turn_persistence.reset(app.root_messages().len()),
        Err(err) => {
            turn_persistence.mark_unsaved(compacted);
            app.push_root_system_message(format!("failed to persist session: {err}"));
        }
    }
}
