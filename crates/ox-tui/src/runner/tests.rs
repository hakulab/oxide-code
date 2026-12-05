use std::io;
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use futures_util::stream;
use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use tokio::sync::mpsc;

use ox_core::client::{
    ClientError, EventStream as WireEventStream, Request, ResponseEvent, StopReason, Usage, Wire,
};

mod commands;
mod loop_events;
mod sessions;

const RUN_LOOP_TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn buffer_text(backend: &TestBackend) -> String {
    let buf = backend.buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// [`TestBackend`] wrapper that sends `Ctrl+C` once the rendered buffer satisfies `predicate`.
struct QuitOnRenderBackend<P> {
    inner: TestBackend,
    predicate: P,
    quit_tx: Option<mpsc::UnboundedSender<io::Result<Event>>>,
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
            draw_count: 0,
        }
    }

    const fn draw_count(&self) -> usize {
        self.draw_count
    }

    fn buffer_text(&self) -> String {
        buffer_text(&self.inner)
    }
}

impl<P: Fn(&str) -> bool> Backend for QuitOnRenderBackend<P> {
    type Error = <TestBackend as Backend>::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<Pos: Into<Position>>(
        &mut self,
        position: Pos,
    ) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()?;
        self.draw_count += 1;
        if self.quit_tx.is_some()
            && (self.predicate)(&self.buffer_text())
            && let Some(tx) = self.quit_tx.take()
        {
            _ = tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))));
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

    fn buffer_text(&self) -> String {
        buffer_text(&self.inner)
    }
}

impl Backend for SnapshotBackend {
    type Error = <TestBackend as Backend>::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<Pos: Into<Position>>(
        &mut self,
        position: Pos,
    ) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()?;
        _ = self.frames_tx.send(self.buffer_text());
        Ok(())
    }
}

impl super::SyncOutputBackend for SnapshotBackend {}

struct StaticWire;

#[async_trait]
impl Wire for StaticWire {
    async fn stream(&self, _req: Request) -> Result<WireEventStream, ClientError> {
        let events = vec![
            Ok(ResponseEvent::TextDelta("pong".into())),
            Ok(ResponseEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            })),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ];
        Ok(Box::pin(stream::iter(events)))
    }
}
