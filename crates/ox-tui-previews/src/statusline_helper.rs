//! In-process `ox-plugin-statusline` helpers for deterministic TUI preview scenes.

use std::collections::BTreeMap;

use ox_plugin_statusline::git::GitInfo;
use ox_plugin_statusline::protocol::parse_statusline_config;
use ox_plugin_statusline::render::{RenderEnv, render_statusline_output};
use ox_tui::App;
use ox_tui::preview_support::{StatusLineInput, parse_ansi_lines, statusline_slot_width};
use ratatui::text::Line;

pub fn populate_statusline(app: &mut App, width: u16) {
    let git = GitInfo {
        branch: "main".to_owned(),
        ..GitInfo::default()
    };
    populate_statusline_with_git(app, width, Some(&git));
}

pub fn populate_statusline_with_git(app: &mut App, width: u16, git_info: Option<&GitInfo>) {
    let input = app.statusline_input(statusline_slot_width(app, width));
    let lines = render_statusline_lines(&input, git_info);
    app.set_statusline_lines(lines);
}

pub fn render_statusline_lines(
    input: &StatusLineInput,
    git_info: Option<&GitInfo>,
) -> Vec<Line<'static>> {
    let config = parse_statusline_config(input).expect("valid statusline config");
    let output = render_statusline_output(
        &config,
        input,
        &BTreeMap::new(),
        RenderEnv {
            git_info,
            ..RenderEnv::default()
        },
    );
    parse_ansi_lines(output.lines)
}
