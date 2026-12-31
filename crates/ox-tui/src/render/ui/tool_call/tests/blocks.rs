use std::time::{Duration, Instant};

use indoc::indoc;
use ox_core::test_support::TEST_MODEL;
use ox_protocol::display::{DisplayBlock, DisplayField, ToolDisplay};
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr as _;

use super::super::{
    ToolCallCtx, ToolCallView, clamped_markdown_block, digit_width, render_tool_call,
    render_tool_call_full, render_tool_call_with_action, sanitize_body_line,
};
use super::{default_call, line_width, render_lines_at};
use crate::app::ToolCallStatus;
use crate::strip_ansi_and_controls;
use crate::style::config::{TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config};
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::line_text;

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
        now: Instant::now(),
    };

    let display = ToolDisplay::default().with_summary("Cargo.toml");
    let status = ToolCallStatus::Ok(r#"package = "ox""#.into());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "inspect",
            arguments: r#"{"path":"Cargo.toml"}"#,
            summary: None,
            status: &status,
            display: Some(&display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert!(
        out.len() > 1,
        "expanded metadata-only display should not be blank"
    );
    assert_eq!(line_text(&out[1]), r#"  │ package = "ox""#);

    let empty_block_display = ToolDisplay::default().with_block(DisplayBlock::Text {
        title: None,
        content: String::new(),
        is_error: false,
        truncated: false,
        omitted_lines: None,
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
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(line_text(&err_out[1]), "  │ permission denied");
    assert_eq!(err_out[1].spans[1].style, theme.tool.error);

    let running_status = ToolCallStatus::Running(None);
    let mut run_out = Vec::new();
    render_tool_call(
        &mut run_out,
        ToolCallView {
            name: "fetch",
            arguments: r#"{"a":1,"b":2,"headers":{"accept":"application/json"},"url":"https://example.com/api/v1/items"}"#,
            summary: None,
            status: &running_status,
            display: None,
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert!(
        line_text(&run_out[0]).contains("url=https://example.com/api/v1/items"),
        "identifier key should be prioritized in header: {:?}",
        line_text(&run_out[0])
    );
    assert!(run_out.len() > 2);
    assert!(
        run_out
            .iter()
            .map(line_text)
            .any(|line| line.contains("url    : https://example.com/api/v1/items"))
    );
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
        now: Instant::now(),
    };

    let solo = ToolDisplay::default().with_block(DisplayBlock::Markdown {
        title: None,
        content: "   \n\t  \n".into(),
        truncated: false,
        omitted_lines: None,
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
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(solo_out.len(), 2);
    assert_eq!(line_text(&solo_out[1]), "  │ fallback line");

    let paired = ToolDisplay::default()
        .with_block(DisplayBlock::Markdown {
            title: None,
            content: "   \n ".into(),
            truncated: false,
            omitted_lines: None,
        })
        .with_block(DisplayBlock::Text {
            title: None,
            content: "real body".into(),
            is_error: false,
            truncated: false,
            omitted_lines: None,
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
            started_at: None,
            duration: None,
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
        now: Instant::now(),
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
            started_at: None,
            duration: None,
        },
        ctx,
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts.len(), 3, "no spurious trailing gutter row: {texts:?}");
    assert_eq!(texts[1], "  │ first line");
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
        now: Instant::now(),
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
        omitted_lines: None,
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
            started_at: None,
            duration: None,
        },
        ctx,
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts.len(), 3, "standalone lang-only subheader is omitted");
    assert_eq!(texts[1], "  │  9 │ let a = 1;");
    assert_eq!(texts[2], "  │ 10 │ let b = 2;");
}

#[test]
fn fields_block_handles_empty_and_overlong_keys_safely() {
    let theme = Theme::default();
    let preset = load_builtin_tui_preset("ascii").expect("ascii preset exists");
    let cfg = resolve_tui_config(None, Some(&preset), &toml::Table::new()).expect("resolve ascii");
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
        now: Instant::now(),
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
            started_at: None,
            duration: None,
        },
        ctx,
    );
    for line in &out {
        let text = line_text(line);
        assert!(text.is_ascii(), "expected ASCII output: {text:?}");
        assert!(text.width() <= 40, "line exceeded width 40: {text:?}");
    }
}

fn display_col_of(line: &str, needle: &str) -> usize {
    let byte_idx = line
        .find(needle)
        .unwrap_or_else(|| panic!("expected {needle:?} in {line:?}"));
    line[..byte_idx].width()
}

#[test]
fn expanded_gutter_rail_aligns_directly_under_status_icon_across_presets_and_custom_glyphs() {
    let theme = Theme::default();
    let presets = ["default", "nerd", "ascii"];

    let mut glyph_cases: Vec<(String, TuiGlyphsConfig, bool)> = presets
        .into_iter()
        .map(|name| {
            let preset = load_builtin_tui_preset(name).expect("built-in preset exists");
            let cfg = resolve_tui_config(None, Some(&preset), &toml::Table::new())
                .expect("resolve built-in preset");
            let ascii = cfg.glyphs.is_ascii();
            (name.to_owned(), cfg.glyphs, ascii)
        })
        .collect();

    let wide_ascii = TuiGlyphsConfig {
        tool_expanded: "[-]".into(),
        tool_collapsed: "[+]".into(),
        tool_ok: "+".into(),
        tool_error: "x".into(),
        ..Default::default()
    };
    glyph_cases.push(("custom-wide-ascii".into(), wide_ascii, true));

    let wide_unicode = TuiGlyphsConfig {
        tool_expanded: "▼ ".into(),
        ..Default::default()
    };
    glyph_cases.push(("custom-wide-unicode".into(), wide_unicode, false));

    let empty_marker = TuiGlyphsConfig {
        tool_expanded: String::new(),
        ..Default::default()
    };
    glyph_cases.push(("custom-empty-marker".into(), empty_marker, false));

    let statuses = [
        ("ok", ToolCallStatus::Ok("line 1\nline 2".into())),
        ("error", ToolCallStatus::Error("boom".into())),
        ("running", ToolCallStatus::Running(None)),
    ];

    for (case_name, glyphs, ascii) in &glyph_cases {
        let running_glyph = glyphs.tool_running_frame(0);
        let rail = if *ascii { "|" } else { "│" };
        let ctx = ToolCallCtx {
            render: RenderCtx {
                width: 60,
                theme: &theme,
                expanded: true,
            },
            glyphs,
            running_glyph,
            inner_width: 60,
            ascii: *ascii,
            now: Instant::now(),
        };

        for (status_name, status) in &statuses {
            let icon = match status {
                ToolCallStatus::Ok(_) => glyphs.tool_ok.as_str(),
                ToolCallStatus::Error(_) => glyphs.tool_error.as_str(),
                ToolCallStatus::Running(_) => running_glyph,
            };

            let (arguments, summary) = if matches!(status, ToolCallStatus::Running(_)) {
                (r#"{"args":["--workspace"],"cmd":"cargo test"}"#, None)
            } else {
                (r#"{"cmd":"cargo test"}"#, Some("cargo test"))
            };
            let mut out = Vec::new();
            render_tool_call(
                &mut out,
                ToolCallView {
                    name: "exec",
                    arguments,
                    summary,
                    status,
                    display: None,
                    started_at: None,
                    duration: None,
                },
                ctx,
            );
            assert!(
                out.len() >= 2,
                "{case_name}/{status_name}: expected header + body lines"
            );

            let header = line_text(&out[0]);
            let icon_col = display_col_of(&header, icon);
            assert_eq!(
                icon_col,
                super::super::fold_marker_icon_col(&glyphs.tool_expanded),
                "{case_name}/{status_name}: header={header:?}"
            );

            for (idx, body_line) in out.iter().enumerate().skip(1) {
                let text = line_text(body_line);
                let rail_col = display_col_of(&text, rail);
                assert_eq!(
                    rail_col, icon_col,
                    "{case_name}/{status_name}: line {idx} rail misaligned (header={header:?}, line={text:?})"
                );
            }
        }
    }
}

#[test]
fn expanded_wide_marker_degrades_gracefully_at_tiny_widths() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig {
        tool_expanded: "[-]".into(),
        tool_ok: "+".into(),
        ..Default::default()
    };

    let display = ToolDisplay::default()
        .with_block(DisplayBlock::Code {
            lang: Some("rs".into()),
            title: Some("snippet".into()),
            start_line: Some(1),
            content: "let x = 1;".into(),
            truncated: true,
            omitted_lines: None,
        })
        .with_block(DisplayBlock::Fields {
            title: Some("meta".into()),
            fields: vec![DisplayField {
                key: "path".into(),
                value: "src/lib.rs".into(),
            }],
        });
    let status = ToolCallStatus::Ok("ok".into());

    for width in 0..=12_u16 {
        let ctx = ToolCallCtx {
            render: RenderCtx {
                width,
                theme: &theme,
                expanded: true,
            },
            glyphs: &glyphs,
            running_glyph: "*",
            inner_width: width,
            ascii: true,
            now: Instant::now(),
        };
        let mut out = Vec::new();
        render_tool_call(
            &mut out,
            ToolCallView {
                name: "inspect",
                arguments: r#"{"path":"src/lib.rs"}"#,
                summary: Some("src/lib.rs"),
                status: &status,
                display: Some(&display),
                started_at: None,
                duration: None,
            },
            ctx,
        );
        assert!(
            !out.is_empty(),
            "width={width} should emit at least a header"
        );
        assert!(
            line_width(&out[0]) <= usize::from(width),
            "header overflowed width={width}: {:?}",
            line_text(&out[0])
        );
    }
}

#[test]
fn diff_block_parses_hunks_highlights_per_hunk_and_separates_multiple_hunks() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 72,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 72,
        ascii: false,
        now: Instant::now(),
    };

    let diff = indoc! {"
        --- a/src/lib.rs
        +++ b/src/lib.rs
        @@ -9,3 +9,3 @@
         fn first() {
        -    let a = 1;
        +    let a = 2;
         }
        @@ -40,2 +40,3 @@
         fn second() {
        +    let b = 3;
         }
    "};
    let display = ToolDisplay::default()
        .with_summary("src/lib.rs")
        .with_preview("+2 -1")
        .with_block(DisplayBlock::Diff {
            path: Some("src/lib.rs".into()),
            lang: Some("rs".into()),
            start_line: Some(10),
            additions: Some(2),
            deletions: Some(1),
            old_text: None,
            new_text: None,
            content: diff.into(),
            truncated: false,
            omitted_lines: None,
        });
    let status = ToolCallStatus::Ok("patched".into());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "edit",
            arguments: "",
            summary: Some("src/lib.rs"),
            status: &status,
            display: Some(&display),
            started_at: None,
            duration: Some(Duration::from_millis(1400)),
        },
        ctx,
    );

    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts[0], "▾ ✓ edit src/lib.rs  +2 -1  1.4s");
    assert!(
        out[0]
            .spans
            .iter()
            .any(|s| s.content == "edit" && s.style.add_modifier.contains(Modifier::BOLD))
    );
    assert!(
        out[0]
            .spans
            .iter()
            .any(|s| s.content == "+2" && s.style.fg == theme.diff.added.fg)
    );
    assert!(
        out[0]
            .spans
            .iter()
            .any(|s| s.content == "-1" && s.style.fg == theme.diff.removed.fg)
    );
    assert_eq!(texts[1], "  │  9   fn first() {");
    assert_eq!(texts[2], "  │ 10 -     let a = 1;");
    assert_eq!(texts[3], "  │ 10 +     let a = 2;");
    assert_eq!(texts[4], "  │ 11   }");
    assert_eq!(texts[5], "  │  ⋮");
    assert_eq!(texts[6], "  │ 40   fn second() {");
    assert_eq!(texts[7], "  │ 41 +     let b = 3;");
    assert_eq!(texts[8], "  │ 42   }");

    assert!(out[3].spans.iter().any(|s| {
        s.content == "2" && s.style.fg == theme.code.number.fg && s.style.bg == theme.diff.added.bg
    }));
    assert!(out[2].spans.iter().any(|s| {
        s.content == "1"
            && s.style.fg == theme.code.number.fg
            && s.style.bg == theme.diff.removed.bg
    }));
}

#[test]
fn diff_block_sanitizes_ansi_escapes_in_fallback_and_plain_hunks() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 80,
        ascii: true,
        now: Instant::now(),
    };
    let display = [
        indoc! {"
            -old \x1b]52;c;cHduZWQ=\x07text
            +new\x1b[31m red\x1b[0m\tvalue
        "},
        indoc! {"
            @@ -1,2 +1,2 @@
             context \x1b]52;c;cHduZWQ=\x07text
            -old\x1b[31m red\x1b[0m\tvalue
            +new \x1b[2J\x08text
            \\ No newline\x1b]52;c;cHduZWQ=\x1b\\ at end of file
        "},
    ]
    .into_iter()
    .fold(ToolDisplay::default(), |display, content| {
        display.with_block(DisplayBlock::Diff {
            path: None,
            lang: None,
            start_line: None,
            additions: None,
            deletions: None,
            old_text: None,
            new_text: None,
            content: content.into(),
            truncated: false,
            omitted_lines: None,
        })
    });
    let status = ToolCallStatus::Ok("patched".into());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "edit",
            arguments: "",
            summary: Some("src/lib.rs"),
            status: &status,
            display: Some(&display),
            started_at: None,
            duration: None,
        },
        ctx,
    );

    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(
        &texts[1..],
        [
            "  | -old text",
            "  | +new red    value",
            "  | ",
            "  | 1   context text",
            "  | 2 - old red    value",
            "  | 2 + new text",
            r"  |     \ No newline at end of file",
        ]
    );
}

#[test]
fn diff_block_ansi_theme_never_sets_background_colors() {
    let ansi = Theme::by_name("ansi").expect("ansi theme exists");
    let glyphs = TuiGlyphsConfig::default();
    let ctx = ToolCallCtx {
        render: RenderCtx {
            width: 72,
            theme: &ansi,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 72,
        ascii: true,
        now: Instant::now(),
    };

    for lang in [Some("rs"), None] {
        let display = ToolDisplay::default().with_block(DisplayBlock::Diff {
            path: Some("src/lib.rs".into()),
            lang: lang.map(str::to_owned),
            start_line: Some(1),
            additions: Some(1),
            deletions: Some(1),
            old_text: None,
            new_text: None,
            content: indoc! {"
                @@ -1,2 +1,2 @@
                -let old = 1;
                +let new = 2;
                 unchanged
            "}
            .into(),
            truncated: false,
            omitted_lines: None,
        });
        let status = ToolCallStatus::Ok("ok".into());
        let mut out = Vec::new();
        render_tool_call(
            &mut out,
            ToolCallView {
                name: "edit",
                arguments: "",
                summary: Some("src/lib.rs"),
                status: &status,
                display: Some(&display),
                started_at: None,
                duration: None,
            },
            ctx,
        );

        for line in &out {
            for span in &line.spans {
                assert_eq!(
                    span.style.bg, None,
                    "ansi diff span must not set bg (lang={lang:?}): {span:?}"
                );
            }
        }
    }
}

#[test]
fn diff_block_falls_back_gracefully_without_hunk_headers_and_on_narrow_widths() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();

    let raw_diff = ToolDisplay::default().with_block(DisplayBlock::Diff {
        path: Some("other.txt".into()),
        lang: None,
        start_line: None,
        additions: Some(1),
        deletions: Some(1),
        old_text: None,
        new_text: None,
        content: indoc! {"
            -old
            +new
            context
        "}
        .into(),
        truncated: false,
        omitted_lines: None,
    });
    let status = ToolCallStatus::Ok("ok".into());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "patch",
            arguments: "",
            summary: Some("src/lib.rs"),
            status: &status,
            display: Some(&raw_diff),
            started_at: None,
            duration: None,
        },
        ToolCallCtx {
            render: RenderCtx {
                width: 60,
                theme: &theme,
                expanded: true,
            },
            glyphs: &glyphs,
            running_glyph: "⠋",
            inner_width: 60,
            ascii: false,
            now: Instant::now(),
        },
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts[1], "  │ other.txt +1 -1");
    assert_eq!(texts[2], "  │ -old");
    assert_eq!(texts[3], "  │ +new");

    let hunk_diff = ToolDisplay::default().with_block(DisplayBlock::Diff {
        path: Some("src/lib.rs".into()),
        lang: Some("rs".into()),
        start_line: Some(100),
        additions: Some(1),
        deletions: Some(1),
        old_text: None,
        new_text: None,
        content: indoc! {"
            @@ -100,2 +100,2 @@
            -fn old_name() {}
            +fn new_name() {}
        "}
        .into(),
        truncated: false,
        omitted_lines: None,
    });
    for width in 0..=80_u16 {
        let mut narrow_out = Vec::new();
        render_tool_call(
            &mut narrow_out,
            ToolCallView {
                name: "edit",
                arguments: "",
                summary: Some("src/lib.rs"),
                status: &status,
                display: Some(&hunk_diff),
                started_at: None,
                duration: None,
            },
            ToolCallCtx {
                render: RenderCtx {
                    width,
                    theme: &theme,
                    expanded: true,
                },
                glyphs: &glyphs,
                running_glyph: "⠋",
                inner_width: width,
                ascii: false,
                now: Instant::now(),
            },
        );
        assert!(!narrow_out.is_empty(), "width={width} should emit header");
    }
}

#[test]
fn omitted_lines_truncation_notices_render_counts_and_ascii_fallback() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let status = ToolCallStatus::Ok(String::new());

    for (ascii, omitted, expected) in [
        (false, Some(1), "  │ \u{2026} +1 more line"),
        (false, Some(42), "  │ \u{2026} +42 more lines"),
        (false, None, "  │ \u{2026} (truncated)"),
        (true, Some(1), "  | ... +1 more line"),
        (true, Some(7), "  | ... +7 more lines"),
        (true, None, "  | ... (truncated)"),
    ] {
        let display = ToolDisplay::default().with_block(DisplayBlock::Text {
            title: None,
            content: "first".into(),
            is_error: false,
            truncated: true,
            omitted_lines: omitted,
        });
        let mut out = Vec::new();
        render_tool_call(
            &mut out,
            ToolCallView {
                name: "read",
                arguments: "",
                summary: None,
                status: &status,
                display: Some(&display),
                started_at: None,
                duration: None,
            },
            ToolCallCtx {
                render: RenderCtx {
                    width: 60,
                    theme: &theme,
                    expanded: true,
                },
                glyphs: &glyphs,
                running_glyph: "⠋",
                inner_width: 60,
                ascii,
                now: Instant::now(),
            },
        );
        assert_eq!(line_text(out.last().expect("notice line")), expected);
    }
}

#[test]
fn generic_fallback_pretty_prints_valid_json_and_strips_ansi_for_text() {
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
        now: Instant::now(),
    };

    let json_status = ToolCallStatus::Ok(r#"{"ok":true,"count":3}"#.into());
    let mut json_out = Vec::new();
    render_tool_call(
        &mut json_out,
        ToolCallView {
            name: "mcp_tool",
            arguments: "",
            summary: None,
            status: &json_status,
            display: None,
            started_at: None,
            duration: None,
        },
        ctx,
    );
    let json_texts: Vec<String> = json_out.iter().map(line_text).collect();
    assert_eq!(json_texts[1], "  │ {");
    assert!(json_texts.iter().any(|l| l.contains(r#""count": 3"#)));
    assert!(
        json_out
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content == "3" && span.style == theme.code.number)
    );

    let ansi_status = ToolCallStatus::Ok("\x1b[32mok\x1b[0m\tval\r".into());
    let mut ansi_out = Vec::new();
    render_tool_call(
        &mut ansi_out,
        ToolCallView {
            name: "raw",
            arguments: "",
            summary: None,
            status: &ansi_status,
            display: None,
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(line_text(&ansi_out[1]), "  │ ok    val");
}

#[test]
fn diff_markdown_and_ansi_sanitization_cover_meta_lines_truncation_and_escapes() {
    assert_eq!(strip_ansi_and_controls("\x1b(B hello\x1b7"), " hello");
    assert_eq!(sanitize_body_line("\x1b[31m red\x1b[0m"), " red");

    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ascii_ctx = ToolCallCtx {
        render: RenderCtx {
            width: 60,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 60,
        ascii: true,
        now: Instant::now(),
    };

    let diff_display = ToolDisplay {
        summary: None,
        preview: None,
        blocks: vec![
            DisplayBlock::Diff {
                path: None,
                lang: None,
                start_line: Some(1),
                additions: Some(2),
                deletions: Some(1),
                old_text: None,
                new_text: None,
                content: indoc! {r"
                    @@ -1,3 +1,3 @@

                    +added
                    \ No newline at end of file
                    @@ -10,1 +10,1 @@
                    -old
                    +new
                "}
                .into(),
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Diff {
                path: Some("fallback".into()),
                lang: None,
                start_line: None,
                additions: None,
                deletions: None,
                old_text: None,
                new_text: None,
                content: indoc! {"
                    --- a.rs
                    +++ b.rs
                    @@ invalid
                    +plus
                    -minus
                "}
                .into(),
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Markdown {
                title: Some("Notes".into()),
                content: "hello".into(),
                truncated: true,
                omitted_lines: Some(4),
            },
            DisplayBlock::Fields {
                title: Some("Empty".into()),
                fields: vec![],
            },
        ],
    };
    let ok = ToolCallStatus::Ok(String::new());
    let mut out = Vec::new();
    render_tool_call(
        &mut out,
        ToolCallView {
            name: "patch",
            arguments: "",
            summary: None,
            status: &ok,
            display: Some(&diff_display),
            started_at: None,
            duration: None,
        },
        ascii_ctx,
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert!(
        texts
            .iter()
            .any(|l| l.contains("No newline at end of file"))
    );
    assert!(texts.iter().any(|l| l.contains("...")));
    assert!(texts.iter().any(|l| l.contains("@@ invalid")));
    assert!(texts.iter().any(|l| l.contains("4 more lines")));
    assert!(texts.iter().any(|l| l.contains("Empty")));
}

#[test]
fn expanded_block_headers_sanitize_ansi_and_control_characters() {
    let display = ToolDisplay {
        summary: Some("inspect".into()),
        preview: None,
        blocks: vec![
            DisplayBlock::Text {
                title: Some(concat!("\x1b[31m", "text\t\x07title\x1b[0m").into()),
                content: "text body".into(),
                is_error: false,
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Code {
                lang: Some("\x1b[32mrs\t\x1b[0m".into()),
                title: Some("\x1b]0;osc\x07code\ntitle".into()),
                start_line: None,
                content: "let x = 1;".into(),
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Markdown {
                title: Some("\x1b[33mmd\r\ntitle\x1b[0m".into()),
                content: "hello".into(),
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Fields {
                title: Some("\x1b_apc\x1b\\fields\ttitle".into()),
                fields: vec![DisplayField {
                    key: concat!("\x1b[31m", "field\tkey\x1b[0m").into(),
                    value: concat!("\x1b]0;osc\x07", "field\nvalue").into(),
                }],
            },
            DisplayBlock::Diff {
                path: Some(concat!("\x1b[31m", "src/\tlib.rs\x1b[0m").into()),
                lang: None,
                start_line: None,
                additions: Some(1),
                deletions: Some(0),
                old_text: None,
                new_text: None,
                content: "-old\n+new".into(),
                truncated: false,
                omitted_lines: None,
            },
        ],
    };
    let status = ToolCallStatus::Ok(String::new());
    let call = ToolCallView {
        display: Some(&display),
        ..default_call("inspect", "", &status)
    };

    let lines = render_lines_at(call, 80, true, false, Instant::now());
    for line in &lines {
        assert!(
            !line.contains('\x1b') && line.chars().all(|ch| !ch.is_control()),
            "raw escape or control character leaked into line: {line:?}"
        );
    }

    for expected_header in [
        "  │ text title",
        "  │ code title  rs",
        "  │ md title",
        "  │ fields title",
        "  │ field key: field value",
        "  │ src/ lib.rs +1 -0",
    ] {
        assert!(
            lines.iter().any(|line| line == expected_header),
            "expected sanitized header {expected_header:?} in {lines:?}"
        );
    }
}

#[test]
fn inline_truncated_markdown_block_merges_omission_divider_without_duplicate_ellipsis() {
    let body = (1..=30)
        .map(|idx| format!("- Item {idx}"))
        .collect::<Vec<_>>()
        .join("\n");
    let display = ToolDisplay::default().with_block(DisplayBlock::Markdown {
        title: None,
        content: body,
        truncated: true,
        omitted_lines: Some(15),
    });
    let status = ToolCallStatus::Ok("ok".into());
    let call = ToolCallView {
        display: Some(&display),
        ..default_call("invoke_subagent", "", &status)
    };

    let lines = render_lines_at(call, 80, true, false, Instant::now());
    let divider_count = lines
        .iter()
        .filter(|line| line.contains("lines omitted") || line.contains("more lines"))
        .count();
    let rendered = lines.join("\n");
    assert_eq!(divider_count, 1, "{rendered}");
    assert!(rendered.contains("31 lines omitted"), "{rendered}");
}

#[test]
fn invoke_subagent_renders_markdown_fallback_and_unclamped_full_viewer() {
    let theme = Theme::default();
    let full_markdown = (1..=25)
        .map(|idx| format!("- Finding **{idx}**"))
        .collect::<Vec<_>>()
        .join("\n");
    let status = ToolCallStatus::Ok(full_markdown.clone());

    let fallback_call = default_call("invoke_subagent", r#"{"prompt":"audit"}"#, &status);
    let inline = render_lines_at(fallback_call, 80, true, false, Instant::now()).join("\n");
    assert!(inline.contains("Finding 1"), "{inline}");
    assert!(!inline.contains("**1**"), "{inline}");

    let mut full_out = Vec::new();
    render_tool_call_full(&mut full_out, fallback_call, &theme, 80, false, 100);
    let full = full_out
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(full.contains("Finding 25"), "{full}");

    let long_body = format!("{}\n- Last finding", "- Finding\n".repeat(199));
    let status = ToolCallStatus::Ok(long_body.clone());
    let truncated_display = ToolDisplay::default()
        .with_block(clamped_markdown_block(&long_body))
        .clamp();
    let truncated_call = ToolCallView {
        display: Some(&truncated_display),
        status: &status,
        ..fallback_call
    };
    let mut viewer_out = Vec::new();
    render_tool_call_full(&mut viewer_out, truncated_call, &theme, 80, false, 300);
    let viewer = viewer_out
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(viewer.contains("Last finding"), "{viewer}");

    let plugin_display = ToolDisplay::default().with_block(DisplayBlock::Markdown {
        title: Some("Report".into()),
        content: match clamped_markdown_block(&long_body) {
            DisplayBlock::Markdown { content, .. } => content,
            other => panic!("expected Markdown block, got {other:?}"),
        },
        truncated: true,
        omitted_lines: match clamped_markdown_block(&long_body) {
            DisplayBlock::Markdown { omitted_lines, .. } => omitted_lines,
            other => panic!("expected Markdown block, got {other:?}"),
        },
    });
    let plugin_call = ToolCallView {
        name: "plugin_report",
        display: Some(&plugin_display),
        ..truncated_call
    };
    let mut plugin_out = Vec::new();
    render_tool_call_full(&mut plugin_out, plugin_call, &theme, 80, false, 300);
    let plugin_viewer = plugin_out
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plugin_viewer.contains("Report") && plugin_viewer.contains("Last finding"),
        "non-subagent tool with matching clamped Markdown block must preserve title and un-clamp:\n{plugin_viewer}"
    );

    let hooked = ToolCallStatus::Ok(format!("{long_body}\n\nHook context"));
    let call = ToolCallView {
        status: &hooked,
        ..truncated_call
    };
    let mut out = Vec::new();
    render_tool_call_full(&mut out, call, &theme, 80, false, 300);
    assert!(
        !out.iter()
            .any(|line| line_text(line).contains("Hook context"))
    );
}

#[test]
fn viewer_preserves_plugin_markdown_when_raw_output_has_a_different_format() {
    let status = ToolCallStatus::Ok(r#"{"result":"raw data"}"#.into());
    let display = ToolDisplay::default().with_block(DisplayBlock::Markdown {
        title: None,
        content: "Plugin **summary**".into(),
        truncated: true,
        omitted_lines: Some(5),
    });
    let call = ToolCallView {
        display: Some(&display),
        ..default_call("report", "", &status)
    };

    let mut out = Vec::new();
    render_tool_call_full(&mut out, call, &Theme::default(), 80, false, 100);
    let text = out.iter().map(line_text).collect::<Vec<_>>().join("\n");
    assert!(text.contains("Plugin summary"), "{text}");
    assert!(!text.contains("raw data"), "{text}");
}

#[test]
fn preview_badge_normalizes_status_separator_for_ascii_and_empty_expanded_omits_chevron() {
    let display = ToolDisplay::default()
        .with_summary("Review diff")
        .with_preview(format!("reviewer-1 · {TEST_MODEL} · background"));
    let status = ToolCallStatus::Ok(String::new());
    let call = ToolCallView {
        display: Some(&display),
        ..default_call("invoke_subagent", "", &status)
    };

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii");
    let cfg =
        resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new()).expect("resolve ascii");
    let theme = Theme::default();
    let mut out = Vec::new();
    let action = render_tool_call(
        &mut out,
        call,
        ToolCallCtx {
            render: RenderCtx {
                width: 80,
                theme: &theme,
                expanded: true,
            },
            glyphs: &cfg.glyphs,
            running_glyph: "*",
            inner_width: 80,
            ascii: true,
            now: Instant::now(),
        },
    );
    assert!(action.is_none());
    assert_eq!(out.len(), 1);
    let header = line_text(&out[0]);
    assert!(
        header.contains(&format!("reviewer-1 | {TEST_MODEL} | background")),
        "expected ASCII separator in preview badge: {header:?}"
    );
    assert!(
        header.starts_with("  "),
        "expanded empty-body tool call must replace chevron with blank spacer: {header:?}"
    );
}

#[test]
fn running_tool_calls_expand_structured_single_key_and_raw_args_and_suppress_empty_markers() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let now = Instant::now();
    let make_ctx = |expanded| ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 80,
        ascii: false,
        now,
    };

    let running = ToolCallStatus::Running(None);

    let subagent_args = r#"{"profile":"explorer","prompt":"audit git status"}"#;
    let subagent_call = default_call("invoke_subagent", subagent_args, &running);
    let mut collapsed = Vec::new();
    let collapsed_res =
        render_tool_call_with_action(&mut collapsed, subagent_call, make_ctx(false), true);
    assert!(collapsed_res.toggleable);
    assert!(line_text(&collapsed[0]).starts_with("▸ * invoke_subagent"));

    let mut expanded = Vec::new();
    let expanded_res =
        render_tool_call_with_action(&mut expanded, subagent_call, make_ctx(true), true);
    assert!(expanded_res.toggleable);
    let expanded_lines: Vec<String> = expanded.iter().map(line_text).collect();
    assert!(expanded_lines[0].starts_with("▾ * invoke_subagent"));
    assert_eq!(expanded_lines[1], "  │ profile: explorer");
    assert_eq!(expanded_lines[2], "  │ prompt : audit git status");

    let mut viewer = Vec::new();
    render_tool_call_full(&mut viewer, subagent_call, &theme, 80, false, 100);
    let viewer_lines: Vec<String> = viewer.iter().map(line_text).collect();
    assert_eq!(
        viewer_lines,
        vec!["profile: explorer", "prompt : audit git status"]
    );

    let bash_args = r#"{"command":"cargo test --workspace"}"#;
    let bash_call = default_call("bash", bash_args, &running);
    let mut bash_expanded = Vec::new();
    let bash_res =
        render_tool_call_with_action(&mut bash_expanded, bash_call, make_ctx(true), true);
    assert!(bash_res.toggleable);
    let bash_lines: Vec<String> = bash_expanded.iter().map(line_text).collect();
    assert!(bash_lines[0].starts_with("▾ * bash cargo test --workspace"));
    assert_eq!(bash_lines[1], "  │ command: cargo test --workspace");

    let mut bash_viewer = Vec::new();
    render_tool_call_full(&mut bash_viewer, bash_call, &theme, 80, false, 100);
    let bash_viewer_lines: Vec<String> = bash_viewer.iter().map(line_text).collect();
    assert_eq!(bash_viewer_lines, vec!["command: cargo test --workspace"]);

    let raw_call = default_call("custom", "--raw-flag=1", &running);
    let mut raw_expanded = Vec::new();
    let raw_res = render_tool_call_with_action(&mut raw_expanded, raw_call, make_ctx(true), true);
    assert!(raw_res.toggleable);
    let raw_lines: Vec<String> = raw_expanded.iter().map(line_text).collect();
    assert!(raw_lines[0].starts_with("▾ * custom --raw-flag=1"));
    assert_eq!(raw_lines[1], "  │ --raw-flag=1");

    let mut raw_viewer = Vec::new();
    render_tool_call_full(&mut raw_viewer, raw_call, &theme, 80, false, 100);
    let raw_viewer_lines: Vec<String> = raw_viewer.iter().map(line_text).collect();
    assert_eq!(raw_viewer_lines, vec!["--raw-flag=1"]);

    for empty_args in ["", "  \n\t ", "{}", "{   }"] {
        let call = default_call("noop", empty_args, &running);
        for is_expanded in [false, true] {
            let mut out = Vec::new();
            let res = render_tool_call_with_action(&mut out, call, make_ctx(is_expanded), true);
            assert!(
                !res.toggleable,
                "empty running args {empty_args:?} (expanded={is_expanded}) must not be toggleable"
            );
            assert_eq!(out.len(), 1);
            let header = line_text(&out[0]);
            assert!(
                header.starts_with("  * noop"),
                "empty running args {empty_args:?} (expanded={is_expanded}) must render blank marker: `{header}`"
            );
        }
        let mut empty_viewer = Vec::new();
        render_tool_call_full(&mut empty_viewer, call, &theme, 80, false, 100);
        let empty_viewer_lines: Vec<String> = empty_viewer.iter().map(line_text).collect();
        assert_eq!(empty_viewer_lines, vec!["Running..."]);
    }
}

#[test]
fn whitespace_subagent_output_and_empty_hunk_diff_stay_consistent_across_states() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let now = Instant::now();
    let make_ctx = |expanded| ToolCallCtx {
        render: RenderCtx {
            width: 80,
            theme: &theme,
            expanded,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 80,
        ascii: false,
        now,
    };

    let whitespace_ok = ToolCallStatus::Ok("   \n\t ".into());
    let subagent_call = default_call("invoke_subagent", "", &whitespace_ok);
    for is_expanded in [false, true] {
        let mut out = Vec::new();
        let res =
            render_tool_call_with_action(&mut out, subagent_call, make_ctx(is_expanded), true);
        assert!(!res.toggleable);
        assert_eq!(out.len(), 1);
        let header = line_text(&out[0]);
        assert!(
            header.starts_with("  ✓ invoke_subagent"),
            "whitespace-only subagent output (expanded={is_expanded}) must render blank marker: `{header}`"
        );
    }

    let ok_empty = ToolCallStatus::Ok(String::new());
    let diff_display = ToolDisplay::default().with_block(DisplayBlock::Diff {
        path: None,
        lang: None,
        start_line: None,
        additions: None,
        deletions: None,
        content: "@@ -1,0 +1,0 @@".into(),
        old_text: None,
        new_text: None,
        truncated: false,
        omitted_lines: None,
    });
    let diff_call = ToolCallView {
        display: Some(&diff_display),
        ..default_call("edit", "", &ok_empty)
    };
    let mut diff_collapsed = Vec::new();
    let collapsed_res =
        render_tool_call_with_action(&mut diff_collapsed, diff_call, make_ctx(false), true);
    assert!(collapsed_res.toggleable);
    assert!(line_text(&diff_collapsed[0]).starts_with("▸ ✓ edit"));

    let mut diff_expanded = Vec::new();
    let expanded_res =
        render_tool_call_with_action(&mut diff_expanded, diff_call, make_ctx(true), true);
    assert!(expanded_res.toggleable);
    let diff_lines: Vec<String> = diff_expanded.iter().map(line_text).collect();
    assert!(diff_lines[0].starts_with("▾ ✓ edit"));
    assert!(
        diff_lines.iter().any(|l| l.contains("@@ -1,0 +1,0 @@")),
        "empty-hunk diff must fall back to raw diff lines: {diff_lines:?}"
    );
}

#[test]
fn narrow_code_and_diff_blocks_preserve_cjk_when_body_width_is_prefix_plus_one() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let ok_status = ToolCallStatus::Ok(String::new());

    // For a 1-digit line number (`1`), `prefix_w` is 4 (`1 │ ` for code and `1 + ` for diff),
    // and the inline gutter is 2 columns (`│ `), so `width = 7` gives `body_width = 5 = prefix_w + 1`.
    let narrow_ctx = ToolCallCtx {
        render: RenderCtx {
            width: 7,
            theme: &theme,
            expanded: true,
        },
        glyphs: &glyphs,
        running_glyph: "*",
        inner_width: 7,
        ascii: false,
        now: Instant::now(),
    };

    let code_display = ToolDisplay::default().with_block(DisplayBlock::Code {
        title: None,
        lang: None,
        content: "你好".into(),
        start_line: Some(1),
        truncated: false,
        omitted_lines: None,
    });
    let code_call = ToolCallView {
        display: Some(&code_display),
        ..default_call("read", "", &ok_status)
    };
    let mut code_out = Vec::new();
    _ = render_tool_call(&mut code_out, code_call, narrow_ctx);
    let code_text = code_out
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        code_text.contains('你') && code_text.contains('好'),
        "narrow code block must not drop 2-column CJK chars:\n{code_text}"
    );

    let diff_display = ToolDisplay::default().with_block(DisplayBlock::Diff {
        path: None,
        lang: None,
        start_line: Some(1),
        additions: Some(1),
        deletions: Some(0),
        content: "@@ -0,0 +1,1 @@\n+你好".into(),
        old_text: None,
        new_text: None,
        truncated: false,
        omitted_lines: None,
    });
    let diff_call = ToolCallView {
        display: Some(&diff_display),
        ..default_call("edit", "", &ok_status)
    };
    let mut diff_out = Vec::new();
    _ = render_tool_call(&mut diff_out, diff_call, narrow_ctx);
    let diff_text = diff_out
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        diff_text.contains('你') && diff_text.contains('好'),
        "narrow diff block must not drop 2-column CJK chars:\n{diff_text}"
    );
}
