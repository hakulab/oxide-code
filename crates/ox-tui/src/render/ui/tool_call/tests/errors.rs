use std::time::Instant;

use indoc::indoc;
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use unicode_width::UnicodeWidthStr as _;

use super::super::{ToolCallCtx, ToolCallView, render_tool_call};
use super::{default_call, render_lines_at};
use crate::app::ToolCallStatus;
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::line_text;

#[test]
fn collapsed_error_excerpt_aligns_under_icon_col_in_unicode_and_ascii() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let status = ToolCallStatus::Error(
        concat!("\x1b[31m", "permission denied", "\x1b[0m\nsecond line").into(),
    );

    for (ascii, expected_prefix) in [(false, "  └ "), (true, "  `- ")] {
        let mut out = Vec::new();
        render_tool_call(
            &mut out,
            ToolCallView {
                name: "bash",
                arguments: "",
                summary: Some("cat /root/secret"),
                status: &status,
                display: Some(&ToolDisplay::default().with_preview("exit 1")),
                started_at: None,
                duration: None,
            },
            ToolCallCtx {
                render: RenderCtx {
                    width: 60,
                    theme: &theme,
                    expanded: false,
                },
                glyphs: &glyphs,
                running_glyph: "*",
                inner_width: 60,
                ascii,
                now: Instant::now(),
            },
        );
        assert_eq!(out.len(), 2);
        let excerpt = line_text(&out[1]);
        assert_eq!(excerpt, format!("{expected_prefix}permission denied"));
        assert_eq!(out[1].spans[1].style, theme.tool.error);
    }
}

#[test]
fn collapsed_error_excerpt_prefers_error_block_and_suppresses_badge_duplicates() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded: false,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 80,
        ascii: false,
        now: Instant::now(),
    };

    let bash_status = ToolCallStatus::Error(
        indoc! {"
            stderr:
            fatal: not a git repo
            [exit status: 128]
        "}
        .into(),
    );
    let bash_display = ToolDisplay::default()
        .with_summary("git status")
        .with_preview("exit 128")
        .with_block(DisplayBlock::Code {
            lang: Some("rs".into()),
            title: None,
            start_line: None,
            content: "let x = 1;".into(),
            truncated: false,
            omitted_lines: None,
        })
        .with_block(DisplayBlock::Text {
            title: None,
            content: indoc! {"

                  fatal: not a git repo
                help: initialize with git init"
            }
            .into(),
            is_error: true,
            truncated: false,
            omitted_lines: None,
        });
    let mut bash_out = Vec::new();
    render_tool_call(
        &mut bash_out,
        ToolCallView {
            name: "bash",
            arguments: "",
            summary: None,
            status: &bash_status,
            display: Some(&bash_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(line_text(&bash_out[0]), "▸ ✗ bash git status  exit 128");
    assert_eq!(line_text(&bash_out[1]), "  └ fatal: not a git repo");

    let mcp_status = ToolCallStatus::Error("timeout".into());
    let mcp_display = ToolDisplay::default().with_preview("error");
    let mut mcp_out = Vec::new();
    render_tool_call(
        &mut mcp_out,
        ToolCallView {
            name: "mcp",
            arguments: "",
            summary: Some("query"),
            status: &mcp_status,
            display: Some(&mcp_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(line_text(&mcp_out[0]), "▸ ✗ mcp query");
    assert_eq!(line_text(&mcp_out[1]), "  └ timeout");

    let dup_display = ToolDisplay::default().with_preview("Timeout");
    let mut dup_out = Vec::new();
    render_tool_call(
        &mut dup_out,
        ToolCallView {
            name: "mcp",
            arguments: "",
            summary: Some("query"),
            status: &mcp_status,
            display: Some(&dup_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(
        dup_out.len(),
        1,
        "duplicate collapsed error excerpt must be suppressed"
    );
    assert_eq!(line_text(&dup_out[0]), "▸ ✗ mcp query  Timeout");
}

#[test]
fn collapsed_summary_only_error_display_overrides_header_and_renders_excerpt() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded: false,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 80,
        ascii: false,
        now: Instant::now(),
    };
    let status = ToolCallStatus::Error("I/O error: missing/dir: No such file or directory".into());
    let display = ToolDisplay::default().with_summary("needle in missing/dir");
    let mut out = Vec::new();

    render_tool_call(
        &mut out,
        ToolCallView {
            name: "grep",
            arguments: r#"{"pattern":"needle","path":"missing/dir"}"#,
            summary: Some("needle"),
            status: &status,
            display: Some(&display),
            started_at: None,
            duration: None,
        },
        ctx,
    );

    assert_eq!(out.len(), 2);
    assert_eq!(line_text(&out[0]), "▸ ✗ grep needle in missing/dir");
    assert_eq!(
        line_text(&out[1]),
        "  └ I/O error: missing/dir: No such file or directory"
    );
    assert_eq!(out[1].spans[1].style, theme.tool.error);
}

#[test]
fn collapsed_error_excerpt_uses_full_viewport_width_without_120_char_ceiling() {
    let filler = "x".repeat(125);
    let long_err = format!("upstream request failed: {filler} [tail-marker]");
    assert!(long_err.len() > 150);
    let status = ToolCallStatus::Error(long_err.clone());
    let call = ToolCallView {
        summary: Some("https://example.com"),
        ..default_call("fetch", "", &status)
    };

    let wide_lines = render_lines_at(call, 180, false, false, Instant::now());
    assert_eq!(wide_lines.len(), 2);
    assert_eq!(wide_lines[1], format!("  └ {long_err}"));
    assert!(wide_lines[1].width() <= 180);

    for (ascii, suffix) in [(false, "…"), (true, "...")] {
        let narrow_lines = render_lines_at(call, 80, false, ascii, Instant::now());
        assert_eq!(narrow_lines.len(), 2);
        let narrow_excerpt = &narrow_lines[1];
        assert_eq!(narrow_excerpt.width(), 80);
        assert!(
            narrow_excerpt.ends_with(suffix),
            "expected truncation suffix {suffix:?} in {narrow_excerpt:?}"
        );
    }
}

#[test]
fn collapsed_error_covers_markdown_fallback_and_tiny_width() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 60,
            theme: &theme,
            expanded: false,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 60,
        ascii: false,
        now: Instant::now(),
    };
    let err = ToolCallStatus::Error("raw failure".into());

    let md_err_display = ToolDisplay {
        summary: None,
        preview: None,
        blocks: vec![DisplayBlock::Markdown {
            title: None,
            content: "markdown error detail".into(),
            truncated: false,
            omitted_lines: None,
        }],
    };
    let mut md_err_out = Vec::new();
    render_tool_call(
        &mut md_err_out,
        ToolCallView {
            name: "check",
            arguments: "",
            summary: None,
            status: &err,
            display: Some(&md_err_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert!(line_text(&md_err_out[1]).contains("markdown error detail"));

    let tiny_ctx = ToolCallCtx {
        render: RenderCtx {
            width: 4,
            theme: &theme,
            expanded: false,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 4,
        ascii: false,
        now: Instant::now(),
    };
    let mut tiny_out = Vec::new();
    render_tool_call(
        &mut tiny_out,
        ToolCallView {
            name: "check",
            arguments: "",
            summary: None,
            status: &err,
            display: Some(&md_err_display),
            started_at: None,
            duration: None,
        },
        tiny_ctx,
    );
    assert_eq!(tiny_out.len(), 1);
}
