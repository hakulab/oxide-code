use std::io;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, KeyEvent, KeyEventKind, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::app::{App, AppAction, FullscreenMode};
use crate::runner::actions::{handle_app_action, spawn_diff_refresh, spawn_recap};
use crate::runner::{
    BackgroundEvent, LoopContext, LoopControl, LoopState, RunnerHost, SignalEvent,
    SyncOutputBackend, draw_synchronized,
};

const PLUGIN_VIEW_RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);

pub(in crate::runner) fn handle_signal_event<B: Backend, H: RunnerHost<B>>(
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

pub(in crate::runner) async fn handle_terminal_select<B, H>(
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

pub(in crate::runner) fn maybe_spawn_diff_refresh(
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
