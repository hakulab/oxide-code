//! Event loop frame helpers and per-source event dispatch for the TUI runner.

mod agent;
mod background;
mod side;
mod team;
mod terminal;
mod today_cost;

use std::pin::Pin;
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt as _;
use ox_core::agent::{AgentEvent, AgentEventStream};
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::mpsc;
use tokio::time::Instant;

#[cfg(test)]
pub(super) use self::agent::{handle_agent_event, is_today_cost_agent_trigger};
pub(super) use self::agent::{
    handle_agent_select, prune_injected_peer_mail,
    reconcile_persisted_history_after_incomplete_turn,
};
pub(super) use self::background::{
    flush_pending_injected_shells, flush_plugin_view_resize_debounce, handle_background_event,
    handle_plugin_hint_event, handle_plugin_task_select,
};
pub(super) use self::side::{drain_btw_events, drain_side_events};
pub(super) use self::team::{handle_mailbox_notify, handle_team_select, wait_for_mailbox_notify};
use self::terminal::drain_pending_app_actions;
pub(super) use self::terminal::{
    handle_signal_event, handle_terminal_select, maybe_spawn_diff_refresh,
};
pub(super) use self::today_cost::{
    handle_plugin_lifecycle_today_cost, handle_today_cost_rollover, request_today_cost_refresh,
    today_rollover_deadline,
};
use super::host::RunnerHost;
use super::state::{LoopControl, LoopState, RedrawState};
use super::statusline::StatuslineRefresher;
use super::{SyncOutputBackend, draw_synchronized};
use crate::app::App;
use crate::render::statusline::RenderedStatusline;
use crate::render::ui::statusline_slot_width;

pub(super) const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const SPINNER_TICK_INTERVAL: Duration = Duration::from_millis(100);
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

pub(super) async fn sleep_until_optional(deadline: Option<Instant>) {
    if let Some(at) = deadline {
        tokio::time::sleep_until(at).await;
    }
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

pub(super) async fn next_agent_event(stream: &mut Option<AgentEventStream>) -> Option<AgentEvent> {
    match stream {
        Some(inner) => inner.next().await,
        None => None,
    }
}

pub(super) async fn next_from_rx<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => None,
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
