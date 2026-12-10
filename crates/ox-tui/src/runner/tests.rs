use std::io;
use std::time::Duration;

use crossterm::event::Event;
use futures_util::{Stream, stream};
use ox_core::agent::{AgentEventStream, CancellationToken, SteeringReceiver};
use ox_core::compaction::CompactionError;
use ox_core::message::Message;
use ratatui::Terminal;
use ratatui::backend::{Backend, TestBackend};
use tokio::sync::mpsc;

use super::{CompactFuture, EditorOutcome, LoopHandlers, SyncOutputBackend};
use crate::app::App;
use crate::test_support::{buffer_text, ctrl};

macro_rules! delegate_test_backend_methods {
    () => {
        type Error = std::io::Error;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.inner.draw(content).map_err(|e| match e {})
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.hide_cursor().map_err(|e| match e {})
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.show_cursor().map_err(|e| match e {})
        }

        fn get_cursor_position(&mut self) -> Result<ratatui::layout::Position, Self::Error> {
            self.inner.get_cursor_position().map_err(|e| match e {})
        }

        fn set_cursor_position<Pos: Into<ratatui::layout::Position>>(
            &mut self,
            position: Pos,
        ) -> Result<(), Self::Error> {
            self.inner
                .set_cursor_position(position)
                .map_err(|e| match e {})
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            self.inner.clear().map_err(|e| match e {})
        }

        fn clear_region(
            &mut self,
            clear_type: ratatui::backend::ClearType,
        ) -> Result<(), Self::Error> {
            self.inner.clear_region(clear_type).map_err(|e| match e {})
        }

        fn size(&self) -> Result<ratatui::layout::Size, Self::Error> {
            self.inner.size().map_err(|e| match e {})
        }

        fn window_size(&mut self) -> Result<ratatui::backend::WindowSize, Self::Error> {
            self.inner.window_size().map_err(|e| match e {})
        }
    };
}

mod commands;
mod loop_events;
mod sessions;

const RUN_LOOP_TEST_TIMEOUT: Duration = Duration::from_secs(5);

type BoxedStartTurn<'a> =
    Box<dyn FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream + 'a>;
type NoopRewind = fn(usize, &[Message]) -> Result<(), String>;
type NoopEditor<B> = fn(&mut Terminal<B>, &str) -> anyhow::Result<EditorOutcome>;
type BoxedFork<'a> =
    Box<dyn FnMut(Option<usize>) -> anyhow::Result<Option<(String, Option<Vec<Message>>)>> + 'a>;
type NoopSwitch = fn(&str) -> anyhow::Result<Vec<Message>>;
type NoopCompact = fn(Option<String>, Vec<Message>) -> CompactFuture<'static>;
type BoxedTerminalHook<'a, B> = Box<dyn FnMut(&mut Terminal<B>) -> anyhow::Result<()> + 'a>;
type NoopLoopHandlers<'a, B> = LoopHandlers<
    BoxedStartTurn<'a>,
    NoopRewind,
    NoopEditor<B>,
    BoxedFork<'a>,
    NoopSwitch,
    NoopCompact,
    BoxedTerminalHook<'a, B>,
    BoxedTerminalHook<'a, B>,
>;

fn noop_loop_handlers<'a, B: SyncOutputBackend>() -> NoopLoopHandlers<'a, B> {
    LoopHandlers {
        start_turn: Box::new(|_, _, _| Box::pin(stream::empty())),
        on_rewind: |_, _| Ok(()),
        open_editor: |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        fork_session: Box::new(|_| Ok(None)),
        switch_session: |_| anyhow::bail!("no session store configured"),
        on_compact: |_, _| Box::pin(async { Err(CompactionError::NothingToCompact) }),
        on_suspend: Box::new(|_| Ok(())),
        on_resume: Box::new(|_| Ok(())),
    }
}

async fn run_test_loop<B, S, F, R, E>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    start_turn: F,
    on_rewind: R,
    open_editor: E,
) -> anyhow::Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    F: FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream,
    R: FnMut(usize, &[Message]) -> Result<(), String>,
    E: FnMut(&mut Terminal<B>, &str) -> anyhow::Result<EditorOutcome>,
{
    let mut signals = stream::pending();
    super::run_loop(
        terminal,
        app,
        events,
        &mut signals,
        LoopHandlers {
            start_turn,
            on_rewind,
            open_editor,
            fork_session: |_| Ok(None),
            switch_session: |_: &str| anyhow::bail!("no session store configured"),
            on_compact: |_, _| -> CompactFuture<'_> {
                Box::pin(async { Err(CompactionError::NothingToCompact) })
            },
            on_suspend: |_: &mut Terminal<B>| Ok(()),
            on_resume: |_: &mut Terminal<B>| Ok(()),
        },
    )
    .await
}

async fn run_loop_with_noop_handlers<B, S>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
) -> anyhow::Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
{
    let mut signals = stream::pending();
    super::run_loop(
        terminal,
        app,
        events,
        &mut signals,
        noop_loop_handlers::<B>(),
    )
    .await
}

/// [`TestBackend`] wrapper that sends two `Ctrl+C` presses (or closes the event stream) once the
/// rendered buffer satisfies `predicate`.
struct QuitOnRenderBackend<P> {
    inner: TestBackend,
    predicate: P,
    quit_tx: Option<mpsc::UnboundedSender<io::Result<Event>>>,
    send_ctrl_c: bool,
    draw_count: usize,
}

impl<P: Fn(&str) -> bool> QuitOnRenderBackend<P> {
    fn new(
        width: u16,
        height: u16,
        quit_tx: mpsc::UnboundedSender<io::Result<Event>>,
        predicate: P,
    ) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            predicate,
            quit_tx: Some(quit_tx),
            send_ctrl_c: true,
            draw_count: 0,
        }
    }

    fn close_on_render(
        width: u16,
        height: u16,
        quit_tx: mpsc::UnboundedSender<io::Result<Event>>,
        predicate: P,
    ) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            predicate,
            quit_tx: Some(quit_tx),
            send_ctrl_c: false,
            draw_count: 0,
        }
    }
}

impl<P: Fn(&str) -> bool> Backend for QuitOnRenderBackend<P> {
    delegate_test_backend_methods!();

    fn flush(&mut self) -> Result<(), Self::Error> {
        let Ok(()) = self.inner.flush();
        self.draw_count += 1;
        if self.quit_tx.is_some()
            && (self.predicate)(&buffer_text(self.inner.buffer()))
            && let Some(tx) = self.quit_tx.take()
            && self.send_ctrl_c
        {
            _ = tx.send(Ok(Event::Key(ctrl('c'))));
            _ = tx.send(Ok(Event::Key(ctrl('c'))));
        }
        Ok(())
    }
}

impl<P: Fn(&str) -> bool> super::SyncOutputBackend for QuitOnRenderBackend<P> {}

/// [`TestBackend`] wrapper that emits a rendered frame snapshot on every `flush`.
struct SnapshotBackend {
    inner: TestBackend,
    frames_tx: mpsc::UnboundedSender<String>,
}

impl SnapshotBackend {
    fn new(width: u16, height: u16, frames_tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            frames_tx,
        }
    }
}

impl Backend for SnapshotBackend {
    delegate_test_backend_methods!();

    fn flush(&mut self) -> Result<(), Self::Error> {
        let Ok(()) = self.inner.flush();
        _ = self.frames_tx.send(buffer_text(self.inner.buffer()));
        Ok(())
    }
}

impl super::SyncOutputBackend for SnapshotBackend {}
