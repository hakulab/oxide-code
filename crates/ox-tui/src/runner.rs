//! Async terminal runner driving [`App`] with Crossterm events and [`Agent`].

mod actions;
mod daemon_host;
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
use self::daemon_host::{DaemonHandshakeResult, DaemonRunnerHost};
pub use self::daemon_host::{DaemonSessionStartup, DaemonTuiExit, DaemonTuiOptions};
#[cfg(test)]
use self::events::{FRAME_INTERVAL, handle_agent_event, handle_plugin_lifecycle_event};
use self::events::{
    apply_daemon_config_update, apply_statusline_result, drain_btw_events,
    flush_pending_injected_shells, flush_plugin_view_resize_debounce,
    flush_prompt_suggest_debounce, handle_agent_select, handle_background_event,
    handle_daemon_select, handle_mailbox_notify, handle_notice_expiry, handle_optional_event,
    handle_plugin_lifecycle_select, handle_plugin_task_select, handle_side_select,
    handle_signal_event, handle_team_select, handle_terminal_select, handle_today_cost_rollover,
    idle_compaction_deadline, next_agent_event, next_from_rx, next_spinner_tick,
    notice_expiry_deadline, prepare_loop_iteration, prune_injected_peer_mail,
    reconcile_persisted_history_after_incomplete_turn, schedule_agent_redraw, sleep_until_optional,
    today_rollover_deadline, wait_for_mailbox_notify,
};
use self::host::{
    AgentHost, CompactResult, EditorOutcome, ModelSwitchOutcome, RunnerHost,
    reload_plugins_in_place, sync_agent_context_metadata,
};
pub use self::host::{
    AuthLoginExecutor, AuthLoginRequest, PluginReloadOutcome, PluginReloader, PreparedPlugins,
    ProfileSwitchOutcome, SinglePluginReloadOutcome,
};
#[cfg(test)]
use self::host::{CompactPrepared, CompleteFuture, DetachedCompactFuture, spawn_prompt_wait_hooks};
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
pub(crate) use self::terminal::TerminalGuard;
pub use self::terminal::restore_terminal_on_panic;
use crate::app::{App, PendingPluginUiRequest};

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
    app.set_keyboard_enhancement(keyboard_enhancement);
    let mut events = EventStream::new();
    let mut signals = unix_signal_stream()?;
    let model_resolver = app.model_resolver();
    let plugin_reloader = app.take_plugin_reloader();
    let doctor_runner = app.take_doctor_runner();
    let base_tools = Arc::clone(agent.tools());
    let host = AgentHost {
        agent,
        base_tools,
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

/// Runs the interactive terminal UI backed by a connected [`ox_daemon::DaemonClient`].
pub async fn run_tui_daemon(
    client: ox_daemon::DaemonClient,
    options: DaemonTuiOptions,
    mut app: App,
) -> Result<DaemonTuiExit> {
    let pick_on_start = matches!(options.startup, DaemonSessionStartup::Pick);
    let doctor_runner = app.take_doctor_runner();
    let mut guard = TerminalGuard::enter(app.mouse_capture())?;
    let keyboard_enhancement = guard.keyboard_enhancement();
    app.set_keyboard_enhancement(keyboard_enhancement);
    let handshake =
        DaemonRunnerHost::connect(client, options, doctor_runner, keyboard_enhancement).await?;
    let mut host = apply_daemon_handshake(handshake, &mut app, pick_on_start);
    let mut events = EventStream::new();
    let mut signals = unix_signal_stream()?;
    let result = run_loop_with_host(
        guard.terminal_mut(),
        &mut app,
        &mut events,
        &mut signals,
        &mut host,
    )
    .await;
    let exit = host.finish().await;
    result?;
    Ok(exit)
}

/// Drives the daemon-backed TUI runner against a [`ratatui::backend::TestBackend`] and synthetic
/// terminal events for offline integration tests.
#[doc(hidden)]
pub async fn run_tui_daemon_with_test_backend(
    terminal: &mut Terminal<ratatui::backend::TestBackend>,
    mut event_rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
    client: ox_daemon::DaemonClient,
    options: DaemonTuiOptions,
    app: &mut App,
    mut on_iteration: impl FnMut(&App),
) -> Result<DaemonTuiExit> {
    let pick_on_start = matches!(options.startup, DaemonSessionStartup::Pick);
    let doctor_runner = app.take_doctor_runner();
    let handshake = DaemonRunnerHost::connect(client, options, doctor_runner, false).await?;
    let mut host = apply_daemon_handshake(handshake, app, pick_on_start);
    let mut events =
        futures_util::stream::poll_fn(move |cx| event_rx.poll_recv(cx).map(|opt| opt.map(Ok)));
    let mut signals = futures_util::stream::pending::<SignalEvent>();
    let result = run_loop_with_host_observed(
        terminal,
        app,
        &mut events,
        &mut signals,
        &mut host,
        Some(&mut on_iteration),
    )
    .await;
    let exit = host.finish().await;
    result?;
    Ok(exit)
}

fn apply_daemon_handshake(
    handshake: DaemonHandshakeResult,
    app: &mut App,
    pick_on_start: bool,
) -> DaemonRunnerHost {
    let DaemonHandshakeResult {
        host,
        initial_session_id,
        initial_read_only,
        initial_config,
        context_metadata,
    } = handshake;
    app.set_daemon_mode(true);
    app.set_read_only(initial_read_only);
    if let Some(sid) = initial_session_id {
        app.set_session_id(sid);
    }
    apply_daemon_config_update(app, initial_config);
    if let Some(meta) = context_metadata {
        app.set_context_metadata(meta);
    }
    if pick_on_start {
        app.open_resume_from_store();
    }
    host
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
    run_loop_with_host(terminal, app, events, signals, &mut host).await
}

async fn run_loop_with_host<B, S, Sig, H>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    signals: &mut Sig,
    host: &mut H,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    Sig: Stream<Item = SignalEvent> + Unpin,
    H: RunnerHost<B>,
{
    run_loop_with_host_observed(terminal, app, events, signals, host, None).await
}

fn notify_observer(observer: &mut Option<&mut dyn FnMut(&App)>, app: &App) {
    if let Some(cb) = observer.as_deref_mut() {
        cb(app);
    }
}

async fn run_loop_with_host_observed<B, S, Sig, H>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    signals: &mut Sig,
    host: &mut H,
    mut on_iteration: Option<&mut dyn FnMut(&App)>,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    Sig: Stream<Item = SignalEvent> + Unpin,
    H: RunnerHost<B>,
{
    let mut state = init_loop_state(terminal, app, host)?;
    let redraw_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(redraw_timer);

    loop {
        if matches!(
            prepare_loop_iteration(terminal, app, &mut state, host).await?,
            LoopControl::Break
        ) {
            break;
        }
        notify_observer(&mut on_iteration, app);
        let deadlines = next_loop_deadlines(app, &state, host);
        tokio::select! {
            maybe_signal = signals.next(), if !state.signals_closed => if matches!(handle_signal_event(maybe_signal, terminal, app, &mut state, host)?, LoopControl::Break) { break; },
            maybe_event = events.next() => if matches!(handle_terminal_select(maybe_event, terminal, app, &mut state, host).await?, LoopControl::Break) { break; },
            maybe_agent = next_agent_event(&mut state.active_turn.stream), if state.active_turn.stream.is_some() => {
                handle_agent_select(maybe_agent, terminal, app, &mut state, host, redraw_timer.as_mut()).await?;
            }

            maybe_btw = next_agent_event(&mut state.active_btw.stream), if state.active_btw.stream.is_some() => {
                let immediate = drain_btw_events(maybe_btw, app, &mut state.active_btw);
                schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer.as_mut());
            }

            maybe_side = next_agent_event(&mut state.active_side.stream), if state.active_side.stream.is_some() => {
                handle_side_select(maybe_side, app, &mut state, host, redraw_timer.as_mut()).await;
            }

            maybe_daemon = next_from_rx(&mut state.daemon_event_rx), if state.daemon_event_rx.is_some() => {
                if matches!(handle_daemon_select(maybe_daemon, terminal, app, &mut state, host, redraw_timer.as_mut()).await?, LoopControl::Break) {
                    break;
                }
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
                handle_background_event(event, app, &mut state, host).await;
                state.redraw.needs_redraw = true;
            }

            maybe_hint = next_from_rx(&mut state.plugin_hint_rx), if state.plugin_hint_rx.is_some() => {
                handle_optional_event(maybe_hint, &mut state.plugin_hint_rx, &mut state.redraw, |(plugin, hint)| apply_plugin_hint(app, &plugin, &hint));
            }
            maybe_plugin_ui = next_from_rx(&mut state.plugin_ui_rx), if state.plugin_ui_rx.is_some() => {
                handle_optional_event(maybe_plugin_ui, &mut state.plugin_ui_rx, &mut state.redraw, |req| apply_plugin_ui_request(app, req));
            }
            maybe_lifecycle = next_from_rx(&mut state.plugin_lifecycle_rx), if state.plugin_lifecycle_rx.is_some() => {
                handle_plugin_lifecycle_select(maybe_lifecycle, app, &mut state, host);
            }

            maybe_task = next_from_rx(&mut state.plugin_task_event_rx), if state.plugin_task_event_rx.is_some() => {
                handle_plugin_task_select(maybe_task, app, &mut state, redraw_timer.as_mut());
            }

            maybe_notice = next_from_rx(&mut state.plugin_notice_rx), if state.plugin_notice_rx.is_some() => {
                handle_optional_event(maybe_notice, &mut state.plugin_notice_rx, &mut state.redraw, |ev| app.apply_plugin_notice_event(&ev));
            }

            maybe_team = next_from_rx(&mut state.team_event_rx), if state.team_event_rx.is_some() => {
                handle_team_select(maybe_team, app, &mut state, redraw_timer.as_mut());
            }

            maybe_permission = next_from_rx(&mut state.permission_rx), if state.permission_rx.is_some() => {
                handle_optional_event(maybe_permission, &mut state.permission_rx, &mut state.redraw, |req| app.enqueue_permission_request(req));
            }

            () = wait_for_mailbox_notify(state.mailbox_notify.as_deref()), if state.mailbox_notify.is_some() && state.active_turn.stream.is_none() && !state.active_manual_compact.is_active() && !app.is_loading_plugins() => {
                handle_mailbox_notify(app, &mut state.active_turn, &mut state.active_idle_compact, host, &mut state.redraw).await;
            }

            Some(rendered) = state.refresher.result_rx.recv(), if state.refresher.in_flight => {
                state.redraw.needs_redraw |= apply_statusline_result(app, &mut state.refresher, rendered);
            }

            () = sleep_until_optional(deadlines.statusline_debounce), if deadlines.statusline_debounce.is_some() => {
                state.refresher.flush_resize_debounce();
            }

            () = sleep_until_optional(deadlines.prompt_suggest_debounce), if deadlines.prompt_suggest_debounce.is_some() => {
                flush_prompt_suggest_debounce(app, &mut state);
            }

            () = sleep_until_optional(state.plugin_view_resize_deadline), if state.plugin_view_resize_deadline.is_some() => {
                state.plugin_view_resize_deadline = None;
                flush_plugin_view_resize_debounce(app, host, state.terminal_size, &state.background_tx);
            }

            () = sleep_until_optional(deadlines.notice.map(|(at, _)| at)), if deadlines.notice.is_some() => {
                handle_notice_expiry(app, deadlines.notice, &mut state.redraw);
            }

            () = sleep_until_optional(deadlines.idle_compact), if deadlines.idle_compact.is_some() => {
                spawn_idle_compact(app, &mut state.active_idle_compact, host, &state.background_tx);
            }

            () = sleep_until_optional(deadlines.today_rollover), if deadlines.today_rollover.is_some() => {
                handle_today_cost_rollover(app, &mut state);
            }
        }
    }

    finalize_run_loop(app, host);
    Ok(())
}

fn init_loop_state<B: Backend, H: RunnerHost<B>>(
    terminal: &Terminal<B>,
    app: &mut App,
    host: &mut H,
) -> Result<LoopState>
where
    B::Error: Send + Sync + 'static,
{
    let size = terminal.size()?;
    let mut state = LoopState::new((size.width, size.height), app, host);
    state.daemon_event_rx = host.take_daemon_event_rx();
    Ok(state)
}

struct LoopDeadlines {
    statusline_debounce: Option<tokio::time::Instant>,
    prompt_suggest_debounce: Option<tokio::time::Instant>,
    notice: Option<(tokio::time::Instant, std::time::Instant)>,
    idle_compact: Option<tokio::time::Instant>,
    today_rollover: Option<tokio::time::Instant>,
}

fn next_loop_deadlines<B: Backend, H: RunnerHost<B>>(
    app: &App,
    state: &LoopState,
    host: &H,
) -> LoopDeadlines {
    LoopDeadlines {
        statusline_debounce: state.refresher.debounce_deadline(),
        prompt_suggest_debounce: state.prompt_suggest.debounce_deadline(),
        notice: notice_expiry_deadline(app),
        idle_compact: idle_compaction_deadline(app, state, host),
        today_rollover: today_rollover_deadline(app, &state.today_cost),
    }
}

fn apply_plugin_hint(app: &mut App, plugin_name: &str, hint: &ox_core::plugin::PluginHint) {
    if let Err(reason) = app.push_plugin_hint(plugin_name, hint) {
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

fn apply_plugin_ui_request(app: &mut App, req: PendingPluginUiRequest) {
    match req {
        PendingPluginUiRequest::Select { params, reply_tx } => {
            app.open_host_select(params, reply_tx);
        }
        PendingPluginUiRequest::ListCommands { reply_tx } => {
            app.handle_host_list_commands(reply_tx);
        }
    }
}

fn finalize_run_loop<B: Backend, H: RunnerHost<B>>(app: &mut App, host: &H) {
    if !host.is_daemon_mode() {
        app.cancel_pending_permissions();
    }
    app.cancel_pending_host_select();
    app.clear_permission_cache();
}

#[cfg(test)]
mod tests;
