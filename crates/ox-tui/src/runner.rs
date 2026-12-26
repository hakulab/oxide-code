//! Async terminal runner driving [`App`] with Crossterm events and [`Agent`].

mod actions;
mod events;
mod host;
mod recap;
mod state;
mod statusline;
mod terminal;

use std::io;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::{Stream, StreamExt as _};
use ox_core::agent::Agent;
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginLifecycleEvent;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use tokio::signal::unix::{SignalKind, signal};

use self::actions::spawn_idle_compact;
#[cfg(test)]
use self::actions::{
    MAX_SHELL_OUTPUT_BYTES, apply_clipboard_paste_outcome, apply_compact_result,
    apply_plugin_command_outcome, apply_plugin_reload_outcome, copy_and_report_to,
    ensure_agent_session, format_shell_output, handle_app_action, handle_fork_session,
    handle_switch_session, persist_agent_turn_messages, rewind_agent_session,
    run_local_shell_command, run_local_shell_command_with_cancel, spawn_clipboard_paste_with,
    spawn_plugin_command, start_mailbox_turn, switch_agent_session, write_file_and_report,
};
#[cfg(test)]
use self::events::{FRAME_INTERVAL, handle_agent_event, prepare_and_render};
use self::events::{
    apply_statusline_result, drain_btw_events, drain_side_events, flush_pending_injected_shells,
    flush_plugin_view_resize_debounce, handle_agent_select, handle_background_event,
    handle_mailbox_notify, handle_notice_expiry, handle_optional_event, handle_plugin_hint_event,
    handle_plugin_lifecycle_today_cost, handle_plugin_task_select, handle_signal_event,
    handle_team_select, handle_terminal_select, handle_today_cost_rollover,
    idle_compaction_deadline, next_agent_event, next_from_rx, next_spinner_tick,
    notice_expiry_deadline, prepare_loop_iteration, prune_injected_peer_mail,
    reconcile_persisted_history_after_incomplete_turn, request_today_cost_refresh,
    schedule_agent_redraw, sleep_until_optional, today_rollover_deadline, wait_for_mailbox_notify,
};
use self::host::{
    AgentHost, CompactResult, EditorOutcome, ModelSwitchOutcome, RunnerHost,
    reload_plugins_in_place, sync_agent_context_metadata,
};
#[cfg(test)]
use self::host::{CompactPrepared, CompleteFuture, DetachedCompactFuture, spawn_prompt_wait_hooks};
pub use self::host::{
    PluginReloadOutcome, PluginReloader, PreparedPlugins, SinglePluginReloadOutcome,
};
#[cfg(test)]
use self::state::RedrawState;
use self::state::{
    ActiveBackgroundOp, ActiveBtw, ActivePluginLoad, ActiveSideTurn, ActiveTurn, BackgroundEvent,
    ClipboardPasteOutcome, CompactOutcome, DiffRefreshOutcome, DoctorRunOutcome, LoopContext,
    LoopControl, LoopState, PluginCommandOutcome, PluginLoadOutcome, PreparedPluginPayload,
    RecapOutcome, ServiceRestartOutcome, ServiceRestartTaskOutcome, ShellCommandOutcome,
    SinglePluginPayload, SinglePluginTaskOutcome, TurnPersistence, prompt_wait_cwd,
};
#[cfg(test)]
use self::statusline::StatuslineRefresher;
use self::terminal::TerminalGuard;
pub use self::terminal::restore_terminal_on_panic;
use crate::app::App;

trait SyncOutputBackend: Backend {
    fn begin_synchronized_update(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn end_synchronized_update(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: io::Write> SyncOutputBackend for CrosstermBackend<W> {
    fn begin_synchronized_update(&mut self) -> io::Result<()> {
        crossterm::queue!(self, BeginSynchronizedUpdate)
    }

    fn end_synchronized_update(&mut self) -> io::Result<()> {
        crossterm::execute!(self, EndSynchronizedUpdate)
    }
}

#[cfg(test)]
impl SyncOutputBackend for ratatui::backend::TestBackend {}

fn draw_synchronized<B: SyncOutputBackend>(terminal: &mut Terminal<B>, app: &mut App) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    terminal.backend_mut().begin_synchronized_update()?;
    let draw_result = terminal
        .draw(|frame| crate::render::ui::render(app, frame))
        .map(|_| ());
    let end_result = terminal.backend_mut().end_synchronized_update();
    draw_result?;
    end_result?;
    Ok(())
}

pub async fn run_tui(agent: Agent, mut app: App) -> Result<()> {
    let session_store = app
        .session_store()
        .cloned()
        .or_else(|| agent.session().map(|(store, _)| Arc::clone(store)));
    if app.session_store().is_none()
        && let Some(store) = &session_store
    {
        app.set_session_store(Arc::clone(store));
    }
    sync_agent_context_metadata(&agent, &mut app);
    let mut guard = TerminalGuard::enter(app.mouse_capture())?;
    let keyboard_enhancement = guard.keyboard_enhancement();
    let mut events = EventStream::new();
    let mut signals = unix_signal_stream()?;
    let model_resolver = app.model_resolver();
    let plugin_reloader = app.take_plugin_reloader();
    let doctor_runner = app.take_doctor_runner();
    let host = AgentHost {
        agent,
        session_store,
        model_resolver,
        plugin_reloader,
        doctor_runner,
        cwd: prompt_wait_cwd(&app),
        keyboard_enhancement,
    };
    let result = run_loop(
        guard.terminal_mut(),
        &mut app,
        &mut events,
        &mut signals,
        host,
    )
    .await;
    if let Some(team) = app.take_team() {
        _ = team.shutdown_all().await;
    }
    if let Some(handle) = app.take_peer_handle() {
        handle.shutdown().await;
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalEvent {
    Terminate,
    Continue,
}

fn unix_signal_stream() -> Result<impl Stream<Item = SignalEvent> + Unpin> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigcont = signal(SignalKind::from_raw(rustix::process::Signal::CONT.as_raw()))?;
    Ok(futures_util::stream::poll_fn(move |cx| {
        poll_unix_signals(
            sigterm.poll_recv(cx),
            sighup.poll_recv(cx),
            sigcont.poll_recv(cx),
        )
    }))
}

const fn poll_unix_signals(
    sigterm: Poll<Option<()>>,
    sighup: Poll<Option<()>>,
    sigcont: Poll<Option<()>>,
) -> Poll<Option<SignalEvent>> {
    if matches!(sigterm, Poll::Ready(Some(()))) || matches!(sighup, Poll::Ready(Some(()))) {
        return Poll::Ready(Some(SignalEvent::Terminate));
    }
    if matches!(sigcont, Poll::Ready(Some(()))) {
        return Poll::Ready(Some(SignalEvent::Continue));
    }
    Poll::Pending
}

async fn run_loop<B, S, Sig, H>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    signals: &mut Sig,
    mut host: H,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    Sig: Stream<Item = SignalEvent> + Unpin,
    H: RunnerHost<B>,
{
    let size = terminal.size()?;
    let mut state = LoopState::new((size.width, size.height), app, &host);
    let redraw_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(redraw_timer);

    loop {
        if matches!(
            prepare_loop_iteration(terminal, app, &mut state, &mut host).await?,
            LoopControl::Break
        ) {
            break;
        }

        let statusline_debounce = state.refresher.debounce_deadline();
        let notice_deadline = notice_expiry_deadline(app);
        let idle_compact_deadline = idle_compaction_deadline(app, &state, &host);
        let today_rollover = today_rollover_deadline(app, &state.today_cost);
        tokio::select! {
            maybe_signal = signals.next(), if !state.signals_closed => {
                if matches!(handle_signal_event(maybe_signal, terminal, app, &mut state, &mut host)?, LoopControl::Break) {
                    break;
                }
            }

            maybe_event = events.next() => {
                if matches!(handle_terminal_select(maybe_event, terminal, app, &mut state, &mut host).await?, LoopControl::Break) {
                    break;
                }
            }

            maybe_agent = next_agent_event(&mut state.active_turn.stream), if state.active_turn.stream.is_some() => {
                handle_agent_select(maybe_agent, terminal, app, &mut state, &mut host, redraw_timer.as_mut()).await?;
            }

            maybe_btw = next_agent_event(&mut state.active_btw.stream), if state.active_btw.stream.is_some() => {
                let immediate = drain_btw_events(maybe_btw, app, &mut state.active_btw);
                schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer.as_mut());
            }

            maybe_side = next_agent_event(&mut state.active_side.stream), if state.active_side.stream.is_some() => {
                handle_side_select(maybe_side, app, &mut state, &mut host, redraw_timer.as_mut());
            }

            () = &mut redraw_timer, if state.redraw.redraw_pending => {
                state.redraw.redraw_pending = false;
                state.redraw.needs_redraw = true;
            }

            () = next_spinner_tick(&mut state.spinner_tick), if state.spinner_tick.is_some() => {
                app.tick_spinner();
                state.redraw.needs_redraw = true;
            }

            Some(event) = state.background_rx.recv() => {
                handle_background_event(event, app, &mut state, &mut host);
                state.redraw.needs_redraw = true;
            }

            maybe_hint = next_from_rx(&mut state.plugin_hint_rx), if state.plugin_hint_rx.is_some() => {
                handle_plugin_hint_event(maybe_hint, app, &mut state.plugin_hint_rx);
                state.redraw.needs_redraw = true;
            }

            maybe_lifecycle = next_from_rx(&mut state.plugin_lifecycle_rx), if state.plugin_lifecycle_rx.is_some() => {
                handle_plugin_lifecycle_select(maybe_lifecycle, app, &mut state, &mut host);
            }

            maybe_task = next_from_rx(&mut state.plugin_task_event_rx), if state.plugin_task_event_rx.is_some() => {
                handle_plugin_task_select(maybe_task, app, &mut state, redraw_timer.as_mut());
            }

            maybe_team = next_from_rx(&mut state.team_event_rx), if state.team_event_rx.is_some() => {
                handle_team_select(maybe_team, app, &mut state, redraw_timer.as_mut());
            }

            maybe_permission = next_from_rx(&mut state.permission_rx), if state.permission_rx.is_some() => {
                handle_optional_event(maybe_permission, &mut state.permission_rx, &mut state.redraw, |req| app.enqueue_permission_request(req));
            }

            () = wait_for_mailbox_notify(state.mailbox_notify.as_deref()), if state.mailbox_notify.is_some() && state.active_turn.stream.is_none() && !state.active_manual_compact.is_active() && !app.is_loading_plugins() => {
                handle_mailbox_notify(app, &mut state.active_turn, &mut state.active_idle_compact, &mut host, &mut state.redraw);
            }

            Some(rendered) = state.refresher.result_rx.recv(), if state.refresher.in_flight => {
                state.redraw.needs_redraw |= apply_statusline_result(app, &mut state.refresher, rendered);
            }

            () = sleep_until_optional(statusline_debounce), if statusline_debounce.is_some() => {
                state.refresher.flush_resize_debounce();
            }

            () = sleep_until_optional(state.plugin_view_resize_deadline), if state.plugin_view_resize_deadline.is_some() => {
                state.plugin_view_resize_deadline = None;
                flush_plugin_view_resize_debounce(app, state.terminal_size, &state.background_tx);
            }

            () = sleep_until_optional(notice_deadline.map(|(at, _)| at)), if notice_deadline.is_some() => {
                handle_notice_expiry(app, notice_deadline, &mut state.redraw);
            }

            () = sleep_until_optional(idle_compact_deadline), if idle_compact_deadline.is_some() => {
                spawn_idle_compact(app, &mut state.active_idle_compact, &mut host, &state.background_tx);
            }

            () = sleep_until_optional(today_rollover), if today_rollover.is_some() => {
                handle_today_cost_rollover(app, &mut state);
            }
        }
    }

    app.cancel_pending_permissions();
    app.clear_permission_cache();
    Ok(())
}

fn handle_side_select<B, H>(
    maybe_side: Option<ox_core::agent::AgentEvent>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
    redraw_timer: std::pin::Pin<&mut tokio::time::Sleep>,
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

fn handle_plugin_lifecycle_select<B, H>(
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

fn handle_plugin_lifecycle_event<B, H>(event: PluginLifecycleEvent, app: &mut App, host: &mut H)
where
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

#[cfg(test)]
mod tests;
