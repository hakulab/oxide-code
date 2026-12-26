use std::io;
use std::pin::Pin;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, KeyEvent, KeyEventKind, MouseEventKind};
use futures_util::{FutureExt as _, StreamExt as _};
use ox_core::agent::{AgentEvent, AgentEventStream, SteeringOrigin};
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::plugin::{
    PluginError, PluginHint, PluginTaskEvent, RPC_METHOD_NOT_FOUND, StatsSummaryParams,
};
use ox_core::subagent::{TeamEvent, TeammateState};
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use super::actions::{
    apply_clipboard_paste_outcome, apply_compact_outcome, apply_plugin_command_outcome,
    apply_plugin_load_outcome, apply_recap_outcome, apply_service_restart_outcome,
    apply_single_plugin_task_outcome, handle_app_action, spawn_diff_refresh,
    spawn_plugin_view_resize_refresh, spawn_recap, start_mailbox_turn,
};
use super::host::RunnerHost;
use super::state::{
    ActiveBackgroundOp, ActiveBtw, ActiveSideTurn, ActiveTurn, BackgroundEvent, LoopContext,
    LoopControl, LoopState, RedrawState, ShellCommandOutcome, TodayCostOutcome, TodayCostTracker,
    TurnPersistence,
};
use super::statusline::StatuslineRefresher;
use super::{SignalEvent, SyncOutputBackend, draw_synchronized};
use crate::app::{App, AppAction, FullscreenMode, SideChatState, with_session_store};
use crate::render::statusline::RenderedStatusline;
use crate::render::ui::statusline_slot_width;

const SPINNER_TICK_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const PLUGIN_VIEW_RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
const TODAY_COST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DRAIN_AGENT_EVENTS: usize = 256;

pub(super) async fn prepare_loop_iteration<B, H>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> Result<LoopControl>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    if app.expire_transients(app.task_clock_now()) {
        state.redraw.needs_redraw = true;
    }
    if state
        .today_cost
        .resets_at_ms
        .is_some_and(|resets_at| app.wall_clock_now_ms() >= resets_at)
    {
        handle_today_cost_rollover(app, state);
    }
    {
        let mut ctx = state.context(terminal, app, host);
        if matches!(
            drain_pending_app_actions(&mut ctx).await?,
            LoopControl::Break
        ) {
            return Ok(LoopControl::Break);
        }
    }
    render_frame_if_needed(
        terminal,
        app,
        &mut state.refresher,
        state.terminal_size.0,
        &mut state.spinner_tick,
        &mut state.redraw,
    )?;
    if app.should_quit() {
        return Ok(LoopControl::Break);
    }
    state.prompt_wait.sync(app, host);
    Ok(LoopControl::Continue)
}

#[cfg(test)]
pub(super) fn prepare_and_render<B: SyncOutputBackend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    refresher: &mut StatuslineRefresher,
    terminal_width: u16,
    spinner_tick: &mut Option<tokio::time::Interval>,
    redraw: &mut RedrawState,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let now = app.task_clock_now();
    if app.expire_transients(now) {
        redraw.needs_redraw = true;
    }
    render_frame_if_needed(
        terminal,
        app,
        refresher,
        terminal_width,
        spinner_tick,
        redraw,
    )
}

fn render_frame_if_needed<B: SyncOutputBackend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    refresher: &mut StatuslineRefresher,
    terminal_width: u16,
    spinner_tick: &mut Option<tokio::time::Interval>,
    redraw: &mut RedrawState,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    sync_spinner_interval(app.needs_spinner(), spinner_tick);
    if redraw.needs_redraw {
        refresher.poll_refresh(app, statusline_slot_width(app, terminal_width));
        draw_synchronized(terminal, app)?;
        redraw.needs_redraw = false;
        redraw.redraw_pending = false;
        redraw.last_draw = Some(Instant::now());
    }
    Ok(())
}

fn sync_spinner_interval(active: bool, spinner_tick: &mut Option<tokio::time::Interval>) {
    if active && spinner_tick.is_none() {
        let mut interval = tokio::time::interval_at(
            Instant::now() + SPINNER_TICK_INTERVAL,
            SPINNER_TICK_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        *spinner_tick = Some(interval);
    } else if !active && spinner_tick.is_some() {
        *spinner_tick = None;
    }
}

pub(super) fn notice_expiry_deadline(app: &App) -> Option<(Instant, std::time::Instant)> {
    let now = app.task_clock_now();
    let expires_at = app.next_transient_expiry(now)?;
    let remaining = expires_at.saturating_duration_since(now);
    Some((Instant::now() + remaining, expires_at))
}

pub(super) fn idle_compaction_deadline<B: Backend, H: RunnerHost<B>>(
    app: &App,
    state: &LoopState,
    host: &H,
) -> Option<Instant> {
    if state.active_turn.stream.is_some()
        || state.active_manual_compact.is_active()
        || state.active_idle_compact.is_active()
    {
        return None;
    }
    let (timeout, keep_recent_tokens) = host.idle_compaction_config()?;
    let deadline_std = app.idle_compaction_deadline(timeout, keep_recent_tokens)?;
    Some(Instant::from_std(deadline_std))
}

pub(super) fn handle_signal_event<B: Backend, H: RunnerHost<B>>(
    maybe_signal: Option<SignalEvent>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> Result<LoopControl>
where
    B::Error: Send + Sync + 'static,
{
    match maybe_signal {
        Some(SignalEvent::Terminate) => {
            state.context(terminal, app, host).cancel_all_active();
            Ok(LoopControl::Break)
        }
        Some(SignalEvent::Continue) => {
            host.on_resume(terminal)?;
            let size = terminal.size()?;
            state.terminal_size = (size.width, size.height);
            state.redraw.needs_redraw = true;
            Ok(LoopControl::Continue)
        }
        None => {
            state.signals_closed = true;
            Ok(LoopControl::Continue)
        }
    }
}

pub(super) async fn handle_terminal_select<B, H>(
    maybe_event: Option<io::Result<Event>>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> Result<LoopControl>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let control = {
        let mut ctx = state.context(terminal, app, host);
        handle_terminal_event(maybe_event, &mut ctx).await?
    };
    if matches!(control, LoopControl::Break) {
        if state.redraw.redraw_pending {
            draw_synchronized(terminal, app)?;
        }
        return Ok(LoopControl::Break);
    }
    state.redraw.needs_redraw = true;
    Ok(LoopControl::Continue)
}

async fn handle_terminal_event<B, H>(
    maybe_event: Option<io::Result<Event>>,
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let Some(event_result) = maybe_event else {
        return Ok(LoopControl::Break);
    };
    match event_result? {
        Event::Key(key) => handle_key_event(key, ctx).await,

        Event::Mouse(mouse) => {
            if !matches!(mouse.kind, MouseEventKind::Moved) {
                let now = Instant::now().into_std();
                ctx.state.active_idle_compact.cancel_and_clear();
                ctx.app.record_activity(now);
            }
            let Some(action) = ctx.app.handle_mouse(mouse) else {
                return Ok(LoopControl::Continue);
            };
            handle_app_action(ctx, action).await
        }

        Event::Paste(text) => {
            let now = Instant::now().into_std();
            ctx.state.active_idle_compact.cancel_and_clear();
            maybe_spawn_return_recap(ctx, now);
            ctx.app.record_activity(now);
            ctx.app.handle_paste(text);
            Ok(LoopControl::Continue)
        }

        Event::FocusGained => {
            let now = Instant::now().into_std();
            maybe_spawn_return_recap(ctx, now);
            Ok(LoopControl::Continue)
        }

        Event::Resize(width, height) => {
            ctx.app.cancel_mouse_gesture();
            ctx.state.terminal_size = (width, height);
            if matches!(ctx.app.fullscreen(), Some(FullscreenMode::PluginView(_))) {
                ctx.state.plugin_view_resize_deadline =
                    Some(Instant::now() + PLUGIN_VIEW_RESIZE_DEBOUNCE);
            }
            Ok(LoopControl::Continue)
        }

        Event::FocusLost => {
            ctx.app.cancel_mouse_gesture();
            Ok(LoopControl::Continue)
        }
    }
}

async fn handle_key_event<B, H>(
    key: KeyEvent,
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let now = Instant::now().into_std();
    let is_press = key.kind == KeyEventKind::Press;
    if is_press {
        ctx.state.active_idle_compact.cancel_and_clear();
    }
    let action = ctx.app.handle_key(key);
    if is_press {
        if !matches!(
            action,
            Some(
                AppAction::Quit
                    | AppAction::Submit { .. }
                    | AppAction::RequestRecap { .. }
                    | AppAction::Clear
                    | AppAction::ArchiveSession
                    | AppAction::SwitchSession(_)
                    | AppAction::Fork { .. }
                    | AppAction::ForkSession { .. }
                    | AppAction::Rewind { .. }
            )
        ) {
            maybe_spawn_return_recap(ctx, now);
        }
        ctx.app.record_activity(now);
    }
    if let Some(action) = action
        && matches!(handle_app_action(ctx, action).await?, LoopControl::Break)
    {
        return Ok(LoopControl::Break);
    }
    drain_pending_app_actions(ctx).await
}

pub(super) async fn drain_pending_app_actions<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    while let Some(action) = ctx.app.take_pending_action() {
        if matches!(handle_app_action(ctx, action).await?, LoopControl::Break) {
            return Ok(LoopControl::Break);
        }
    }
    Ok(LoopControl::Continue)
}

fn maybe_spawn_return_recap<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    now: std::time::Instant,
) {
    if !ctx.state.active_recap.is_active() && ctx.app.is_return_recap_due(now) {
        ctx.app.mark_recapped_this_window();
        spawn_recap(
            ctx.app,
            &mut ctx.state.active_recap,
            ctx.host,
            &ctx.state.background_tx,
            false,
        );
    }
}

pub(super) fn maybe_spawn_diff_refresh(
    app: &App,
    action: &AppAction,
    background_tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    if let &AppAction::RefreshDiff {
        scope,
        generation,
        manual,
    } = action
    {
        spawn_diff_refresh(app, scope, generation, manual, background_tx);
    }
}

pub(super) async fn next_agent_event(stream: &mut Option<AgentEventStream>) -> Option<AgentEvent> {
    match stream {
        Some(inner) => inner.next().await,
        None => None,
    }
}

pub(super) async fn handle_agent_select<B, H>(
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
    );
    if refresh_today_cost {
        request_today_cost_refresh(app, state);
    }
    let flushed_shells = flush_pending_injected_shells(app, state, host);
    if !app.is_busy()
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
fn drain_agent_events<B: Backend, H: RunnerHost<B>>(
    first: Option<AgentEvent>,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    host: &mut H,
    background_tx: &mpsc::UnboundedSender<BackgroundEvent>,
) -> (bool, bool) {
    let mut compacted = matches!(first, Some(AgentEvent::Compacted { .. }));
    let mut diff_mutated = is_diff_mutating_event(first.as_ref());
    let mut refresh_today_cost = is_today_cost_agent_trigger(first.as_ref(), active_turn);
    let (mut immediate, mut pending_mail) =
        handle_agent_event(first, app, turn_persistence, active_turn, host);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        if !pending_mail.is_empty() {
            break;
        }
        let Some(stream) = active_turn.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if matches!(next, Some(AgentEvent::Compacted { .. })) {
            compacted = true;
        }
        if is_diff_mutating_event(next.as_ref()) {
            diff_mutated = true;
        }
        if is_today_cost_agent_trigger(next.as_ref(), active_turn) {
            refresh_today_cost = true;
        }
        let (next_immediate, next_mail) =
            handle_agent_event(next, app, turn_persistence, active_turn, host);
        if next_immediate {
            immediate = true;
        }
        if !next_mail.is_empty() {
            pending_mail = next_mail;
            break;
        }
    }
    if compacted {
        host.on_auto_compacted(app);
    }
    if diff_mutated && app.is_diff_pane_open() {
        let action = app.request_diff_refresh(false);
        maybe_spawn_diff_refresh(app, &action, background_tx);
    }
    if !pending_mail.is_empty() {
        start_mailbox_turn(app, &pending_mail, active_turn, host);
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

pub(super) fn is_today_cost_agent_trigger(
    event: Option<&AgentEvent>,
    active_turn: &ActiveTurn,
) -> bool {
    matches!(event, Some(AgentEvent::Done { .. } | AgentEvent::Error(_)))
        || (matches!(event, Some(AgentEvent::ToolCallStart { .. }))
            && active_turn.active_tool_calls.is_empty())
}

pub(super) fn handle_agent_event<B: Backend, H: RunnerHost<B>>(
    maybe_agent: Option<AgentEvent>,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) -> (bool, Vec<PeerMessage>) {
    let Some(event) = maybe_agent else {
        finish_turn(app, active_turn);
        host.sync_context_metadata(app);
        reconcile_persisted_history_after_incomplete_turn(app, turn_persistence);
        if app.is_busy() {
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
            if !messages.is_empty() && (app.session_store().is_none() || app.session_id().is_some())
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
        | AgentEvent::CompactionWarning(_) => {}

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
        reconcile_persisted_history_after_incomplete_turn(app, turn_persistence);
    }
    if let Some(compacted) = done_compacted {
        persist_completed_turn(app, turn_persistence, host, compacted);
    }
    (immediate, pending_mail)
}

fn finish_turn(app: &mut App, active_turn: &mut ActiveTurn) {
    prune_injected_peer_mail(app, active_turn);
    active_turn.stream = None;
    active_turn.steering = None;
    active_turn.cancel = None;
    active_turn.detach = None;
    active_turn.clear_turn_metrics();
    app.set_active_detach(None);
    app.restore_pending_steering();
    app.record_activity(Instant::now().into_std());
}

pub(super) fn prune_injected_peer_mail(app: &App, active_turn: &mut ActiveTurn) {
    let injected = std::mem::take(&mut active_turn.peer_steering_injected);
    if injected > 0
        && let Some(mailbox) = app.mailbox()
    {
        mailbox.prune_inbox_prefix(ROOT_PEER_ID, injected);
    }
}

pub(super) fn reconcile_persisted_history_after_incomplete_turn(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
) {
    let (Some(store), Some(session_id)) = (
        app.session_store().cloned(),
        app.session_id().map(str::to_owned),
    ) else {
        return;
    };
    match with_session_store(&store, |s| s.load_hydrated_active_messages(&session_id)) {
        Ok(persisted) if persisted.len() > turn_persistence.prefix_len() => {
            turn_persistence.reset(persisted.len());
            app.replace_messages(persisted);
        }
        Ok(_) => {}
        Err(err) => {
            app.push_system_message(format!("failed to reload session history: {err}"));
        }
    }
}

fn persist_completed_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    host: &mut H,
    compacted: bool,
) {
    let persist_compacted = turn_persistence.unsaved_compacted().unwrap_or(false) || compacted;
    if app.session_store().is_some() && app.session_id().is_none() {
        turn_persistence.mark_unsaved(persist_compacted);
        return;
    }
    match host.persist_turn_messages(
        app.messages(),
        turn_persistence.prefix_len(),
        persist_compacted,
    ) {
        Ok(()) => turn_persistence.reset(app.messages().len()),
        Err(err) => {
            turn_persistence.mark_unsaved(compacted);
            app.push_system_message(format!("failed to persist session: {err}"));
        }
    }
}

fn elapsed_model_turn_ms(model_turn_started_at: Option<Instant>, app: &App) -> Option<i64> {
    if let Some(started) = model_turn_started_at {
        return Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX));
    }
    app.turn_started_at()
        .map(|started| i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX))
}

pub(super) fn drain_btw_events(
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

pub(super) fn drain_side_events<B: Backend, H: RunnerHost<B>>(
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
        active_side.stream = None;
        active_side.cancel = None;
        active_side.session_id = None;
        active_side.prefix_len = 0;
        active_side.compacted = false;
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
        active_side.stream = None;
        active_side.cancel = None;
        active_side.prefix_len = 0;
        active_side.compacted = false;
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
        active_side.stream = None;
        active_side.cancel = None;
        active_side.session_id = None;
        active_side.prefix_len = 0;
        active_side.compacted = false;
    }

    immediate
}

pub(super) fn schedule_agent_redraw(
    immediate: bool,
    redraw: &mut RedrawState,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    if immediate {
        redraw.needs_redraw = true;
        return;
    }
    match redraw.last_draw {
        Some(prev) if prev.elapsed() < FRAME_INTERVAL => {
            if !redraw.redraw_pending {
                redraw_timer.reset(prev + FRAME_INTERVAL);
                redraw.redraw_pending = true;
            }
        }
        _ => {
            redraw.needs_redraw = true;
        }
    }
}

pub(super) async fn next_spinner_tick(interval: &mut Option<tokio::time::Interval>) {
    if let Some(inner) = interval {
        _ = inner.tick().await;
    }
}

pub(super) fn handle_background_event<B: Backend, H: RunnerHost<B>>(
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
                    Ok(out) if out.mode == ox_core::plugin::PluginCommandOutputMode::Prompt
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

pub(super) fn flush_pending_injected_shells<B: Backend, H: RunnerHost<B>>(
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

pub(super) async fn next_from_rx<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => None,
    }
}

pub(super) fn handle_plugin_hint_event(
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

pub(super) fn handle_optional_event<T>(
    maybe_event: Option<T>,
    rx: &mut Option<mpsc::UnboundedReceiver<T>>,
    redraw: &mut RedrawState,
    apply: impl FnOnce(T),
) {
    match maybe_event {
        Some(event) => {
            apply(event);
            redraw.needs_redraw = true;
        }
        None => {
            *rx = None;
        }
    }
}

pub(super) fn handle_plugin_task_select(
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

pub(super) fn handle_team_select(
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

fn drain_unbounded_events<T>(
    first: Option<T>,
    rx: &mut Option<mpsc::UnboundedReceiver<T>>,
    is_immediate: impl Fn(&T) -> bool,
    mut apply: impl FnMut(T),
) -> Option<bool> {
    let Some(first) = first else {
        *rx = None;
        return None;
    };
    let mut immediate = is_immediate(&first);
    apply(first);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(inner) = rx.as_mut() else {
            break;
        };
        match inner.try_recv() {
            Ok(next) => {
                immediate |= is_immediate(&next);
                apply(next);
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                *rx = None;
                break;
            }
        }
    }
    Some(immediate)
}

pub(super) async fn wait_for_mailbox_notify(notify: Option<&Notify>) {
    if let Some(inner) = notify {
        inner.notified().await;
    }
}

pub(super) fn handle_mailbox_notify<B: Backend, H: RunnerHost<B>>(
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
            start_mailbox_turn(app, &pending, active_turn, host);
            redraw.needs_redraw = true;
        }
    }
}

pub(super) fn apply_statusline_result(
    app: &mut App,
    refresher: &mut StatuslineRefresher,
    rendered: RenderedStatusline,
) -> bool {
    let changed = app.statusline_output() != &rendered;
    if changed {
        app.set_statusline_output(rendered);
    }
    refresher.complete_in_flight();
    changed
}

pub(super) async fn sleep_until_optional(deadline: Option<Instant>) {
    if let Some(at) = deadline {
        tokio::time::sleep_until(at).await;
    }
}

pub(super) fn flush_plugin_view_resize_debounce(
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

pub(super) fn handle_notice_expiry(
    app: &mut App,
    notice_deadline: Option<(Instant, std::time::Instant)>,
    redraw: &mut RedrawState,
) {
    let now = app.task_clock_now();
    let prune_at = notice_deadline.map_or(now, |(_, expires_at)| now.max(expires_at));
    _ = app.expire_transients(prune_at);
    redraw.needs_redraw = true;
}

pub(super) fn request_today_cost_refresh(app: &mut App, state: &mut LoopState) {
    let tracker = &mut state.today_cost;
    if !app.statusline().needs_today_cost() {
        clear_today_cost(app, tracker);
        return;
    }

    let Some(client) = find_healthy_stats_summary_plugin(app) else {
        clear_today_cost(app, tracker);
        return;
    };

    if tracker.in_flight {
        tracker.pending_refresh = true;
        return;
    }

    tracker.in_flight = true;
    tracker.pending_refresh = false;
    let generation = tracker.generation;
    let tx = state.background_tx.clone();
    tokio::spawn(async move {
        let timeout_ms = u64::try_from(TODAY_COST_TIMEOUT.as_millis()).unwrap_or(u64::MAX);
        let params = StatsSummaryParams::default();
        let result =
            match tokio::time::timeout(TODAY_COST_TIMEOUT, client.stats_summary(&params)).await {
                Ok(outcome) => outcome,
                Err(_) => Err(PluginError::Timeout(timeout_ms)),
            };
        _ = tx.send(BackgroundEvent::TodayCost(TodayCostOutcome {
            generation,
            result,
        }));
    });
}

pub(super) fn handle_plugin_lifecycle_today_cost(
    is_restarted: bool,
    is_unavailable: bool,
    app: &mut App,
    state: &mut LoopState,
) {
    if is_restarted {
        request_today_cost_refresh(app, state);
    } else if is_unavailable && find_healthy_stats_summary_plugin(app).is_none() {
        clear_today_cost(app, &mut state.today_cost);
    }
}

pub(super) fn today_rollover_deadline(app: &App, tracker: &TodayCostTracker) -> Option<Instant> {
    if !app.statusline().needs_today_cost() {
        return None;
    }
    let resets_at_ms = tracker.resets_at_ms?;
    let remaining_ms = resets_at_ms.saturating_sub(app.wall_clock_now_ms()).max(0);
    let duration = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(u64::MAX));
    Instant::now().checked_add(duration)
}

pub(super) fn handle_today_cost_rollover(app: &mut App, state: &mut LoopState) {
    state.today_cost.resets_at_ms = None;
    request_today_cost_refresh(app, state);
}

fn apply_today_cost_outcome(app: &mut App, state: &mut LoopState, outcome: TodayCostOutcome) {
    state.today_cost.in_flight = false;
    if outcome.generation == state.today_cost.generation {
        match outcome.result {
            Ok(today) => {
                app.set_today_cost_usd(today.cost_usd);
                let now_ms = app.wall_clock_now_ms();
                state.today_cost.resets_at_ms =
                    today.resets_at_ms.filter(|&resets_at| resets_at > now_ms);
            }
            Err(
                PluginError::Rpc {
                    code: RPC_METHOD_NOT_FOUND,
                    ..
                }
                | PluginError::Unavailable { .. },
            ) => {
                app.set_today_cost_usd(None);
                state.today_cost.resets_at_ms = None;
            }
            Err(err) => {
                tracing::debug!(error = %err, "stats/summary RPC failed, retaining previous spend");
            }
        }
    }
    if std::mem::take(&mut state.today_cost.pending_refresh) {
        request_today_cost_refresh(app, state);
    }
}

fn clear_today_cost(app: &mut App, tracker: &mut TodayCostTracker) {
    app.set_today_cost_usd(None);
    tracker.resets_at_ms = None;
    tracker.pending_refresh = false;
    tracker.generation = tracker.generation.wrapping_add(1);
}

fn find_healthy_stats_summary_plugin(
    app: &App,
) -> Option<std::sync::Arc<ox_core::plugin::PluginClient>> {
    app.plugins()
        .iter()
        .find(|client| {
            client.manifest().capabilities.stats_summary && !app.is_client_unavailable(client)
        })
        .cloned()
}
