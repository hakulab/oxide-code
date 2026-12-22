mod blocks;
mod errors;
mod header;
mod summary;

use std::time::Instant;

use ratatui::text::Line;
use unicode_width::UnicodeWidthStr as _;

use super::{ToolCallCtx, ToolCallView, render_tool_call};
use crate::app::ToolCallStatus;
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::line_text;

fn line_width(line: &Line<'_>) -> usize {
    line_text(line).width()
}

fn default_call<'a>(
    name: &'a str,
    arguments: &'a str,
    status: &'a ToolCallStatus,
) -> ToolCallView<'a> {
    ToolCallView {
        name,
        arguments,
        summary: None,
        status,
        display: None,
        started_at: None,
        duration: None,
    }
}

fn render_lines_at(
    call: ToolCallView<'_>,
    width: u16,
    expanded: bool,
    ascii: bool,
    now: Instant,
) -> Vec<String> {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        call,
        ToolCallCtx {
            render: RenderCtx {
                width,
                theme: &theme,
                expanded,
            },
            glyphs: &glyphs,
            running_glyph: if ascii { "*" } else { "⠋" },
            inner_width: width,
            ascii,
            now,
        },
    );
    out.iter().map(line_text).collect()
}
