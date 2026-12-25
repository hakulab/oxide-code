mod blocks;
mod errors;
mod header;
mod summary;

use std::time::{Duration, Instant};

use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_protocol::tui::TranscriptViewMode;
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
                transcript_view: if expanded {
                    TranscriptViewMode::Expanded
                } else {
                    TranscriptViewMode::Normal
                },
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

#[test]
fn collapsed_fast_path_handles_oversized_arguments_and_large_output() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded: false,
            transcript_view: TranscriptViewMode::Normal,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 80,
        ascii: false,
        now: Instant::now(),
    };

    let huge_args = format!(
        r#"{{"payload":"{}"}}"#,
        "x".repeat(ox_protocol::display::MAX_DISPLAY_BYTES + 256)
    );
    let huge_output: String = (1..=500)
        .map(|i| format!("row-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let ok_status = ToolCallStatus::Ok(huge_output);
    let mut ok_out = Vec::new();
    let action = render_tool_call(
        &mut ok_out,
        ToolCallView {
            name: "dump",
            arguments: &huge_args,
            summary: None,
            status: &ok_status,
            display: None,
            started_at: None,
            duration: Some(Duration::from_millis(2_300)),
        },
        ctx,
    );

    assert_eq!(action, None);
    assert_eq!(ok_out.len(), 1);
    let header = line_text(&ok_out[0]);
    assert!(header.contains("dump"), "header={header:?}");
    assert!(header.contains("500 lines"), "header={header:?}");
    assert!(header.contains("2.3s"), "header={header:?}");
    assert!(header.width() <= 80, "header width overflow: {header:?}");
}

#[test]
fn collapsed_fast_path_extracts_error_excerpt_and_suppresses_badge_duplicate() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded: false,
            transcript_view: TranscriptViewMode::Normal,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 80,
        ascii: false,
        now: Instant::now(),
    };

    let err_display = ToolDisplay {
        summary: Some("src/app.rs".into()),
        preview: Some("compile failed".into()),
        blocks: vec![
            DisplayBlock::Code {
                lang: Some("rs".into()),
                title: None,
                start_line: None,
                content: "let x = 1;".into(),
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Text {
                title: None,
                content: "\n  error[E0308]: mismatched types\nhelp: try casting".into(),
                is_error: true,
                truncated: false,
                omitted_lines: None,
            },
        ],
    };
    let err_status = ToolCallStatus::Error("raw fallback error".into());
    let mut err_out = Vec::new();
    _ = render_tool_call(
        &mut err_out,
        ToolCallView {
            name: "check",
            arguments: "",
            summary: None,
            status: &err_status,
            display: Some(&err_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(err_out.len(), 2);
    assert!(
        line_text(&err_out[1]).contains("error[E0308]: mismatched types"),
        "expected is_error text block excerpt: {:?}",
        line_text(&err_out[1])
    );

    let dup_display = ToolDisplay {
        summary: None,
        preview: Some("permission denied".into()),
        blocks: Vec::new(),
    };
    let dup_status = ToolCallStatus::Error("Permission Denied".into());
    let mut dup_out = Vec::new();
    _ = render_tool_call(
        &mut dup_out,
        ToolCallView {
            name: "write",
            arguments: "",
            summary: None,
            status: &dup_status,
            display: Some(&dup_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(dup_out.len(), 1);
}
