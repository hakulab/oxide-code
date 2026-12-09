//! Test backend wrapper that tracks Ratatui cursor visibility and position for SVG snapshots.

use std::convert::Infallible;

use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Size};

/// Wraps [`TestBackend`] while recording Ratatui's cursor visibility and position.
pub struct CursorTrackingBackend {
    inner: TestBackend,
    visible: bool,
    pos: Position,
}

impl CursorTrackingBackend {
    /// Creates a tracking backend with the given terminal dimensions.
    #[must_use]
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            visible: false,
            pos: Position::ORIGIN,
        }
    }

    /// Returns the underlying rendered cell buffer.
    #[must_use]
    pub fn buffer(&self) -> &Buffer {
        self.inner.buffer()
    }

    /// Returns the cursor `(col, row)` when Ratatui left the cursor visible on the last frame.
    #[must_use]
    pub fn visible_cursor(&self) -> Option<(u16, u16)> {
        self.visible.then_some((self.pos.x, self.pos.y))
    }
}

impl Backend for CursorTrackingBackend {
    type Error = Infallible;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.visible = false;
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.visible = true;
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        let pos = position.into();
        self.pos = pos;
        self.inner.set_cursor_position(pos)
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
        self.inner.flush()
    }
}
