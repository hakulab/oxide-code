//! In-process `ox-plugin-statusline` helpers for deterministic TUI preview scenes.

use std::collections::BTreeMap;

use ox_plugin_statusline::protocol::parse_statusline_config;
use ox_plugin_statusline::render::render_statusline_line;
use ox_tui::App;
use ox_tui::preview_support::{StatusLineInput, parse_ansi_lines};
use ratatui::text::Line;

pub fn populate_statusline(app: &mut App, width: u16) {
    let input = app.statusline_input(width);
    let lines = render_statusline_lines(&input);
    app.set_statusline_lines(lines);
}

pub fn render_statusline_lines(input: &StatusLineInput) -> Vec<Line<'static>> {
    let config = parse_statusline_config(input).expect("valid statusline config");
    let line = render_statusline_line(&config, input, &BTreeMap::new());
    parse_ansi_lines([line])
}
