mod diff_pane;
mod fullscreen;
mod layout;
mod mouse;
mod narrow;
mod overlays;
mod plugin_view;
mod side_chat;
mod tool_call;
mod transcript;
mod welcome;

use std::fmt::Display;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Position;
use ratatui::style::{Color, Style};

use super::render;
use crate::app::App;
use crate::test_support::{
    buffer_snapshot, buffer_text, ctrl, key, row_text, shift, test_app, test_app_with_sessions,
    type_text,
};

fn render_frame(app: &App, width: u16, height: u16) -> (Buffer, Position) {
    let (buf, cursor) = render_frame_with_visible_cursor(app, width, height);
    (buf, cursor.expect("expected visible cursor"))
}

fn render_frame_with_visible_cursor(
    app: &App,
    width: u16,
    height: u16,
) -> (Buffer, Option<Position>) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    let cursor = terminal
        .backend()
        .cursor_visible()
        .then(|| terminal.backend().cursor_position());
    (terminal.backend().buffer().clone(), cursor)
}

fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
    render_frame_with_visible_cursor(app, width, height).0
}

fn render_to_string(app: &App, width: u16, height: u16) -> String {
    buffer_text(&render_buffer(app, width, height))
}

fn render_with_cursor(app: &App, width: u16, height: u16) -> (String, Position) {
    let (buf, cursor) = render_frame(app, width, height);
    (buffer_text(&buf), cursor)
}

fn render_snapshot(app: &App, width: u16, height: u16) -> String {
    buffer_snapshot(&render_buffer(app, width, height))
}

fn render_snapshot_with_cursor(app: &App, width: u16, height: u16) -> (String, Position) {
    let (buf, cursor) = render_frame(app, width, height);
    (buffer_snapshot(&buf), cursor)
}

fn render_snapshot_matrix<L: Display>(sections: impl IntoIterator<Item = (L, String)>) -> String {
    sections
        .into_iter()
        .map(|(label, screen)| format!("=== {label} ===\n{screen}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn rounded_box_bounds(buf: &Buffer, label: &str) -> (u16, u16) {
    let top_y = (0..buf.area.height)
        .find(|&y| row_text(buf, y).starts_with('╭'))
        .unwrap_or_else(|| panic!("{label}: expected rounded box top border"));
    let bottom_y = (0..buf.area.height)
        .rfind(|&y| row_text(buf, y).starts_with('╰'))
        .unwrap_or_else(|| panic!("{label}: expected rounded box bottom border"));
    (top_y, bottom_y)
}

fn assert_cell_style(cell: &Cell, expected: Style, case: &str, label: &str) {
    assert_eq!(
        cell.fg,
        expected.fg.unwrap_or(Color::Reset),
        "{case}: {label} fg"
    );
    assert_eq!(
        cell.bg,
        expected.bg.unwrap_or(Color::Reset),
        "{case}: {label} bg"
    );
    assert_eq!(
        cell.modifier, expected.add_modifier,
        "{case}: {label} modifier"
    );
}
