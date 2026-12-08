use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;

use super::render;
use crate::app::App;
use crate::test_support::{buffer_snapshot, buffer_text, ctrl, key, row_text, shift, type_text};

mod fullscreen;
mod layout;
mod mouse;
mod narrow;
mod overlays;
mod transcript;

fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

fn render_to_string(app: &App, width: u16, height: u16) -> String {
    let (screen, _) = render_with_cursor(app, width, height);
    screen
}

fn render_with_cursor(app: &App, width: u16, height: u16) -> (String, Position) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    let cursor = terminal.get_cursor_position().expect("cursor position");
    let out = buffer_text(terminal.backend().buffer());
    (out, cursor)
}

fn render_snapshot(app: &App, width: u16, height: u16) -> String {
    let (screen, _) = render_snapshot_with_cursor(app, width, height);
    screen
}

fn render_snapshot_with_cursor(app: &App, width: u16, height: u16) -> (String, Position) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    let cursor = terminal.get_cursor_position().expect("cursor position");
    let out = buffer_snapshot(terminal.backend().buffer());
    (out, cursor)
}
