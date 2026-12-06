use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;

use super::render;
use crate::app::App;

mod fullscreen;
mod layout;
mod mouse;
mod narrow;
mod overlays;
mod transcript;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

fn row_string(buf: &Buffer, row: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, row)].symbol())
        .collect()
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
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    (out, cursor)
}
