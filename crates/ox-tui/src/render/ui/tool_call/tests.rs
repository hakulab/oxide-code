use ox_core::tools::{DisplayBlock, DisplayField, ToolDisplay};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr as _;

use super::{
    HeaderParts, ToolCallCtx, ToolCallView, build_header_line, digit_width, fallback_args_summary,
    render_tool_call,
};
use crate::app::ToolCallStatus;
use crate::style::config::{
    TuiConfigPatch, TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config,
};
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::line_text;

fn line_width(line: &Line<'_>) -> usize {
    line_text(line).width()
}

#[test]
fn header_width_never_exceeds_inner_width_across_0_to_80_including_cjk_and_emoji() {
    let theme = Theme::default();
    let cases = [
        (
            "read_file",
            Some("crates/ox-tui/src/render/ui/tool_call.rs"),
            Some("42 lines"),
        ),
        ("inspect", Some("文档/日本語/ファイル名.rs"), Some("+12 -3")),
        ("deploy", Some("🚀 production/cluster-east-1"), Some("ok")),
        (
            "run",
            Some("very long summary that exceeds every narrow viewport budget"),
            Some("a very long preview string that also exceeds narrow viewport widths"),
        ),
        ("ping", None, Some("pong")),
        ("scan", Some("src/main.rs"), None),
        ("noop", None, None),
    ];

    for ascii in [false, true] {
        let marker = if ascii { ">" } else { "▸" };
        let icon = if ascii { "+" } else { "✓" };
        for &(name, summary, preview) in &cases {
            for width in 0..=80 {
                let line = build_header_line(
                    HeaderParts {
                        marker,
                        icon,
                        name,
                        header_style: theme.tool.ok,
                        summary,
                        preview: preview.map(|p| (p, theme.chrome.muted)),
                    },
                    &theme,
                    width,
                    ascii,
                );
                let w = line_width(&line);
                assert!(
                    w <= width,
                    "width overflow for width={width} ascii={ascii} name={name}: got {w} ({:?})",
                    line_text(&line)
                );
                if ascii
                    && name.is_ascii()
                    && summary.is_none_or(str::is_ascii)
                    && preview.is_none_or(str::is_ascii)
                {
                    assert!(
                        line_text(&line).is_ascii(),
                        "ASCII mode emitted non-ASCII for width={width}"
                    );
                }
            }
        }
    }
}

#[test]
fn header_keeps_short_preview_intact_while_truncating_long_summary() {
    let theme = Theme::default();
    let line = build_header_line(
        HeaderParts {
            marker: "▸",
            icon: "✓",
            name: "patch",
            header_style: theme.tool.ok,
            summary: Some("crates/ox-tui/src/render/ui/very_long_module_name_here.rs"),
            preview: Some(("+4 -2", theme.chrome.muted)),
        },
        &theme,
        40,
        false,
    );
    let text = line_text(&line);
    assert!(text.width() <= 40, "line too wide: {text:?}");
    assert!(
        text.ends_with("  +4 -2"),
        "short preview should remain intact: {text:?}"
    );
    assert!(
        text.contains('…'),
        "long summary should be truncated with ellipsis: {text:?}"
    );
}

#[test]
fn fallback_args_summary_covers_json_and_raw_variants() {
    assert_eq!(fallback_args_summary(""), None);
    assert_eq!(fallback_args_summary("   "), None);
    assert_eq!(fallback_args_summary("{}"), None);
    assert_eq!(fallback_args_summary(" { } "), None);

    assert_eq!(
        fallback_args_summary(r#"{"path":"src/lib.rs"}"#).as_deref(),
        Some("path=src/lib.rs")
    );
    assert_eq!(
        fallback_args_summary(r#"{"a":"","b":"hello world","c":[1,2],"d":{"x":1}}"#).as_deref(),
        Some(r#"a="" b="hello world" c=[2]"#)
    );
    assert_eq!(
        fallback_args_summary(r#"{"flag":true,"n":7,"obj":{"k":1,"m":2}}"#).as_deref(),
        Some("flag=true n=7 obj={2}")
    );
    assert_eq!(
        fallback_args_summary(r#"{"empty":null}"#).as_deref(),
        Some("empty=null")
    );
    assert_eq!(
        fallback_args_summary("[1, 2, 3]").as_deref(),
        Some("[1, 2, 3]")
    );
    assert_eq!(
        fallback_args_summary("raw\n  arg\tvalue").as_deref(),
        Some("raw arg value")
    );
}

#[test]
fn metadata_only_display_and_empty_blocks_fall_back_when_expanded() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 60,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 60,
        ascii: false,
    };

    // Metadata-only display on Ok falls back to raw output.
    let display = ToolDisplay::default().with_summary("Cargo.toml");
    let status = ToolCallStatus::Ok("package = \"ox\"".into());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "inspect",
            arguments: r#"{"path":"Cargo.toml"}"#,
            summary: None,
            status: &status,
            display: Some(&display),
        },
        ctx,
    );
    assert!(
        out.len() > 1,
        "expanded metadata-only display should not be blank"
    );
    assert!(line_text(&out[1]).contains("out: package = \"ox\""));

    // Display with only an empty block on Error falls back to raw error.
    let empty_block_display = ToolDisplay::default().with_block(DisplayBlock::Text {
        title: None,
        content: String::new(),
        is_error: false,
        truncated: false,
    });
    let err_status = ToolCallStatus::Error("permission denied".into());
    let mut err_out = Vec::new();
    render_tool_call(
        &mut err_out,
        ToolCallView {
            name: "exec",
            arguments: "",
            summary: None,
            status: &err_status,
            display: Some(&empty_block_display),
        },
        ctx,
    );
    assert!(line_text(&err_out[1]).contains("err: permission denied"));

    // Metadata-only display on Running falls back to structured args.
    let running_status = ToolCallStatus::Running;
    let mut run_out = Vec::new();
    render_tool_call(
        &mut run_out,
        ToolCallView {
            name: "fetch",
            arguments: r#"{"url":"https://example.com"}"#,
            summary: None,
            status: &running_status,
            display: Some(&display),
        },
        ctx,
    );
    assert!(line_text(&run_out[1]).contains("url: https://example.com"));
}

#[test]
fn whitespace_only_markdown_block_is_treated_as_empty() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 60,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 60,
        ascii: false,
    };

    // Alone: triggers metadata-only fallback instead of emitting a blank body.
    let solo = ToolDisplay::default().with_block(DisplayBlock::Markdown {
        title: None,
        content: "   \n\t  \n".into(),
        truncated: false,
    });
    let status = ToolCallStatus::Ok("fallback line".into());
    let mut solo_out = Vec::new();
    render_tool_call(
        &mut solo_out,
        ToolCallView {
            name: "render",
            arguments: "",
            summary: None,
            status: &status,
            display: Some(&solo),
        },
        ctx,
    );
    assert_eq!(solo_out.len(), 2);
    assert_eq!(line_text(&solo_out[1]), "  │ out: fallback line");

    // Followed by a real block: emits no stray separator gutter before the real block.
    let paired = ToolDisplay::default()
        .with_block(DisplayBlock::Markdown {
            title: None,
            content: "   \n ".into(),
            truncated: false,
        })
        .with_block(DisplayBlock::Text {
            title: None,
            content: "real body".into(),
            is_error: false,
            truncated: false,
        });
    let mut paired_out = Vec::new();
    render_tool_call(
        &mut paired_out,
        ToolCallView {
            name: "render",
            arguments: "",
            summary: None,
            status: &status,
            display: Some(&paired),
        },
        ctx,
    );
    assert_eq!(paired_out.len(), 2);
    assert_eq!(line_text(&paired_out[1]), "  │ real body");
}

#[test]
fn fallback_output_strips_trailing_newline_and_crlf() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 60,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 60,
        ascii: false,
    };

    let status = ToolCallStatus::Ok("first line\r\nsecond line\r\n".into());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "exec",
            arguments: "",
            summary: None,
            status: &status,
            display: None,
        },
        ctx,
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts.len(), 3, "no spurious trailing gutter row: {texts:?}");
    assert_eq!(texts[1], "  │ out: first line");
    assert_eq!(texts[2], "  │ second line");
    assert!(texts.iter().all(|t| !t.contains('\r')));
}

#[test]
fn code_block_line_numbers_align_across_digit_width_transitions() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 60,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 60,
        ascii: false,
    };

    assert_eq!(digit_width(0), 1);
    assert_eq!(digit_width(9), 1);
    assert_eq!(digit_width(10), 2);
    assert_eq!(digit_width(99), 2);
    assert_eq!(digit_width(100), 3);

    let display = ToolDisplay::default().with_block(DisplayBlock::Code {
        lang: Some("rs".into()),
        title: None,
        start_line: Some(9),
        content: "let a = 1;\nlet b = 2;".into(),
        truncated: false,
    });
    let status = ToolCallStatus::Ok(String::new());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "view",
            arguments: "",
            summary: Some("src/lib.rs"),
            status: &status,
            display: Some(&display),
        },
        ctx,
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts[1], "  │ rs");
    assert_eq!(texts[2], "  │  9 let a = 1;");
    assert_eq!(texts[3], "  │ 10 let b = 2;");
}

#[test]
fn fields_block_handles_empty_and_overlong_keys_safely() {
    let theme = Theme::default();
    let preset = load_builtin_tui_preset("ascii").expect("ascii preset exists");
    let cfg = resolve_tui_config(None, Some(&preset), &TuiConfigPatch::default());
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 40,
            theme: &theme,
            expanded: true,
        },
        glyphs: &cfg.glyphs,
        running_glyph: "*",
        inner_width: 40,
        ascii: true,
    };

    let display = ToolDisplay::default().with_block(DisplayBlock::Fields {
        title: Some("metadata".into()),
        fields: vec![
            DisplayField {
                key: "short".into(),
                value: "v1".into(),
            },
            DisplayField {
                key: "this_is_a_very_long_key_exceeding_twenty_four_columns".into(),
                value: "v2".into(),
            },
        ],
    });
    let status = ToolCallStatus::Ok(String::new());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "meta",
            arguments: "",
            summary: None,
            status: &status,
            display: Some(&display),
        },
        ctx,
    );
    for line in &out {
        let text = line_text(line);
        assert!(text.is_ascii(), "expected ASCII output: {text:?}");
        assert!(text.width() <= 40, "line exceeded width 40: {text:?}");
    }
}
